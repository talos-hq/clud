//! Tests for #3589: `x-should-retry: false` and credential-scoped local
//! exhaustion cooldown fuse on the Codex bridge.

use super::*;
use crate::codex_bridge::diagnostics::{Event, Reason};
use crate::codex_bridge::exhausted_cooldown;
use crate::route_health::{DEFAULT_EXHAUSTED_COOLDOWN, MAX_COOLDOWN};

#[derive(serde::Deserialize)]
struct ErrorEnvelope {
    #[serde(rename = "type")]
    kind: String,
    error: ErrorBody,
}

#[derive(serde::Deserialize)]
struct ErrorBody {
    #[serde(rename = "type")]
    kind: String,
    message: String,
}

fn header_value(response: &str, name: &str) -> Option<String> {
    let (headers, _) = response.split_once("\r\n\r\n")?;
    headers.lines().skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim()
            .eq_ignore_ascii_case(name)
            .then(|| v.trim().to_string())
    })
}

fn parse_error_body(response: &str) -> ErrorEnvelope {
    let (_, body) = response.split_once("\r\n\r\n").expect("HTTP body");
    serde_json::from_str(body).expect("typed Anthropic error envelope")
}

fn exhausted_429(resets_in_seconds: u64) -> Vec<u8> {
    let body = format!(
        r#"{{"error":{{"code":"usage_limit_reached","message":"quota exhausted for acct_secret_99 sk-secret-token-1234567890abcdef","resets_in_seconds":{resets_in_seconds}}}}}"#
    );
    raw_response(429, "Too Many Requests", &body)
}

fn transient_429_zero_wait() -> Vec<u8> {
    let body = r#"{"error":{"code":"rate_limit_exceeded","message":"slow down"}}"#;
    format!(
        "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nRetry-After: 0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn pipeline_failures(log_text: &str) -> Vec<diagnostics::Outcome> {
    log_text
        .lines()
        .filter_map(|line| match serde_json::from_str::<Event>(line).ok()? {
            Event::PipelineFailure { outcome } => Some(outcome),
            _ => None,
        })
        .collect()
}

#[test]
fn exhausted_quota_second_turn_short_circuits_locally_without_calling_upstream() {
    let upstream = FakeResponses::start_with_responses(vec![
        Some(exhausted_429(228_806)),
        Some(exhausted_429(228_790)),
    ]);
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let config = bridged_config(&upstream).with_log_path(log_path.clone());
    let mut bridge = BridgeHandle::start(config).unwrap();
    let bridge_bearer = bridge.bearer_token().to_string();

    let first = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", &bridge_bearer, PROBE_BODY),
    );
    let second = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", &bridge_bearer, PROBE_BODY),
    );
    bridge.shutdown().unwrap();

    assert_eq!(status(&first), 429, "{first}");
    assert_eq!(
        header_value(&first, "x-should-retry").as_deref(),
        Some("false"),
        "first exhausted 429 must emit x-should-retry: false: {first}"
    );
    assert_eq!(
        header_value(&first, "Retry-After").as_deref(),
        Some("228806"),
        "{first}"
    );
    let first_body = parse_error_body(&first);
    assert_eq!(first_body.kind, "error");
    assert_eq!(first_body.error.kind, "billing_error");
    assert!(first_body.error.message.contains("2d 15h"), "{first}");
    assert!(!first.contains("acct_secret_99"), "{first}");

    assert_eq!(
        upstream.requests().len(),
        1,
        "second turn must be short-circuited locally instead of calling upstream again"
    );
    assert_eq!(status(&second), 429, "{second}");
    assert_eq!(
        header_value(&second, "x-should-retry").as_deref(),
        Some("false"),
        "{second}"
    );
    let retry_after: u64 = header_value(&second, "Retry-After")
        .expect("second turn must emit Retry-After")
        .parse()
        .expect("numeric Retry-After");
    assert!(
        (1..=228_806).contains(&retry_after),
        "Retry-After must be bounded: {retry_after}"
    );
    let second_body = parse_error_body(&second);
    assert_eq!(second_body.error.kind, "billing_error");
    assert!(second_body.error.message.contains("2d 15h"), "{second}");
    assert!(!second.contains("acct_secret_99"), "{second}");
    assert!(!second.contains("clud-test-upstream-key"), "{second}");

    let log_text = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        !log_text.contains("sk-secret-token-1234567890abcdef"),
        "{log_text}"
    );
    assert!(!log_text.contains("clud-test-upstream-key"), "{log_text}");
    assert!(!log_text.contains(&bridge_bearer), "{log_text}");

    let local_line = log_text
        .lines()
        .find(|line| line.contains(r#""reason":"exhausted_cooldown""#))
        .unwrap_or_else(|| panic!("missing exhausted_cooldown JSONL line: {log_text}"));
    assert!(!local_line.contains("acct_secret_99"), "{local_line}");
    assert!(
        !local_line.contains("sk-secret-token-1234567890abcdef"),
        "{local_line}"
    );

    let failures = pipeline_failures(&log_text);
    let local = failures
        .iter()
        .find(|outcome| outcome.reason == Some(Reason::ExhaustedCooldown))
        .unwrap_or_else(|| panic!("missing ExhaustedCooldown pipeline_failure: {log_text}"));
    assert_eq!(local.trace.attempt, 0);
    assert_eq!(local.downstream_status, 429);
    assert_eq!(local.upstream_status, None);
    assert!(!local.committed);
    assert_eq!(local.provider_kind, Some(ProviderKind::BillingError));
}

#[test]
fn in_band_billing_error_emits_no_retry_header_and_arms_local_cooldown_fuse() {
    let failed = response_with_events(
        "event: response.created\ndata: {\"type\":\"response.created\"}\n\n\
         event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"usage_limit_reached\",\"message\":\"secret billing detail\"}}}\n\n",
    );
    let upstream = FakeResponses::start_with_responses(vec![Some(failed), None]);
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let config = bridged_config(&upstream).with_log_path(log_path.clone());
    let mut bridge = BridgeHandle::start(config).unwrap();

    let first = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    let second = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    bridge.shutdown().unwrap();

    assert_eq!(status(&first), 429, "{first}");
    assert_eq!(
        header_value(&first, "x-should-retry").as_deref(),
        Some("false"),
        "{first}"
    );
    assert_eq!(parse_error_body(&first).error.kind, "billing_error");
    assert!(!first.contains("secret billing detail"), "{first}");

    assert_eq!(upstream.requests().len(), 1);
    assert_eq!(status(&second), 429, "{second}");
    assert_eq!(
        header_value(&second, "x-should-retry").as_deref(),
        Some("false"),
        "{second}"
    );
    let retry_after: u64 = header_value(&second, "Retry-After")
        .expect("Retry-After")
        .parse()
        .expect("numeric Retry-After");
    assert!(
        (1..=DEFAULT_EXHAUSTED_COOLDOWN.as_secs()).contains(&retry_after),
        "default cooldown Retry-After out of bounds: {retry_after}"
    );
    assert_eq!(parse_error_body(&second).error.kind, "billing_error");

    let log_text = std::fs::read_to_string(&log_path).unwrap();
    assert!(!log_text.contains("secret billing detail"), "{log_text}");
    assert!(
        pipeline_failures(&log_text).iter().any(|outcome| {
            outcome.trace.attempt == 0 && outcome.reason == Some(Reason::ExhaustedCooldown)
        }),
        "missing local ExhaustedCooldown event: {log_text}"
    );
}

#[test]
fn committed_in_band_billing_error_also_arms_local_cooldown_fuse() {
    let failed = response_with_events(
        "event: response.created\ndata: {\"type\":\"response.created\"}\n\n\
         event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"partial\"}\n\n\
         event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"usage_limit_reached\",\"message\":\"secret billing detail\"}}}\n\n",
    );
    let upstream = FakeResponses::start_with_responses(vec![Some(failed), None]);
    let mut bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();

    let first = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_STREAM_BODY,
        ),
    );
    let second = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    bridge.shutdown().unwrap();

    assert_eq!(status(&first), 200, "{first}");
    assert!(first.contains("billing_error"), "{first}");
    assert_eq!(upstream.requests().len(), 1);
    assert_eq!(status(&second), 429, "{second}");
    assert_eq!(
        header_value(&second, "x-should-retry").as_deref(),
        Some("false"),
        "{second}"
    );
    assert_eq!(parse_error_body(&second).error.kind, "billing_error");
}

#[test]
fn credential_fingerprint_change_immediately_bypasses_and_clears_fuse() {
    // Verify fingerprint sensitivity across all three credential axes.
    let base = UpstreamTarget::new("https://chatgpt.com/backend-api/codex", "Bearer tok-a")
        .with_account_id(Some("acct-a".to_string()));
    let same = UpstreamTarget::new("https://chatgpt.com/backend-api/codex", "Bearer tok-a")
        .with_account_id(Some("acct-a".to_string()));
    let diff_url = UpstreamTarget::new("https://api.openai.com/v1", "Bearer tok-a")
        .with_account_id(Some("acct-a".to_string()));
    let diff_acct = UpstreamTarget::new("https://chatgpt.com/backend-api/codex", "Bearer tok-a")
        .with_account_id(Some("acct-b".to_string()));
    let no_acct = UpstreamTarget::new("https://chatgpt.com/backend-api/codex", "Bearer tok-a");
    let diff_auth = UpstreamTarget::new("https://chatgpt.com/backend-api/codex", "Bearer tok-b")
        .with_account_id(Some("acct-a".to_string()));
    assert_eq!(base.credential_fingerprint(), same.credential_fingerprint());
    assert_ne!(
        base.credential_fingerprint(),
        diff_url.credential_fingerprint()
    );
    assert_ne!(
        base.credential_fingerprint(),
        diff_acct.credential_fingerprint()
    );
    assert_ne!(
        base.credential_fingerprint(),
        no_acct.credential_fingerprint()
    );
    assert_ne!(
        base.credential_fingerprint(),
        diff_auth.credential_fingerprint()
    );

    // End-to-end loopback: switching the active upstream bearer bypasses the
    // armed fuse immediately and reaches upstream without waiting for expiry.
    let upstream = FakeResponses::start_with_responses(vec![Some(exhausted_429(228_806)), None]);
    let active_key = Arc::new(Mutex::new("secret-key-account-a".to_string()));
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let config = bridged_config(&upstream)
        .with_test_upstream_api_key(Arc::clone(&active_key))
        .with_log_path(log_path.clone());
    let mut bridge = BridgeHandle::start(config).unwrap();

    let first = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    assert_eq!(status(&first), 429, "{first}");

    let second = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    assert_eq!(status(&second), 429, "{second}");
    assert_eq!(upstream.requests().len(), 1);

    // Simulate `clud auth login codex` into a fresh account.
    *lock_state(&active_key).unwrap() = "secret-key-account-b".to_string();

    let third = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    bridge.shutdown().unwrap();

    assert_eq!(status(&third), 200, "{third}");
    assert_eq!(
        upstream.requests().len(),
        2,
        "credential change must immediately bypass the cached exhaustion fuse"
    );
    let log_text = std::fs::read_to_string(&log_path).unwrap();
    assert!(!log_text.contains("secret-key-account-a"), "{log_text}");
    assert!(!log_text.contains("secret-key-account-b"), "{log_text}");
}

#[test]
fn exhausted_cooldown_expires_and_clears_on_upstream_recovery() {
    let upstream =
        FakeResponses::start_with_responses(vec![Some(exhausted_429(228_806)), None, None]);
    let config =
        bridged_config(&upstream).with_exhausted_cooldown_override(Duration::from_millis(40));
    let mut bridge = BridgeHandle::start(config).unwrap();

    let first = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    assert_eq!(status(&first), 429, "{first}");

    let second = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    assert_eq!(status(&second), 429, "{second}");
    assert_eq!(upstream.requests().len(), 1);

    thread::sleep(Duration::from_millis(65));

    let third = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    assert_eq!(status(&third), 200, "{third}");
    assert_eq!(upstream.requests().len(), 2);

    let fourth = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    bridge.shutdown().unwrap();

    assert_eq!(status(&fourth), 200, "{fourth}");
    assert_eq!(upstream.requests().len(), 3);
}

#[test]
fn ordinary_transient_429_does_not_arm_fuse_or_set_x_should_retry_false() {
    let upstream = FakeResponses::start_with_responses(vec![
        Some(transient_429_zero_wait()),
        Some(transient_429_zero_wait()),
        Some(transient_429_zero_wait()),
        Some(transient_429_zero_wait()),
        None,
    ]);
    let mut bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();

    let first = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    assert_eq!(status(&first), 429, "{first}");
    assert_eq!(
        header_value(&first, "x-should-retry"),
        None,
        "transient 429 must stay retryable: {first}"
    );
    assert_eq!(parse_error_body(&first).error.kind, "rate_limit_error");

    let second = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    bridge.shutdown().unwrap();

    assert_eq!(status(&second), 200, "{second}");
    assert_eq!(
        upstream.requests().len(),
        5,
        "ordinary transient 429 must not arm the exhaustion fuse"
    );
}

#[test]
fn unified_failover_probing_still_advances_on_exhausted_without_direct_fuse_blocking() {
    let codex = FakeResponses::start_with_responses(vec![Some(exhausted_429(228_806)), None]);
    let claude = FakeResponses::start_with_response(Some(chat_messages_response()));
    let deepseek = FakeResponses::start();
    let config = BridgeConfig::default()
        .with_test_upstream_url(Some(codex.base_url.clone()))
        .with_unified_gateway(
            UnifiedGatewayConfig::new(Some("test-key".into()), true)
                .with_upstreams(claude.base_url.clone(), deepseek.base_url.clone())
                .with_failover(FailoverLadder::parse("claude", true).unwrap()),
        );
    let mut bridge = BridgeHandle::start(config).unwrap();

    let body = serde_json::json!({
        "model": "clud-claude-codex-sol",
        "messages": [{"role": "user", "content": "hi"}],
        "stream": false
    })
    .to_string();
    let response = unified_request(&bridge, &body, "failover-probe-3589", None);
    bridge.shutdown().unwrap();

    assert_eq!(status(&response), 200, "{response}");
    assert_eq!(
        codex.requests().len(),
        1,
        "probing turn must attempt codex primary once before failing over"
    );
    assert_eq!(
        claude.requests().len(),
        1,
        "unified --failover must advance to the next rung on FailureClass::Exhausted"
    );
}

#[test]
fn cloned_bridge_configs_do_not_share_exhausted_cooldown_state() {
    let upstream = FakeResponses::start_with_responses(vec![Some(exhausted_429(228_806)), None]);
    let template = bridged_config(&upstream);
    let config_b = template.clone();

    let mut bridge_a = BridgeHandle::start(template).unwrap();
    let mut bridge_b = BridgeHandle::start(config_b).unwrap();

    assert_eq!(
        status(&request(
            bridge_a.socket_addr(),
            &authorized("POST", "/v1/messages", bridge_a.bearer_token(), PROBE_BODY),
        )),
        429
    );
    assert_eq!(
        status(&request(
            bridge_a.socket_addr(),
            &authorized("POST", "/v1/messages", bridge_a.bearer_token(), PROBE_BODY),
        )),
        429
    );
    assert_eq!(upstream.requests().len(), 1);

    // Bridge B was started from a clone of the exact same BridgeConfig (same
    // upstream URL and credential fingerprint) and must have isolated fuse state.
    let reply_b = request(
        bridge_b.socket_addr(),
        &authorized("POST", "/v1/messages", bridge_b.bearer_token(), PROBE_BODY),
    );
    bridge_a.shutdown().unwrap();
    bridge_b.shutdown().unwrap();

    assert_eq!(status(&reply_b), 200, "{reply_b}");
    assert_eq!(upstream.requests().len(), 2);
}

#[test]
fn exhausted_cooldown_clamping_and_countdown_rules() {
    assert_eq!(
        exhausted_cooldown::clamp_cooldown(None),
        DEFAULT_EXHAUSTED_COOLDOWN
    );
    assert_eq!(
        exhausted_cooldown::clamp_cooldown(Some(Duration::ZERO)),
        Duration::from_secs(1)
    );
    assert_eq!(
        exhausted_cooldown::clamp_cooldown(Some(Duration::from_secs(300))),
        Duration::from_secs(300)
    );
    assert_eq!(
        exhausted_cooldown::clamp_cooldown(Some(Duration::from_secs(228_806))),
        MAX_COOLDOWN
    );

    let fuse = exhausted_cooldown::new_shared();
    let fp_a = [0xAA; 32];
    let fp_b = [0xBB; 32];
    let t0 = Instant::now();

    // Multi-day resets_in clamps local expiry to MAX_COOLDOWN (1h) while
    // preserving resets_at so Retry-After counts down accurately.
    exhausted_cooldown::arm_at(&fuse, fp_a, Some(Duration::from_secs(228_806)), None, t0);
    let active = exhausted_cooldown::check_at(&fuse, fp_a, t0 + Duration::from_secs(100))
        .expect("fuse must be active at t0 + 100s");
    assert_eq!(active.retry_after_secs, 228_706);
    assert_eq!(active.remaining_for_message, Duration::from_secs(228_706));

    // Expires once MAX_COOLDOWN elapses even though resets_at is days out.
    assert!(exhausted_cooldown::check_at(&fuse, fp_a, t0 + MAX_COOLDOWN).is_none());

    // Credential fingerprint mismatch immediately clears the fuse.
    exhausted_cooldown::arm_at(&fuse, fp_a, Some(Duration::from_secs(300)), None, t0);
    assert!(exhausted_cooldown::check_at(&fuse, fp_b, t0 + Duration::from_secs(1)).is_none());
    assert!(exhausted_cooldown::check_at(&fuse, fp_a, t0 + Duration::from_secs(2)).is_none());
}
