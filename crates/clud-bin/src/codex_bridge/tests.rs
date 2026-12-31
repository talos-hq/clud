#[test]
fn a_response_survives_closing_with_an_unread_request_body() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut server, _) = listener.accept().unwrap();
    client.write_all(&[b'x'; 64 * 1024]).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    server.write_all(b"response").unwrap();
    let started = Instant::now();
    drain_before_close(&mut BridgeSocket::new(server, DEFAULT_HEADER_TIMEOUT));
    assert!(started.elapsed() < Duration::from_secs(2));
    let mut received = Vec::new();
    client.read_to_end(&mut received).unwrap();
    assert_eq!(received, b"response");
}

mod exhausted_cooldown_http;
mod failed_turn_http;
mod fd_pressure;
mod redaction_http;
mod route_history_http;

use super::*;
use crate::codex_upstream::CredentialFailure;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread;
use std::time::Duration;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

/// #2554: sessionless standalone requests that share a prompt prefix get
/// one conversation key (and so one upstream prompt-cache key); unrelated
/// prefixes and a client-supplied key stay distinct.
#[test]
fn sessionless_requests_sharing_a_prefix_share_one_cache_key() {
    let turn = |system: &str, messages: serde_json::Value| serde_json::json!({"model": "m", "system": system, "tools": [{"name": "Bash"}], "messages": messages});
    let first = turn(
        "sys",
        serde_json::json!([{"role": "user", "content": "u1"}]),
    );
    let later = turn(
        "sys",
        serde_json::json!([
            {"role": "user", "content": "u1"},
            {"role": "assistant", "content": "a1"},
            {"role": "user", "content": "u2"}
        ]),
    );
    let other = turn(
        "other system",
        serde_json::json!([{"role": "user", "content": "u1"}]),
    );
    let key = |request: &serde_json::Value| sessionless_conversation_key(request, None, "root").id;

    assert_eq!(key(&first), key(&later));
    assert_ne!(key(&first), key(&other));
    assert!(key(&first).starts_with("bridge-root-p"));

    let mut pinned = other.clone();
    pinned["prompt_cache_key"] = serde_json::json!("client-key");
    let mut pinned_too = first.clone();
    pinned_too["prompt_cache_key"] = serde_json::json!("client-key");
    assert_eq!(key(&pinned), key(&pinned_too));
    assert_ne!(key(&pinned), key(&first));
}

/// #2552: the cache heartbeat must replay what the upstream received,
/// never the pre-redaction body.
#[test]
fn heartbeat_replays_the_redacted_body_the_upstream_received() {
    let secret = "FAKE_HEARTBEAT_VAULT_KEY_FIXTURE_2552";
    let session: SharedSession = std::sync::Arc::new(Mutex::new(
        crate::secret_redaction::reversible::Session::new(vec![secret.into()]).unwrap(),
    ));
    let body =
        format!(r#"{{"model":"m","messages":[{{"role":"user","content":"key {secret}"}}]}}"#);
    let sent = redact_request(body.as_bytes(), Some(&session))
        .unwrap()
        .into_owned();

    let target = heartbeat_replay(
        "http://up.invalid",
        "/v1/messages",
        body.as_bytes(),
        &[],
        None,
        Some(&session),
    )
    .expect("a redactable body gets a heartbeat");

    assert!(!String::from_utf8_lossy(&target.body).contains(secret));
    assert_eq!(target.body, sent);
}

#[test]
fn unified_gateway_injects_the_complete_openrouter_privacy_policy() {
    let policy = crate::route_plan::ProviderRouting {
        only: Vec::new(),
        allow_fallbacks: true,
        zdr: true,
        data_collection: Some(crate::route_plan::DataCollection::Deny),
    };
    let gateway =
        UnifiedGatewayConfig::new(None, false).with_upstream_routing(Some(policy.clone()));
    let request = br#"{"messages":[],"provider":{"zdr":false},"top_k":5}"#;
    let bytes = gateway
        .routed_body(ModelProvider::OpenRouter, request)
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["provider"], serde_json::to_value(policy).unwrap());
    assert_eq!(body["top_k"], 5);
    assert!(gateway
        .routed_body(ModelProvider::Claude, request)
        .is_none());
}

/// Read timeout for the test client.
///
/// A backstop against a wedged bridge, not an assertion about latency, so
/// it has to sit above the longest *legitimate* response. A transient
/// upstream failure is retried with exponential backoff, and on a loaded CI
/// runner that ladder overruns a tight budget -- which surfaces as EAGAIN
/// from `read_to_string` and reads like a hang rather than the timing
/// artefact it is. 10s sat under the ladder; this sits over it.
const CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// A rejection is written before the request body is read. Closing with
/// those bytes unread makes the OS send a reset, which can destroy the
/// response the client has not read yet (WinError 10054 on Windows CI).
#[test]
fn rejection_survives_an_unread_request_body() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut server, _) = listener.accept().unwrap();
    client.write_all(&[b'x'; 64 * 1024]).unwrap();
    thread::sleep(Duration::from_millis(200));
    write_error(&mut server, 404).unwrap();
    drop(server);
    client.set_read_timeout(Some(CLIENT_READ_TIMEOUT)).unwrap();
    let mut response = Vec::new();
    client
        .read_to_end(&mut response)
        .expect("the response must end cleanly, not with a reset");
    assert!(response.starts_with(b"HTTP/1.1 404"));
}

#[test]
fn response_drain_cannot_be_held_open_by_a_silent_client() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut server, _) = listener.accept().unwrap();
    let started = Instant::now();
    write_error(&mut server, 404).unwrap();
    assert!(started.elapsed() < RESPONSE_DRAIN_TIMEOUT + Duration::from_secs(5));
}

fn request(addr: SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect(addr).expect("connect to bridge");
    stream.set_read_timeout(Some(CLIENT_READ_TIMEOUT)).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("bridge response within the client read timeout");
    response
}

#[test]
fn standalone_listener_requires_a_private_client_token() {
    assert!(BridgeConfig::default()
        .with_standalone_listener(0, "short".to_string())
        .is_err());
    assert!(BridgeConfig::default()
        .with_standalone_listener(0, "a".repeat(31) + "\n")
        .is_err());
    let token = "local-client-token-0123456789abcdef";
    let config = BridgeConfig::default()
        .with_unified_gateway(UnifiedGatewayConfig::new(None, false))
        .with_standalone_listener(0, token.to_string())
        .unwrap();
    assert!(!format!("{config:?}").contains(token));
    let bridge = BridgeHandle::start(config).unwrap();
    assert_eq!(bridge.bearer_token(), token);
    assert!(bridge.socket_addr().ip().is_loopback());
    assert!(!format!("{bridge:?}").contains(token));
    let response = request(
        bridge.socket_addr(),
        &authorized("GET", "/unknown", token, ""),
    );
    assert_eq!(status(&response), 404, "{response}");
}

#[test]
fn standalone_client_auth_accepts_one_key_and_rejects_ambiguous_headers() {
    let bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_unified_gateway(UnifiedGatewayConfig::new(None, false))
            .with_standalone_client_auth(),
    )
    .expect("start bridge");
    let token = bridge.bearer_token();
    for (headers, expected) in [
        (format!("x-api-key: {token}\r\n"), "404"),
        (format!("Authorization: Bearer {token}\r\n"), "404"),
        (String::new(), "401"),
        ("x-api-key: wrong\r\n".to_string(), "401"),
        (format!("x-api-key: {token}\r\nx-api-key: wrong\r\n"), "401"),
        (
            format!("x-api-key: {token}\r\nAuthorization: Bearer {token}\r\n"),
            "401",
        ),
    ] {
        let wire = format!("GET /unknown HTTP/1.1\r\nHost: localhost\r\n{headers}\r\n");
        let response = request(bridge.socket_addr(), &wire);
        assert!(
            response.starts_with(&format!("HTTP/1.1 {expected}")),
            "{response}"
        );
    }
}

struct FixedStandaloneClaudeCredential;

impl StandaloneClaudeCredentialSource for FixedStandaloneClaudeCredential {
    fn credential(&self) -> Option<StandaloneClaudeCredential> {
        Some(StandaloneClaudeCredential::ApiKey(
            "upstream-claude-canary".to_string(),
        ))
    }
}

#[test]
fn health_probe_answers_ok_behind_the_client_token() {
    let mut bridge = BridgeHandle::start(BridgeConfig::default()).unwrap();
    let token = bridge.bearer_token().to_owned();

    let response = request(
        bridge.socket_addr(),
        &authorized("GET", "/healthz", &token, ""),
    );
    assert_eq!(status(&response), 200, "{response}");
    assert!(
        response.contains("Content-Type: application/json"),
        "{response}"
    );
    assert!(response.ends_with(r#"{"status":"ok"}"#), "{response}");

    let head = request(
        bridge.socket_addr(),
        &authorized("HEAD", "/healthz", &token, ""),
    );
    assert_eq!(status(&head), 200, "{head}");
    assert!(
        !head.contains("status"),
        "a HEAD probe carries headers only: {head}"
    );

    let refused = request(
        bridge.socket_addr(),
        &authorized("GET", "/healthz", "wrong-client-token", ""),
    );
    assert_eq!(status(&refused), 401, "{refused}");
    assert!(!refused.contains("status"), "{refused}");

    let unrouted = request(
        bridge.socket_addr(),
        &authorized("POST", "/healthz", &token, "{}"),
    );
    assert_eq!(status(&unrouted), 404, "{unrouted}");
    bridge.shutdown().unwrap();
}

#[test]
fn standalone_codex_catalog_requires_no_claude_credential() {
    let bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_unified_gateway(UnifiedGatewayConfig::new(None, true))
            .with_standalone_client_auth(),
    )
    .unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized("GET", "/v1/models", bridge.bearer_token(), ""),
    );
    assert_eq!(status(&response), 200, "{response}");
    assert!(response.contains("clud-claude-codex-sol"));
    assert!(!response.contains("clud-claude-openrouter"));
}

/// Split a raw HTTP response into (status, JSON body).
fn json_response(response: &str) -> serde_json::Value {
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or_else(|| panic!("response has no body: {response}"));
    serde_json::from_str(body).unwrap_or_else(|error| panic!("{error}: {body}"))
}

/// Upstream CLIProxyAPI answers `GET /v1/models/<model>` out of the catalog
/// it just listed (internal/api/server_routes.go:70). Every row a launch
/// advertises must therefore resolve to itself here, and to nothing else.
#[test]
fn model_detail_answers_every_advertised_row() {
    let bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_unified_gateway(UnifiedGatewayConfig::new(None, true))
            .with_standalone_client_auth(),
    )
    .unwrap();
    let listing = request(
        bridge.socket_addr(),
        &authorized("GET", "/v1/models", bridge.bearer_token(), ""),
    );
    assert_eq!(status(&listing), 200, "{listing}");
    let rows = json_response(&listing);
    let ids = rows["data"]
        .as_array()
        .expect("catalog data array")
        .iter()
        .filter_map(|row| row["id"].as_str().map(str::to_string))
        .collect::<Vec<_>>();
    assert!(
        ids.contains(&"clud-claude-codex-sol".to_string()),
        "{ids:?}"
    );
    for id in &ids {
        let detail = request(
            bridge.socket_addr(),
            &authorized(
                "GET",
                &format!("/v1/models/{id}"),
                bridge.bearer_token(),
                "",
            ),
        );
        assert_eq!(status(&detail), 200, "{detail}");
        let row = json_response(&detail);
        assert_eq!(row["id"].as_str(), Some(id.as_str()), "{detail}");
        assert_eq!(row["type"].as_str(), Some("model"), "{detail}");
    }
}

#[test]
fn model_detail_refuses_an_unadvertised_row_in_the_openai_envelope() {
    let bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_unified_gateway(UnifiedGatewayConfig::new(None, true))
            .with_standalone_client_auth(),
    )
    .unwrap();
    for path in ["/v1/models/clud-claude-no-such-model", "/v1/models/"] {
        let response = request(
            bridge.socket_addr(),
            &authorized("GET", path, bridge.bearer_token(), ""),
        );
        assert_eq!(status(&response), 404, "{response}");
        let body = json_response(&response);
        assert_eq!(
            body["error"]["code"].as_str(),
            Some("model_not_found"),
            "{body}"
        );
        assert_eq!(
            body["error"]["type"].as_str(),
            Some("invalid_request_error"),
            "{body}"
        );
    }
}

#[test]
fn model_detail_tolerates_a_trailing_slash() {
    let bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_unified_gateway(UnifiedGatewayConfig::new(None, true))
            .with_standalone_client_auth(),
    )
    .unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized(
            "GET",
            "/v1/models/clud-claude-codex-sol/",
            bridge.bearer_token(),
            "",
        ),
    );
    assert_eq!(status(&response), 200, "{response}");
    assert_eq!(
        json_response(&response)["id"].as_str(),
        Some("clud-claude-codex-sol")
    );
}

#[test]
fn model_detail_is_provider_scoped_like_its_listing() {
    let bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_unified_gateway(UnifiedGatewayConfig::new(None, true))
            .with_standalone_client_auth(),
    )
    .unwrap();
    // The Kimi/OpenRouter rows are not advertised without their routes, so
    // the detail door must refuse them rather than resolving any catalog id.
    let response = request(
        bridge.socket_addr(),
        &authorized(
            "GET",
            "/v1/models/clud-claude-kimi-k3",
            bridge.bearer_token(),
            "",
        ),
    );
    assert_eq!(status(&response), 404, "{response}");
}

#[test]
fn anonymous_standalone_requests_do_not_exhaust_conversation_capacity() {
    let upstream = FakeResponses::start();
    let limits = HistoryLimits {
        max_conversations: 1,
        ..HistoryLimits::default()
    };
    let bridge = BridgeHandle::start(
        bridged_config(&upstream)
            .with_standalone_client_auth()
            .with_history_limits(limits),
    )
    .unwrap();
    for _ in 0..40 {
        let response = request(
            bridge.socket_addr(),
            &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
        );
        assert_eq!(status(&response), 200, "{response}");
    }
    assert_eq!(upstream.requests().len(), 40);
}

#[test]
fn standalone_shutdown_interrupts_codex_tls_handshake() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut config = BridgeConfig::default()
        .with_test_upstream_url(Some(format!("https://{}", listener.local_addr().unwrap())))
        .with_standalone_client_auth();
    config.stream_idle_timeout = Duration::from_secs(5);
    let mut bridge = BridgeHandle::start(config).unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_string();
    let client = thread::spawn(move || {
        request(
            addr,
            &authorized("POST", "/v1/messages", &token, PROBE_BODY),
        )
    });
    let (mut upstream, _) = listener.accept().unwrap();
    upstream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut byte = [0];
    upstream.read_exact(&mut byte).unwrap();
    assert_eq!(byte[0], 0x16, "TLS handshake reached the tracked socket");
    let start = Instant::now();
    bridge.shutdown().unwrap();
    assert!(start.elapsed() < Duration::from_secs(3));
    client.join().unwrap();
}

#[test]
fn standalone_unauthorized_post_returns_complete_error_for_a_split_body() {
    let upstream = FakeResponses::start();
    let bridge =
        BridgeHandle::start(bridged_config(&upstream).with_standalone_client_auth()).unwrap();
    let mut client = TcpStream::connect(bridge.socket_addr()).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    client.set_nodelay(true).unwrap();
    let body = PROBE_BODY;
    write!(client, "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nx-api-key: wrong\r\nContent-Length: {}\r\n\r\n", body.len()).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    client.write_all(body.as_bytes()).unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert_eq!(status(&response), 401, "{response}");
    let json: serde_json::Value =
        serde_json::from_str(response.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(json["error"]["type"], "authentication_error");
    assert!(upstream.requests().is_empty());
}

#[test]
fn standalone_catalog_omits_openrouter_without_its_credential() {
    let upstream = FakeResponses::start_with_response(Some(raw_response(
        200,
        "OK",
        r#"{"data":[{"id":"claude-test","type":"model"}],"has_more":false}"#,
    )));
    let bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_unified_gateway(
                UnifiedGatewayConfig::new(None, false)
                    .with_upstreams(upstream.base_url.clone(), upstream.base_url.clone()),
            )
            .with_standalone_client_auth()
            .with_standalone_claude_credential(Arc::new(FixedStandaloneClaudeCredential)),
    )
    .unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized("GET", "/v1/models", bridge.bearer_token(), ""),
    );
    assert_eq!(status(&response), 200, "{response}");
    assert!(response.contains("claude-test"));
    assert!(!response.contains("clud-claude-openrouter"));
    let body = r#"{"model":"clud-claude-openrouter-sonnet","messages":[{"role":"user","content":"hello"}]}"#;
    let refused = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), body),
    );
    assert_eq!(status(&refused), 400, "{refused}");
    assert_eq!(upstream.requests().len(), 1, "no fallback to Claude");
}

#[test]
fn standalone_catalog_combines_claude_and_configured_openrouter_models() {
    let upstream = FakeResponses::start_with_response(Some(raw_response(
        200,
        "OK",
        r#"{"data":[{"id":"claude-test","type":"model"}],"has_more":false}"#,
    )));
    let bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_unified_gateway(
                UnifiedGatewayConfig::new(None, false)
                    .with_openrouter(Some("openrouter-canary".to_string()))
                    .with_upstreams(upstream.base_url.clone(), upstream.base_url.clone()),
            )
            .with_standalone_client_auth()
            .with_standalone_claude_credential(Arc::new(FixedStandaloneClaudeCredential)),
    )
    .unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized("GET", "/v1/models", bridge.bearer_token(), ""),
    );
    assert_eq!(status(&response), 200, "{response}");
    assert!(response.contains("claude-test"));
    assert!(response.contains("clud-claude-openrouter-sonnet"));
    assert!(!response.contains("upstream-claude-canary"));
    let sent = upstream.requests();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("upstream-claude-canary"));
    assert!(!sent[0].contains(bridge.bearer_token()));
    assert!(!sent[0].contains("openrouter-canary"));
}

#[test]
fn standalone_catalog_fetches_all_native_pages() {
    let upstream = FakeResponses::start_with_responses(vec![
        Some(raw_response(
            200,
            "OK",
            r#"{"data":[{"id":"first"}],"has_more":true,"last_id":"first"}"#,
        )),
        Some(raw_response(
            200,
            "OK",
            r#"{"data":[{"id":"second"}],"has_more":false}"#,
        )),
    ]);
    let bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_unified_gateway(
                UnifiedGatewayConfig::new(None, false)
                    .with_upstreams(upstream.base_url.clone(), upstream.base_url.clone()),
            )
            .with_standalone_client_auth()
            .with_standalone_claude_credential(Arc::new(FixedStandaloneClaudeCredential)),
    )
    .unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized("GET", "/v1/models", bridge.bearer_token(), ""),
    );
    assert_eq!(status(&response), 200, "{response}");
    assert!(response.contains("first") && response.contains("second"));
    let sent = upstream.requests();
    assert_eq!(sent.len(), 2);
    assert!(sent[1].contains("after_id=first"));
    assert!(sent
        .iter()
        .all(|wire| !wire.contains(bridge.bearer_token())));
}

#[test]
fn standalone_catalog_rejects_a_repeated_upstream_cursor() {
    let page = raw_response(
        200,
        "OK",
        r#"{"data":[{"id":"first"}],"has_more":true,"last_id":"first"}"#,
    );
    let upstream = FakeResponses::start_with_response(Some(page));
    let bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_unified_gateway(
                UnifiedGatewayConfig::new(None, false)
                    .with_upstreams(upstream.base_url.clone(), upstream.base_url.clone()),
            )
            .with_standalone_client_auth()
            .with_standalone_claude_credential(Arc::new(FixedStandaloneClaudeCredential)),
    )
    .unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized("GET", "/v1/models", bridge.bearer_token(), ""),
    );
    assert_eq!(status(&response), 502, "{response}");
    assert!(!response.contains("upstream-claude-canary"));
    assert_eq!(upstream.requests().len(), 2);
}

#[test]
fn standalone_client_token_is_never_forwarded_to_claude() {
    let upstream = FakeResponses::start_with_response(Some(raw_response(
        200,
        "OK",
        r#"{"id":"msg_test","type":"message","role":"assistant","model":"claude-test","content":[],"usage":{"input_tokens":1,"output_tokens":1}}"#,
    )));
    let bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_unified_gateway(
                UnifiedGatewayConfig::new(None, false)
                    .with_upstreams(upstream.base_url.clone(), upstream.base_url.clone()),
            )
            .with_standalone_client_auth()
            .with_standalone_claude_credential(Arc::new(FixedStandaloneClaudeCredential)),
    )
    .unwrap();
    let body = r#"{"model":"claude-test","messages":[{"role":"user","content":"hello"}]}"#;
    let token = bridge.bearer_token();
    let api_key_request = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nx-api-key: {token}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    for wire in [
        authorized("POST", "/v1/messages", token, body),
        api_key_request,
    ] {
        let response = request(bridge.socket_addr(), &wire);
        assert_eq!(status(&response), 200, "{response}");
    }
    let requests = upstream.requests();
    assert_eq!(requests.len(), 2);
    for sent in requests {
        assert!(!sent.contains(token));
        assert!(!sent.to_ascii_lowercase().contains("authorization:"));
        assert!(sent.contains("upstream-claude-canary"));
    }
}

struct RotatingStandaloneClaudeCredential(AtomicUsize);

impl StandaloneClaudeCredentialSource for RotatingStandaloneClaudeCredential {
    fn credential(&self) -> Option<StandaloneClaudeCredential> {
        let next = self.0.fetch_add(1, Ordering::Relaxed);
        Some(StandaloneClaudeCredential::Bearer(format!(
            "upstream-token-{next}"
        )))
    }
}

#[test]
fn standalone_resolves_claude_credentials_for_every_request() {
    let upstream = FakeResponses::start_with_response(Some(raw_response(
        200,
        "OK",
        r#"{"id":"msg_test","type":"message","role":"assistant","model":"claude-test","content":[],"usage":{"input_tokens":1,"output_tokens":1}}"#,
    )));
    let bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_unified_gateway(
                UnifiedGatewayConfig::new(None, false)
                    .with_upstreams(upstream.base_url.clone(), upstream.base_url.clone()),
            )
            .with_standalone_client_auth()
            .with_standalone_claude_credential(Arc::new(RotatingStandaloneClaudeCredential(
                AtomicUsize::new(0),
            ))),
    )
    .unwrap();
    let body = r#"{"model":"claude-test","messages":[{"role":"user","content":"hello"}]}"#;
    for _ in 0..2 {
        let response = request(
            bridge.socket_addr(),
            &authorized("POST", "/v1/messages", bridge.bearer_token(), body),
        );
        assert_eq!(status(&response), 200, "{response}");
    }
    let requests = upstream.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].contains("Bearer upstream-token-0"));
    assert!(requests[1].contains("Bearer upstream-token-1"));
    assert!(requests
        .iter()
        .all(|sent| !sent.contains(bridge.bearer_token())));
}

struct MalformedStandaloneClaudeCredential;

impl StandaloneClaudeCredentialSource for MalformedStandaloneClaudeCredential {
    fn credential(&self) -> Option<StandaloneClaudeCredential> {
        Some(StandaloneClaudeCredential::Bearer(
            "secret\r\nx-extra: injected".to_string(),
        ))
    }
}

#[test]
fn standalone_rejects_malformed_upstream_credentials_without_a_request() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_unified_gateway(
                UnifiedGatewayConfig::new(None, false)
                    .with_upstreams(upstream.base_url.clone(), upstream.base_url.clone()),
            )
            .with_standalone_client_auth()
            .with_standalone_claude_credential(Arc::new(MalformedStandaloneClaudeCredential)),
    )
    .unwrap();
    let body = r#"{"model":"claude-test","messages":[{"role":"user","content":"hello"}]}"#;
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), body),
    );
    assert_eq!(status(&response), 503, "{response}");
    assert!(!response.contains("injected"));
    assert!(upstream.requests().is_empty());
}

#[test]
fn standalone_never_follows_upstream_redirects_with_credentials() {
    let destination = FakeResponses::start();
    let redirect = format!(
        "HTTP/1.1 302 Found\r\nLocation: {}/stolen\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        destination.base_url
    );
    let upstream = FakeResponses::start_with_response(Some(redirect.into_bytes()));
    let bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_unified_gateway(
                UnifiedGatewayConfig::new(None, false)
                    .with_upstreams(upstream.base_url.clone(), upstream.base_url.clone()),
            )
            .with_standalone_client_auth()
            .with_standalone_claude_credential(Arc::new(FixedStandaloneClaudeCredential)),
    )
    .unwrap();
    let body = r#"{"model":"claude-test","messages":[{"role":"user","content":"hello"}]}"#;
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), body),
    );
    assert_eq!(status(&response), 302, "{response}");
    assert!(!response.contains("upstream-claude-canary"));
    assert!(destination.requests().is_empty());
}

#[test]
fn standalone_sanitizes_upstream_error_bodies() {
    let upstream = FakeResponses::start_with_response(Some(raw_response(
        401,
        "Unauthorized",
        r#"{"error":{"message":"upstream-claude-canary"}}"#,
    )));
    let bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_unified_gateway(
                UnifiedGatewayConfig::new(None, false)
                    .with_upstreams(upstream.base_url.clone(), upstream.base_url.clone()),
            )
            .with_standalone_client_auth()
            .with_standalone_claude_credential(Arc::new(FixedStandaloneClaudeCredential)),
    )
    .unwrap();
    let body = r#"{"model":"claude-test","messages":[{"role":"user","content":"hello"}]}"#;
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), body),
    );
    assert_eq!(status(&response), 401, "{response}");
    assert!(!response.contains("upstream-claude-canary"));
    assert!(!response.contains(bridge.bearer_token()));
}

#[test]
fn standalone_refuses_claude_requests_without_upstream_credentials() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_unified_gateway(
                UnifiedGatewayConfig::new(None, false)
                    .with_upstreams(upstream.base_url.clone(), upstream.base_url.clone()),
            )
            .with_standalone_client_auth(),
    )
    .unwrap();
    let body = r#"{"model":"claude-test","messages":[{"role":"user","content":"hello"}]}"#;
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), body),
    );
    assert_eq!(status(&response), 503, "{response}");
    assert!(upstream.requests().is_empty());
}

fn authorized(method: &str, path: &str, token: &str, body: &str) -> String {
    format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn authorized_with_headers(
    method: &str,
    path: &str,
    token: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> String {
    let extra = headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect::<String>();
    format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// A Responses-shaped fake. Phase 2's seam passed an Anthropic body
/// straight through, so the end-to-end tests proved transport and auth but
/// nothing about translation; this one speaks the upstream protocol and
/// records what it was actually sent.
struct FakeResponses {
    base_url: String,
    requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl FakeResponses {
    fn start() -> Self {
        Self::start_with_response(None)
    }

    fn start_with_response(scripted: Option<Vec<u8>>) -> Self {
        Self::start_with_scripted_responses(vec![scripted.clone()], scripted)
    }

    fn start_with_responses(scripted: Vec<Option<Vec<u8>>>) -> Self {
        Self::start_with_scripted_responses(scripted, None)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "complexity ratchet baseline (zackees/ci.yml#229); split this function"
    )]
    fn start_with_scripted_responses(
        scripted: Vec<Option<Vec<u8>>>,
        fallback_response: Option<Vec<u8>>,
    ) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let scripted = std::sync::Arc::new(std::sync::Mutex::new(
            scripted
                .into_iter()
                .collect::<std::collections::VecDeque<Option<Vec<u8>>>>(),
        ));
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_requests = std::sync::Arc::clone(&requests);
        let thread_scripted = std::sync::Arc::clone(&scripted);
        let thread_fallback_response = fallback_response;
        let thread_shutdown = Arc::clone(&shutdown);
        let handle = thread::spawn(move || {
            while !thread_shutdown.load(Ordering::Acquire) {
                let (mut upstream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                upstream.set_nonblocking(false).unwrap();
                upstream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut raw = Vec::new();
                let mut byte = [0_u8; 1];
                while !raw.windows(4).any(|window| window == b"\r\n\r\n") {
                    match upstream.read(&mut byte) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => raw.push(byte[0]),
                    }
                }
                let head = String::from_utf8_lossy(&raw).to_string();
                let length = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                let mut request_body = vec![0_u8; length];
                if length > 0 {
                    let _ = upstream.read_exact(&mut request_body);
                }
                thread_requests
                    .lock()
                    .unwrap()
                    .push(format!("{head}{}", String::from_utf8_lossy(&request_body)));

                let scripted_reply = thread_scripted
                    .lock()
                    .unwrap()
                    .pop_front()
                    .flatten()
                    .or_else(|| thread_fallback_response.clone());
                if let Some(reply) = scripted_reply {
                    let _ = upstream.write_all(&reply);
                    let _ = upstream.flush();
                    let _ = upstream.shutdown(Shutdown::Both);
                    continue;
                }
                let events = concat!(
                    "event: response.created
data: {\"type\":\"response.created\"}

",
                    "event: response.output_text.delta
data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"bridged \"}

",
                    "event: response.output_text.delta
data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"reply\"}

",
                    "event: response.output_text.done
data: {\"type\":\"response.output_text.done\",\"output_index\":0,\"content_index\":0}

",
                    "event: response.completed
data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":4,\"output_tokens\":2}}}

",
                );
                let reply = format!(
                    "HTTP/1.1 200 OK
Content-Type: text/event-stream
Content-Length: {}
Connection: close

{events}",
                    events.len()
                );
                let _ = upstream.write_all(reply.as_bytes());
                let _ = upstream.flush();
                let _ = upstream.shutdown(Shutdown::Both);
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            requests,
            shutdown,
            handle: Some(handle),
        }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for FakeResponses {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn response_with_events(events: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{events}",
        events.len()
    )
    .into_bytes()
}

fn anthropic_usage_response(start_usage: &str, terminal_usage: &str) -> Vec<u8> {
    response_with_events(&format!(
        "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"usage\":{start_usage}}}}}\n\n\
         event: message_delta\ndata: {{\"type\":\"message_delta\",\"usage\":{terminal_usage}}}\n\n\
         event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
    ))
}

fn large_uncached_response() -> Vec<u8> {
    response_with_events(
        "event: response.created\ndata: {\"type\":\"response.created\"}\n\n\
         event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"ok\"}\n\n\
         event: response.output_text.done\ndata: {\"type\":\"response.output_text.done\",\"output_index\":0,\"content_index\":0}\n\n\
         event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":100000,\"output_tokens\":1,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n",
    )
}

fn large_cached_response() -> Vec<u8> {
    response_with_events(
        "event: response.created\ndata: {\"type\":\"response.created\"}\n\n\
         event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"ok\"}\n\n\
         event: response.output_text.done\ndata: {\"type\":\"response.output_text.done\",\"output_index\":0,\"content_index\":0}\n\n\
         event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":100000,\"output_tokens\":1,\"input_tokens_details\":{\"cached_tokens\":95000}}}}\n\n",
    )
}

fn context_length_failure_response() -> Vec<u8> {
    response_with_events(
        "event: response.created\ndata: {\"type\":\"response.created\"}\n\n\
         event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"type\":\"invalid_request\",\"code\":\"context_length_exceeded\"}}}\n\n",
    )
}

fn context_length_status_response() -> Vec<u8> {
    let body = r#"{"error":{"type":"invalid_request","code":"context_length_exceeded","message":"too large"}}"#;
    format!(
        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn not_found_response() -> Vec<u8> {
    let body = r#"{"error":{"type":"not_found_error","message":"not found"}}"#;
    format!(
        "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn incomplete_response() -> Vec<u8> {
    response_with_events(
        "event: response.created\ndata: {\"type\":\"response.created\"}\n\n\
         event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"truncated\"}\n\n\
         event: response.incomplete\ndata: {\"type\":\"response.incomplete\",\"response\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\n",
    )
}

fn recovery_success_response() -> Vec<u8> {
    response_with_events(
        "event: response.created\ndata: {\"type\":\"response.created\"}\n\n\
         event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"recovered\"}\n\n\
         event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"id\":\"msg_recovered\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"recovered\"}]}}\n\n\
         event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\n",
    )
}

#[test]
fn server_search_round_trips_sources_through_messages() {
    #[derive(serde::Deserialize)]
    struct UpstreamTool {
        #[serde(rename = "type")]
        kind: String,
    }
    #[derive(serde::Deserialize)]
    struct UpstreamPayload {
        tools: Vec<UpstreamTool>,
        include: Vec<String>,
    }
    #[derive(Debug, serde::Deserialize)]
    struct SearchInput {
        query: String,
    }
    #[derive(Debug, serde::Deserialize)]
    struct SearchResultItem {
        url: String,
    }
    #[derive(Debug, serde::Deserialize)]
    #[serde(tag = "type")]
    enum ResponseBlock {
        #[serde(rename = "server_tool_use")]
        ServerToolUse { input: SearchInput },
        #[serde(rename = "web_search_tool_result")]
        WebSearchToolResult { content: Vec<SearchResultItem> },
    }
    #[derive(serde::Deserialize)]
    struct MessagesResponse {
        content: Vec<ResponseBlock>,
    }

    let events = r#"event: response.output_item.done
data: {"type":"response.output_item.done","item":{"type":"web_search_call","id":"ws_1","status":"completed","action":{"type":"search","query":"example","sources":[{"type":"url","url":"https://example.org/"}]}}}

event: response.completed
data: {"type":"response.completed","response":{"usage":{"input_tokens":3,"output_tokens":1}}}

"#;
    let upstream = FakeResponses::start_with_response(Some(response_with_events(events)));
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let body = r#"{"model":"claude-x","messages":[{"role":"user","content":"find example"}],"tools":[{"type":"web_search_20250305","name":"web_search"}],"stream":false}"#;
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), body),
    );
    assert_eq!(status(&response), 200, "{response}");
    let sent = upstream.requests().remove(0);
    let payload: UpstreamPayload = serde_json::from_str(captured_body(&sent)).unwrap();
    assert_eq!(payload.tools.len(), 1);
    assert_eq!(payload.tools[0].kind, "web_search");
    assert!(payload
        .include
        .iter()
        .any(|item| item == "web_search_call.action.sources"));
    let result: MessagesResponse = serde_json::from_str(captured_body(&response)).unwrap();
    assert_eq!(result.content.len(), 2);
    match &result.content[0] {
        ResponseBlock::ServerToolUse { input } => assert_eq!(input.query, "example"),
        other => panic!("expected server_tool_use, got {other:?}"),
    }
    match &result.content[1] {
        ResponseBlock::WebSearchToolResult { content } => {
            assert_eq!(content.len(), 1);
            assert_eq!(content[0].url, "https://example.org/");
        }
        other => panic!("expected web_search_tool_result, got {other:?}"),
    }
}

#[test]
fn client_web_search_pauses_after_sourceless_failures_and_recovers_next_turn() {
    #[derive(serde::Deserialize)]
    struct UpstreamTool {
        #[serde(default)]
        name: String,
    }
    #[derive(serde::Deserialize)]
    struct UpstreamItem {
        #[serde(default)]
        role: String,
    }
    #[derive(serde::Deserialize)]
    struct UpstreamPayload {
        #[serde(default)]
        tools: Vec<UpstreamTool>,
        #[serde(default)]
        input: Vec<UpstreamItem>,
    }

    let upstream = FakeResponses::start_with_responses(vec![
        Some(recovery_success_response()),
        Some(recovery_success_response()),
    ]);
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let session_headers = [("X-Claude-Code-Session-Id", "search-pause-session")];

    let paused_body = serde_json::json!({
        "model": "claude-x",
        "stream": false,
        "tools": [{"name": "WebSearch"}, {"name": "Read"}],
        "messages": [
            {"role": "user", "content": "find docs"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "ws1", "name": "WebSearch", "input": {"query": "q1"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "ws1", "is_error": false, "content": "Web search results for query: q1\n\nSearch unavailable"}]},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "ws2", "name": "WebSearch", "input": {"query": "q2"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "ws2", "is_error": false, "content": "Web search results for query: q2\n\nSearch unavailable"}]}
        ]
    });
    let r1 = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            &paused_body.to_string(),
            &session_headers,
        ),
    );
    assert_eq!(status(&r1), 200, "{r1}");

    let mut next_turn_body = paused_body;
    next_turn_body["messages"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"role": "assistant", "content": "recovered"}));
    next_turn_body["messages"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"role": "user", "content": "try searching again"}));
    let r2 = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            &next_turn_body.to_string(),
            &session_headers,
        ),
    );
    assert_eq!(status(&r2), 200, "{r2}");

    let reqs = upstream.requests();
    assert_eq!(reqs.len(), 2);
    let p1: UpstreamPayload = serde_json::from_str(captured_body(&reqs[0])).unwrap();
    let p1_names: Vec<&str> = p1.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(p1_names, vec!["Read"]);
    assert!(p1.input.iter().any(|item| item.role == "developer"));

    let p2: UpstreamPayload = serde_json::from_str(captured_body(&reqs[1])).unwrap();
    let p2_names: Vec<&str> = p2.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(p2_names, vec!["WebSearch", "Read"]);
    assert!(!p2.input.iter().any(|item| item.role == "developer"));
}

fn function_call_response() -> Vec<u8> {
    response_with_events(
        "event: response.created\ndata: {\"type\":\"response.created\"}\n\n\
         event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_parent\",\"name\":\"Workflow\"}}\n\n\
         event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"{}\"}\n\n\
         event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_parent\",\"name\":\"Workflow\",\"arguments\":\"{}\"}}\n\n\
         event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\n",
    )
}

fn visible_transport_failure_response() -> Vec<u8> {
    let events = "event: response.created\ndata: {\"type\":\"response.created\"}\n\n\
                  event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"partial\"}\n\n";
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{events}",
        events.len() + 1024
    )
    .into_bytes()
}

fn failed_turn_replay_body(mut suffix: Vec<serde_json::Value>) -> String {
    let mut messages = vec![
        serde_json::json!({"role": "user", "content": "hi"}),
        serde_json::json!({
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": "call_parent",
                "name": "Workflow",
                "input": {},
            }],
        }),
        serde_json::json!({
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "call_parent",
                "content": "result-parent",
            }],
        }),
    ];
    messages.append(&mut suffix);
    serde_json::json!({
        "model": "claude-x",
        "messages": messages,
        "stream": true,
    })
    .to_string()
}

fn parallel_function_call_response(count: usize) -> Vec<u8> {
    let mut events =
        String::from("event: response.created\ndata: {\"type\":\"response.created\"}\n\n");
    for index in 0..count {
        events.push_str(&format!(
            "event: response.output_item.added\ndata: {{\"type\":\"response.output_item.added\",\"output_index\":{index},\"item\":{{\"type\":\"function_call\",\"call_id\":\"call_{index}\",\"name\":\"Bash\"}}}}\n\n\
             event: response.function_call_arguments.delta\ndata: {{\"type\":\"response.function_call_arguments.delta\",\"output_index\":{index},\"delta\":\"{{}}\"}}\n\n\
             event: response.output_item.done\ndata: {{\"type\":\"response.output_item.done\",\"output_index\":{index},\"item\":{{\"type\":\"function_call\",\"call_id\":\"call_{index}\",\"name\":\"Bash\",\"arguments\":\"{{}}\"}}}}\n\n"
        ));
    }
    events.push_str(
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":8}}}\n\n",
    );
    response_with_events(&events)
}

fn split_parallel_result_body(count: usize, include_every_result: bool) -> String {
    let calls = (0..count)
        .map(|index| {
            serde_json::json!({
                "type": "tool_use",
                "id": format!("call_{index}"),
                "name": "Bash",
                "input": {},
            })
        })
        .collect::<Vec<_>>();
    let mut messages = vec![
        serde_json::json!({"role": "user", "content": "inspect"}),
        serde_json::json!({"role": "assistant", "content": calls}),
    ];
    if include_every_result {
        messages.extend((0..count).map(|index| {
            serde_json::json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": format!("call_{index}"),
                    "content": format!("result-{index}"),
                }],
            })
        }));
    } else {
        messages.push(serde_json::json!({"role": "user", "content": "missing results"}));
    }
    serde_json::json!({
        "model": "claude-x",
        "messages": messages,
        "stream": false,
    })
    .to_string()
}

fn compact_success_response() -> Vec<u8> {
    let body = r#"{"output":[{"type":"compaction","id":"cmp_recovered","encrypted_content":"opaque-summary"}]}"#;
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// Config wired to a fake upstream, so POST /v1/messages exercises the real
/// translate -> upstream -> translate pipeline.
fn bridged_config(upstream: &FakeResponses) -> BridgeConfig {
    BridgeConfig::default().with_test_upstream_url(Some(upstream.base_url.clone()))
}

fn unified_config(
    anthropic: &FakeResponses,
    codex: &FakeResponses,
    deepseek: &FakeResponses,
) -> BridgeConfig {
    BridgeConfig::default()
        .with_test_upstream_url(Some(codex.base_url.clone()))
        .with_unified_gateway(
            UnifiedGatewayConfig::new(Some("deepseek-route-canary".to_string()), true)
                .with_upstreams(anthropic.base_url.clone(), deepseek.base_url.clone()),
        )
}

fn unified_request(
    bridge: &BridgeHandle,
    body: &str,
    session: &str,
    agent: Option<&str>,
) -> String {
    let mut headers = vec![
        (UNIFIED_GATEWAY_TOKEN_HEADER, bridge.bearer_token()),
        ("x-api-key", "claude-api-key-canary"),
        ("anthropic-version", "2023-06-01"),
        ("anthropic-beta", "oauth-2025-04-20,fixture-capability"),
        ("x-claude-code-session-id", session),
    ];
    if let Some(agent) = agent {
        headers.push(("x-claude-code-agent-id", agent));
    }
    request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages?beta=true",
            "claude-oauth-canary",
            body,
            &headers,
        ),
    )
}

fn captured_body(raw_request: &str) -> &str {
    raw_request
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .expect("captured HTTP body")
}

fn captured_header<'a>(raw_request: &'a str, name: &str) -> &'a str {
    raw_request
        .split("\r\n")
        .find_map(|line| {
            let (candidate, value) = line.split_once(':')?;
            candidate.eq_ignore_ascii_case(name).then_some(value.trim())
        })
        .unwrap_or_else(|| panic!("captured upstream header {name:?}: {raw_request}"))
}

/// The smallest request the translator accepts.
const PROBE_BODY: &str =
    r#"{"model":"claude-x","messages":[{"role":"user","content":"hi"}],"stream":false}"#;
const PROBE_STREAM_BODY: &str =
    r#"{"model":"claude-x","messages":[{"role":"user","content":"hi"}],"stream":true}"#;

#[test]
fn cache_health_fuse_stops_the_next_large_uncached_bridge_turn() {
    let upstream = FakeResponses::start_with_response(Some(large_uncached_response()));
    let directory = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = directory.path().join("bridge.jsonl");
    let mut bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_test_upstream_url(Some(upstream.base_url.clone()))
            .with_log_path(log_path.clone()),
    )
    .unwrap();
    let headers = [("X-Claude-Code-Session-Id", "raw-session-must-not-log")];
    for _ in 0..4 {
        let response = request(
            bridge.socket_addr(),
            &authorized_with_headers(
                "POST",
                "/v1/messages",
                bridge.bearer_token(),
                PROBE_BODY,
                &headers,
            ),
        );
        assert_eq!(status(&response), 200, "{response}");
    }
    let refused = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_BODY,
            &headers,
        ),
    );
    assert_eq!(status(&refused), 400, "{refused}");
    assert!(refused.contains("invalid_request_error"), "{refused}");
    assert!(!refused.contains("overloaded_error"), "{refused}");
    assert!(refused.contains("diff range"), "{refused}");
    assert!(refused.contains("not retryable"), "{refused}");
    assert_eq!(
        upstream.requests().len(),
        4,
        "the fuse blocks before upstream"
    );
    bridge.shutdown().unwrap();
    let log = std::fs::read_to_string(log_path).unwrap();
    assert!(log.contains("cache_health_fuse_refused"));
    assert!(!log.contains("raw-session-must-not-log"));
    assert!(!log.contains("\"content\":\"hi\""));
}

#[test]
fn terminal_codex_usage_is_published_to_the_session_status_writer() {
    let upstream = FakeResponses::start_with_response(Some(large_uncached_response()));
    let directory = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let writer = std::sync::Arc::new(crate::toast::statusline::StatusStateWriter::new(
        crate::toast::statusline::state_path(directory.path(), 77),
    ));
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    bridge.set_status_usage_writer(std::sync::Arc::clone(&writer));
    for agent in [None, Some("status-agent"), None] {
        let mut headers = vec![("X-Claude-Code-Session-Id", "status-session")];
        if let Some(agent) = agent {
            headers.push(("x-claude-code-agent-id", agent));
        }
        let response = request(
            bridge.socket_addr(),
            &authorized_with_headers(
                "POST",
                "/v1/messages",
                bridge.bearer_token(),
                PROBE_BODY,
                &headers,
            ),
        );
        assert_eq!(status(&response), 200, "{response}");
    }
    let usage = wait_for_status_usage(&writer, 3);
    assert_eq!(usage.request_count, 3);
    assert_eq!(usage.uncached_input_tokens, 300_000);
    // A title request can finish after the user's turn with a
    // different effort. Count it without changing the main label.
    let side = r#"{"model":"clud-claude-codex-astra@high","tools":[],"messages":[{"role":"user","content":"title"}],"stream":false}"#;
    let response = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            side,
            &[("X-Claude-Code-Session-Id", "status-session")],
        ),
    );
    assert_eq!(status(&response), 200, "{response}");
    assert_eq!(
        wait_for_status_usage(&writer, 4).model,
        "last gpt-6.3-astra@medium"
    );
    let cleared = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/_clud/context/clear",
            bridge.bearer_token(),
            r#"{"hook_event_name":"SessionStart","source":"clear","session_id":"status-session"}"#,
        ),
    );
    assert_eq!(status(&cleared), 204, "{cleared}");
    // `/clear` drops the previous conversation's totals at once (#2045).
    assert_eq!(writer.usage_snapshot().unwrap(), None);
    let response = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_BODY,
            &[("X-Claude-Code-Session-Id", "status-session")],
        ),
    );
    assert_eq!(status(&response), 200, "{response}");
    let usage = wait_for_status_usage(&writer, 1);
    assert_eq!(usage.provider, "codex");
    assert_eq!(usage.model, "last gpt-6.3-astra@medium");
    assert_eq!(usage.generation, 1);
    assert_eq!(usage.request_count, 1);
    assert_eq!(usage.cached_input_tokens, 0);
    assert_eq!(usage.uncached_input_tokens, 100_000);
    assert_eq!(usage.output_tokens, 1);
    // The first post-clear turn is cold.
    assert_eq!(usage.cache_health, "cold");
}

#[test]
fn compact_finished_marks_cache_boundary_for_post_compaction_turn_3384() {
    let upstream = FakeResponses::start_with_responses(vec![
        Some(large_uncached_response()),
        Some(compact_success_response()),
        Some(large_uncached_response()),
        Some(large_uncached_response()),
    ]);
    let directory = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let writer = std::sync::Arc::new(crate::toast::statusline::StatusStateWriter::new(
        crate::toast::statusline::state_path(directory.path(), 3384),
    ));
    let mut bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    bridge.set_status_usage_writer(std::sync::Arc::clone(&writer));
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();
    let headers = [("X-Claude-Code-Session-Id", "session-compact-boundary-3384")];

    // Turn 1: initial cold turn.
    let r1 = request(
        addr,
        &authorized_with_headers("POST", "/v1/messages", &token, PROBE_BODY, &headers),
    );
    assert_eq!(status(&r1), 200, "{r1}");
    // PreCompact marks a boundary, then Claude's large summary turn
    // consumes that cold slot.
    let compact = request(
        addr,
        &authorized(
            "POST",
            "/_clud/context/compact",
            &token,
            r#"{"hook_event_name":"PreCompact","trigger":"auto","session_id":"session-compact-boundary-3384"}"#,
        ),
    );
    assert_eq!(status(&compact), 204, "{compact}");
    let summarize = request(
        addr,
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            &token,
            r#"{"model":"claude-x","messages":[{"role":"user","content":"summarize"}],"tools":[{"name":"Read","description":"Read","input_schema":{"type":"object"}}],"stream":false}"#,
            &headers,
        ),
    );
    assert_eq!(status(&summarize), 200, "{summarize}");
    // SessionStart(compact) completes compaction and must mark a fresh
    // cache boundary for the new compacted prefix (#3384).
    let finished = request(
        addr,
        &authorized(
            "POST",
            "/_clud/context/compact-finished",
            &token,
            r#"{"hook_event_name":"SessionStart","source":"compact","session_id":"session-compact-boundary-3384"}"#,
        ),
    );
    assert_eq!(status(&finished), 204, "{finished}");
    // First post-compaction turn has 0% cached tokens on the new prefix;
    // it must be Cold (and never Degraded).
    let after = request(
        addr,
        &authorized_with_headers("POST", "/v1/messages", &token, PROBE_BODY, &headers),
    );
    assert_eq!(status(&after), 200, "{after}");
    let usage = wait_for_status_usage(&writer, 3);
    assert_eq!(usage.cache_health, "cold");
    bridge.shutdown().unwrap();
}

#[test]
fn in_pipeline_context_length_compaction_marks_cache_boundary_3384() {
    let upstream = FakeResponses::start_with_responses(vec![
        Some(large_uncached_response()),
        Some(large_cached_response()),
        Some(context_length_failure_response()),
        Some(compact_success_response()),
        Some(large_uncached_response()),
    ]);
    let directory = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let writer = std::sync::Arc::new(crate::toast::statusline::StatusStateWriter::new(
        crate::toast::statusline::state_path(directory.path(), 3385),
    ));
    let mut bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    bridge.set_status_usage_writer(std::sync::Arc::clone(&writer));
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();
    let headers = [("X-Claude-Code-Session-Id", "session-inline-compact-3384")];

    for expected_count in 1..=3 {
        let reply = request(
            addr,
            &authorized_with_headers("POST", "/v1/messages", &token, PROBE_BODY, &headers),
        );
        assert_eq!(status(&reply), 200, "{reply}");
        let _ = wait_for_status_usage(&writer, expected_count);
    }
    // Turn 3 recovered via in-pipeline compaction + retry; it must have
    // marked a fresh cache boundary and therefore report Cold (#3384).
    let usage = wait_for_status_usage(&writer, 3);
    assert_eq!(usage.cache_health, "cold");
    bridge.shutdown().unwrap();
}

#[test]
fn in_pipeline_compaction_marks_boundary_even_when_immediate_retry_fails_3384() {
    let upstream = FakeResponses::start_with_responses(vec![
        Some(large_uncached_response()),
        Some(large_cached_response()),
        Some(context_length_failure_response()),
        Some(compact_success_response()),
        Some(raw_response(
            400,
            "Bad Request",
            r#"{"error":{"type":"invalid_request_error","message":"transient retry rejection"}}"#,
        )),
        Some(large_uncached_response()),
    ]);
    let directory = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let writer = std::sync::Arc::new(crate::toast::statusline::StatusStateWriter::new(
        crate::toast::statusline::state_path(directory.path(), 3386),
    ));
    let mut bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    bridge.set_status_usage_writer(std::sync::Arc::clone(&writer));
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();
    let headers = [(
        "X-Claude-Code-Session-Id",
        "session-inline-compact-err-3384",
    )];

    for expected_count in 1..=2 {
        let reply = request(
            addr,
            &authorized_with_headers("POST", "/v1/messages", &token, PROBE_BODY, &headers),
        );
        assert_eq!(status(&reply), 200, "{reply}");
        let _ = wait_for_status_usage(&writer, expected_count);
    }
    // Turn 3 compacts history, then its immediate retry returns 400.
    let failed = request(
        addr,
        &authorized_with_headers("POST", "/v1/messages", &token, PROBE_BODY, &headers),
    );
    assert_eq!(status(&failed), 400, "{failed}");
    // Turn 4 runs on the new compacted prefix with 0% cache hit and must
    // observe the Cold boundary set when Turn 3 compacted (#3384).
    let next = request(
        addr,
        &authorized_with_headers("POST", "/v1/messages", &token, PROBE_BODY, &headers),
    );
    assert_eq!(status(&next), 200, "{next}");
    let usage = wait_for_status_usage(&writer, 3);
    assert_eq!(usage.cache_health, "cold");
    bridge.shutdown().unwrap();
}

#[test]
fn compact_clears_sticky_fuse_alert_toast_3384() {
    let upstream = FakeResponses::start_with_responses(vec![
        Some(large_uncached_response()),
        Some(large_uncached_response()),
        Some(large_uncached_response()),
        Some(large_uncached_response()),
        Some(compact_success_response()),
    ]);
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    bridge.set_toast_sink(crate::toast::ToastSink::Recorder(std::sync::Arc::clone(
        &events,
    )));
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();
    let headers = [(
        "X-Claude-Code-Session-Id",
        "session-compact-clear-toast-3384",
    )];
    let body = r#"{"model":"clud-claude-codex-astra","messages":[{"role":"user","content":"hi"}],"stream":false}"#;
    for _ in 0..4 {
        let reply = request(
            addr,
            &authorized_with_headers("POST", "/v1/messages", &token, body, &headers),
        );
        assert_eq!(status(&reply), 200, "{reply}");
    }
    let compact = request(
        addr,
        &authorized(
            "POST",
            "/_clud/context/compact",
            &token,
            r#"{"hook_event_name":"PreCompact","trigger":"manual","session_id":"session-compact-clear-toast-3384"}"#,
        ),
    );
    assert_eq!(status(&compact), 204, "{compact}");
    bridge.shutdown().unwrap();

    let recorded = events.lock().unwrap();
    assert_eq!(
        recorded.last(),
        Some(&crate::toast::ToastEvent::Close {
            key: CACHE_HEALTH_TOAST_KEY.to_string(),
        }),
        "{recorded:?}"
    );
}

#[test]
fn auxiliary_agent_recovery_does_not_clobber_main_sticky_fuse_toast_3393() {
    let upstream = FakeResponses::start_with_responses(vec![
        // Main: 4 large uncached turns -> FuseTripped (sticky Alert toast).
        Some(large_uncached_response()),
        Some(large_uncached_response()),
        Some(large_uncached_response()),
        Some(large_uncached_response()),
        // Agent: 3 large uncached turns -> Degraded, then 1 cached -> Healthy.
        Some(large_uncached_response()),
        Some(large_uncached_response()),
        Some(large_uncached_response()),
        Some(large_cached_response()),
    ]);
    let hub = crate::toast::ToastHub::new();
    let mut bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    bridge.set_toast_sink(crate::toast::ToastSink::Hub(std::sync::Arc::clone(&hub)));
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();
    let main_headers = [("X-Claude-Code-Session-Id", "session-iso-3393")];
    let agent_headers = [
        ("X-Claude-Code-Session-Id", "session-iso-3393"),
        ("x-claude-code-agent-id", "subagent-iso-3393"),
    ];
    let body = r#"{"model":"clud-claude-codex-astra","messages":[{"role":"user","content":"hi"}],"stream":false}"#;

    for _ in 0..4 {
        let reply = request(
            addr,
            &authorized_with_headers("POST", "/v1/messages", &token, body, &main_headers),
        );
        assert_eq!(status(&reply), 200, "{reply}");
    }
    for _ in 0..4 {
        let reply = request(
            addr,
            &authorized_with_headers("POST", "/v1/messages", &token, body, &agent_headers),
        );
        assert_eq!(status(&reply), 200, "{reply}");
    }
    bridge.shutdown().unwrap();

    let visible = hub
        .snapshot(Instant::now())
        .unwrap()
        .visible
        .expect("main's sticky FuseTripped alert must remain visible after agent recovers");
    assert_eq!(visible.key, CACHE_HEALTH_TOAST_KEY);
    assert_eq!(visible.severity, crate::toast::Severity::Alert);
    assert!(visible.expires_at.is_none());
}

#[test]
fn terminal_failure_toast_clears_and_rewarns_after_recovery_3393() {
    let status_usage: SharedStatusUsage = Arc::new(Mutex::new(StatusUsageState::default()));
    let hub = crate::toast::ToastHub::new();
    lock_state(&status_usage).unwrap().toast_sink = crate::toast::ToastSink::Hub(Arc::clone(&hub));
    let err = PipelineError::Upstream(crate::codex_upstream::UpstreamError::Credentials(
        CredentialFailure::Other("session expired"),
    ));
    assert!(err.is_terminal_account_failure());

    warn_once_on_terminal_failure(&err, Some(&status_usage));
    let first = hub
        .snapshot(Instant::now())
        .unwrap()
        .visible
        .expect("terminal failure alert should appear");
    assert_eq!(first.key, TERMINAL_FAILURE_TOAST_KEY);
    assert_eq!(first.severity, crate::toast::Severity::Alert);

    // Second failure before clear is suppressed by warn-once.
    warn_once_on_terminal_failure(&err, Some(&status_usage));
    assert!(lock_state(&status_usage).unwrap().terminal_failure_warned);

    // Clear removes the sticky alert and re-arms the gate.
    clear_terminal_failure_notice(&status_usage);
    assert!(hub.snapshot(Instant::now()).unwrap().visible.is_none());
    assert!(!lock_state(&status_usage).unwrap().terminal_failure_warned);

    // A later terminal failure warns again.
    warn_once_on_terminal_failure(&err, Some(&status_usage));
    let second = hub
        .snapshot(Instant::now())
        .unwrap()
        .visible
        .expect("terminal failure alert should re-arm after clear");
    assert_eq!(second.key, TERMINAL_FAILURE_TOAST_KEY);
}

#[test]
fn main_boundary_downgrades_sticky_fuse_when_agent_degraded_3393() {
    let status_usage: SharedStatusUsage = Arc::new(Mutex::new(StatusUsageState::default()));
    let hub = crate::toast::ToastHub::new();
    lock_state(&status_usage).unwrap().toast_sink = crate::toast::ToastSink::Hub(Arc::clone(&hub));
    let cache_health: SharedCacheHealth = Arc::new(Mutex::new(CacheHealthTracker::default()));
    sync_cache_boundary(&cache_health, &status_usage, "sess:main", 1);

    emit_cache_health_notice(&status_usage, "sess:main", CacheHealth::FuseTripped);
    emit_cache_health_notice(&status_usage, "sess:agent:a1", CacheHealth::Degraded);
    assert_eq!(
        hub.snapshot(Instant::now())
            .unwrap()
            .visible
            .unwrap()
            .severity,
        crate::toast::Severity::Alert
    );

    // Advancing main's boundary_epoch downgrades the visible toast to agent's expiring Warn.
    sync_cache_boundary(&cache_health, &status_usage, "sess:main", 2);
    let downgraded = hub
        .snapshot(Instant::now())
        .unwrap()
        .visible
        .expect("agent Degraded toast should replace main FuseTripped");
    assert_eq!(downgraded.severity, crate::toast::Severity::Warn);
    assert!(downgraded.expires_at.is_some());

    // Clearing an unrelated session must not republish or alter the active alert.
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    lock_state(&status_usage).unwrap().toast_sink =
        crate::toast::ToastSink::Recorder(Arc::clone(&events));
    clear_session_cache_alerts(&status_usage, "other-sess:");
    assert!(
        events.lock().unwrap().is_empty(),
        "unrelated session /clear must not republish active alerts"
    );
}

#[test]
fn history_append_rejected_resets_cache_health_to_cold_for_next_turn_3396() {
    let upstream = FakeResponses::start_with_responses(vec![
        Some(large_cached_response()),   // 1: Cold (1/2 items)
        Some(large_cached_response()),   // 2: Healthy (2/2 items)
        Some(large_cached_response()),   // 3: Healthy, 3 > 2 -> append rejected -> history.clear()
        Some(large_uncached_response()), // 4: re-seed after clear -> MUST be Cold
        Some(large_uncached_response()), // 5: 1st miss after Cold -> still Cold (no Degraded)
    ]);
    let limits = HistoryLimits {
        max_conversations: 4,
        max_items_per_conversation: 2,
        max_bytes_per_conversation: 64 * 1024,
    };
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_history_limits(limits)).unwrap();
    bridge.set_toast_sink(crate::toast::ToastSink::Recorder(Arc::clone(&events)));
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();
    let headers = [("X-Claude-Code-Session-Id", "session-append-3396")];

    for turn in 1..=5 {
        let body = format!(
            r#"{{"model":"clud-claude-codex-astra","messages":[{{"role":"user","content":"turn-{turn}"}}],"stream":false}}"#
        );
        let reply = request(
            addr,
            &authorized_with_headers("POST", "/v1/messages", &token, &body, &headers),
        );
        assert_eq!(status(&reply), 200, "{reply}");
    }
    bridge.shutdown().unwrap();

    // Confirm turn 3 genuinely cleared canonical history so turn 4 re-seeded.
    let requests = upstream.requests();
    let turn4_body: serde_json::Value = serde_json::from_str(
        requests[3]
            .split("\r\n\r\n")
            .nth(1)
            .expect("turn 4 upstream body"),
    )
    .expect("turn 4 JSON");
    assert_eq!(
        turn4_body["input"].as_array().unwrap().len(),
        1,
        "turn 4 must re-seed fresh history after turn 3 append rejection"
    );

    let recorded = events.lock().unwrap();
    assert!(
        recorded.is_empty(),
        "turn after history_append_rejected clear must start Cold, got toasts: {recorded:?}"
    );
}

#[test]
fn lru_eviction_of_main_marks_cold_boundary_and_logs_history_lru_evicted_3396() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = dir.path().join("bridge.jsonl");
    let upstream = FakeResponses::start_with_responses(vec![
        Some(large_cached_response()),   // sess-1: Cold
        Some(large_cached_response()),   // sess-1: Healthy
        Some(large_cached_response()),   // sess-2: Cold (slots 2/2)
        Some(large_cached_response()),   // sess-3: evicts sess-1!
        Some(large_uncached_response()), // sess-1 resumes: MUST be Cold
        Some(large_uncached_response()), // sess-1 1st miss after Cold -> still Cold
    ]);
    let limits = HistoryLimits {
        max_conversations: 2,
        max_items_per_conversation: 16,
        max_bytes_per_conversation: 64 * 1024,
    };
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut bridge = BridgeHandle::start(
        bridged_config(&upstream)
            .with_history_limits(limits)
            .with_log_path(log_path.clone()),
    )
    .unwrap();
    bridge.set_toast_sink(crate::toast::ToastSink::Recorder(Arc::clone(&events)));
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();
    let body = r#"{"model":"clud-claude-codex-astra","messages":[{"role":"user","content":"hi"}],"stream":false}"#;

    for session in ["s1", "s1", "s2", "s3", "s1", "s1"] {
        let reply = request(
            addr,
            &authorized_with_headers(
                "POST",
                "/v1/messages",
                &token,
                body,
                &[("X-Claude-Code-Session-Id", session)],
            ),
        );
        assert_eq!(status(&reply), 200, "{reply}");
    }
    bridge.shutdown().unwrap();

    let recorded = events.lock().unwrap();
    assert!(
        recorded.is_empty(),
        "evicted main resuming must start Cold without Degraded toast: {recorded:?}"
    );
    let log_contents = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        log_contents.contains("\"event\":\"history_lru_evicted\"")
            && log_contents.contains("\"conversation_scope\":\"main\""),
        "expected history_lru_evicted log event, got: {log_contents}"
    );
}

#[test]
fn auxiliary_degraded_does_not_clobber_main_status_usage_and_enriches_telemetry_3397() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = dir.path().join("bridge.jsonl");
    let status_writer = Arc::new(crate::toast::statusline::StatusStateWriter::new(
        crate::toast::statusline::state_path(dir.path(), 3397),
    ));
    let upstream = FakeResponses::start_with_responses(vec![
        Some(large_cached_response()),   // main 1: Cold
        Some(large_cached_response()),   // main 2: Healthy
        Some(large_uncached_response()), // agent 1: Cold
        Some(large_uncached_response()), // agent 2: 1st miss -> logged
        Some(large_uncached_response()), // agent 3: 2nd miss -> Degraded toast
        Some(large_cached_response()),   // agent 4: Healthy -> clears auxiliary_cache_health
        Some(large_uncached_response()), // agent 5: 1st miss
        Some(large_uncached_response()), // agent 6: 2nd miss -> Degraded
        Some(large_uncached_response()), // agent 7: 3rd miss -> FuseTripped (3/3) toast
    ]);
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();
    bridge.set_status_usage_writer(Arc::clone(&status_writer));
    bridge.set_toast_sink(crate::toast::ToastSink::Recorder(Arc::clone(&events)));
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();
    let main_headers = [("X-Claude-Code-Session-Id", "secret-session-3397")];
    let agent_headers = [
        ("X-Claude-Code-Session-Id", "secret-session-3397"),
        ("x-claude-code-agent-id", "secret-agent-3397"),
    ];
    let body = r#"{"model":"clud-claude-codex-astra","messages":[{"role":"user","content":"hi"}],"stream":false}"#;
    let send = |headers: &[(&str, &str)]| {
        let reply = request(
            addr,
            &authorized_with_headers("POST", "/v1/messages", &token, body, headers),
        );
        assert_eq!(status(&reply), 200, "{reply}");
    };

    for _ in 0..2 {
        send(&main_headers);
    }
    for _ in 0..3 {
        send(&agent_headers);
    }
    let degraded = wait_for_status_usage(&status_writer, 5);
    assert_eq!(degraded.cache_health, "healthy");
    assert_eq!(degraded.auxiliary_cache_health.as_deref(), Some("degraded"));

    // Cached turn on auxiliary clears auxiliary_cache_health immediately.
    send(&agent_headers);
    let recovered = wait_for_status_usage(&status_writer, 6);
    assert_eq!(recovered.cache_health, "healthy");
    assert_eq!(recovered.auxiliary_cache_health, None);

    // Three uncached turns trip the auxiliary fuse without clobbering main.
    for _ in 0..3 {
        send(&agent_headers);
    }
    bridge.shutdown().unwrap();

    let tripped = status_writer.usage_snapshot().unwrap().unwrap();
    assert_eq!(tripped.cache_health, "healthy");
    assert_eq!(
        tripped.auxiliary_cache_health.as_deref(),
        Some("fuse_tripped")
    );

    let recorded = events.lock().unwrap();
    let degraded_toast = match &recorded[0] {
        crate::toast::ToastEvent::Show(t) => t,
        other => panic!("expected Degraded Show toast first, got {other:?}"),
    };
    assert!(degraded_toast.text().contains("agent"));
    assert!(degraded_toast.text().contains("100K"));
    assert!(degraded_toast.text().contains("0%"));
    assert!(degraded_toast.text().contains("2/3"));
    let fuse_toast = match recorded.last() {
        Some(crate::toast::ToastEvent::Show(t)) => t,
        other => panic!("expected FuseTripped Show toast last, got {other:?}"),
    };
    assert!(fuse_toast.text().contains("agent"));
    assert!(fuse_toast.text().contains("100K"));
    assert!(fuse_toast.text().contains("0%"));
    assert!(fuse_toast.text().contains("3/3"));
    for text in [degraded_toast.text(), fuse_toast.text()] {
        assert!(
            !text.contains("secret-session-3397") && !text.contains("secret-agent-3397"),
            "toast leaked raw session/agent id: {text}"
        );
    }

    let log_contents = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        log_contents.contains("\"low_cache_turns\":1")
            && log_contents.contains("\"before\":\"cold\"")
            && log_contents.contains("\"after\":\"cold\"")
            && log_contents.contains("\"idle_gap_secs\":")
            && log_contents.contains("\"boundary_reason\":\"cold_start\""),
        "expected first-miss and cold_start forensic fields in bridge.jsonl, got:\n{log_contents}"
    );
}

#[test]
fn cache_health_boundary_epoch_logged_to_bridge_jsonl_3397() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = dir.path().join("bridge.jsonl");
    let upstream = FakeResponses::start_with_responses(vec![
        Some(large_cached_response()),
        Some(large_cached_response()),
        Some(large_uncached_response()),
    ]);
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();
    let headers = [("X-Claude-Code-Session-Id", "session-boundary-log-3397")];
    let body = r#"{"model":"clud-claude-codex-astra","messages":[{"role":"user","content":"hi"}],"stream":false}"#;

    for _ in 0..2 {
        let reply = request(
            addr,
            &authorized_with_headers("POST", "/v1/messages", &token, body, &headers),
        );
        assert_eq!(status(&reply), 200, "{reply}");
    }
    let finished = request(
        addr,
        &authorized(
            "POST",
            "/_clud/context/compact-finished",
            &token,
            r#"{"hook_event_name":"SessionStart","source":"compact","session_id":"session-boundary-log-3397"}"#,
        ),
    );
    assert_eq!(status(&finished), 204, "{finished}");
    let after = request(
        addr,
        &authorized_with_headers("POST", "/v1/messages", &token, body, &headers),
    );
    assert_eq!(status(&after), 200, "{after}");
    bridge.shutdown().unwrap();

    let log_contents = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        log_contents.contains("\"event\":\"cache_health_boundary\"")
            && log_contents.contains("\"boundary_reason\":\"boundary_epoch\""),
        "expected boundary_epoch forensic event in bridge.jsonl, got:\n{log_contents}"
    );
}

#[test]
fn proxy_status_usage_preserves_main_codex_cache_health_3397() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let writer = Arc::new(crate::toast::statusline::StatusStateWriter::new(
        crate::toast::statusline::state_path(dir.path(), 3398),
    ));
    let status_usage: SharedStatusUsage = Arc::new(Mutex::new(StatusUsageState::default()));
    {
        let mut st = lock_state(&status_usage).unwrap();
        st.writer = Some(Arc::clone(&writer));
        st.main_cache_health = Some(CacheHealth::Healthy);
    }
    publish_status_usage(
        &status_usage,
        AnthropicUsageProvider::Claude,
        "claude-haiku-4-5",
        TokenUsage {
            input_tokens: 1_000,
            cached_input_tokens: 0,
            output_tokens: 10,
        },
        "unavailable",
    );
    let usage = writer.usage_snapshot().unwrap().expect("published usage");
    assert_eq!(
        usage.cache_health, "healthy",
        "proxied turn must not overwrite main's Codex cache_health with unavailable"
    );
}

#[test]
fn cache_health_degraded_and_fuse_publish_toasts_and_clear_on_recovery_3384() {
    let upstream = FakeResponses::start_with_responses(vec![
        Some(large_uncached_response()), // 1: Cold
        Some(large_uncached_response()), // 2: 1st miss after cold -> still Cold
        Some(large_uncached_response()), // 3: 2nd consecutive miss -> Degraded (Warn toast)
        Some(large_cached_response()),   // 4: Healthy (Close toast)
        Some(large_uncached_response()), // 5: 1st miss after healthy -> still Healthy
        Some(large_uncached_response()), // 6: 2nd consecutive miss -> Degraded (Warn toast)
        Some(large_uncached_response()), // 7: 3rd consecutive miss -> FuseTripped (Alert toast)
    ]);
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    bridge.set_toast_sink(crate::toast::ToastSink::Recorder(std::sync::Arc::clone(
        &events,
    )));
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();
    let headers = [("X-Claude-Code-Session-Id", "session-toast-3384")];

    let body = r#"{"model":"clud-claude-codex-astra","messages":[{"role":"user","content":"hi"}],"stream":false}"#;
    for _ in 0..7 {
        let reply = request(
            addr,
            &authorized_with_headers("POST", "/v1/messages", &token, body, &headers),
        );
        assert_eq!(status(&reply), 200, "{reply}");
    }
    let cleared = request(
        addr,
        &authorized(
            "POST",
            "/_clud/context/clear",
            &token,
            r#"{"hook_event_name":"SessionStart","source":"clear","session_id":"session-toast-3384"}"#,
        ),
    );
    assert_eq!(status(&cleared), 204, "{cleared}");
    bridge.shutdown().unwrap();

    let recorded = events.lock().unwrap();
    assert_eq!(recorded.len(), 5, "{recorded:?}");
    match &recorded[0] {
        crate::toast::ToastEvent::Show(toast) => {
            assert_eq!(toast.key, CACHE_HEALTH_TOAST_KEY);
            assert_eq!(toast.severity, crate::toast::Severity::Warn);
            assert!(toast.expires_at.is_some());
            assert!(!toast.text().chars().any(char::is_control), "{toast:?}");
        }
        other => panic!("expected Warn toast on Degraded, got {other:?}"),
    }
    assert_eq!(
        recorded[1],
        crate::toast::ToastEvent::Close {
            key: CACHE_HEALTH_TOAST_KEY.to_string(),
        }
    );
    match &recorded[2] {
        crate::toast::ToastEvent::Show(toast) => {
            assert_eq!(toast.key, CACHE_HEALTH_TOAST_KEY);
            assert_eq!(toast.severity, crate::toast::Severity::Warn);
        }
        other => panic!("expected second Warn toast on Degraded, got {other:?}"),
    }
    match &recorded[3] {
        crate::toast::ToastEvent::Show(toast) => {
            assert_eq!(toast.key, CACHE_HEALTH_TOAST_KEY);
            assert_eq!(toast.severity, crate::toast::Severity::Alert);
            assert!(toast.expires_at.is_none());
            assert!(!toast.text().chars().any(char::is_control), "{toast:?}");
        }
        other => panic!("expected Alert toast on FuseTripped, got {other:?}"),
    }
    assert_eq!(
        recorded[4],
        crate::toast::ToastEvent::Close {
            key: CACHE_HEALTH_TOAST_KEY.to_string(),
        }
    );
}

/// The client can finish reading the HTTP response a few instructions
/// before the worker records its terminal telemetry. Wait only for the
/// local state write, never for a provider or a new request.
fn wait_for_status_usage(
    writer: &crate::toast::statusline::StatusStateWriter,
    request_count: u64,
) -> crate::toast::statusline::StatusUsage {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        if let Some(usage) = crate::toast::statusline::read_live_usage(
            writer.path(),
            crate::toast::statusline::now_ms(),
        ) {
            if usage.request_count == request_count {
                return usage;
            }
        }
        assert!(
            Instant::now() < deadline,
            "usage update {request_count} was not published"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn subagent_high_effort_request_is_counted_and_shown_on_the_statusline() {
    let upstream = FakeResponses::start_with_response(Some(large_uncached_response()));
    let directory = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let writer = std::sync::Arc::new(crate::toast::statusline::StatusStateWriter::new(
        crate::toast::statusline::state_path(directory.path(), 79),
    ));
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    bridge.set_status_usage_writer(std::sync::Arc::clone(&writer));
    for (agent, effort) in [(None, "medium"), (Some("effort-agent"), "high")] {
        let body = serde_json::json!({
            "model": "gpt-6-sol",
            "messages": [{"role": "user", "content": "effort fixture"}],
            "output_config": {"effort": effort},
            "stream": false,
        })
        .to_string();
        let mut headers = vec![("X-Claude-Code-Session-Id", "effort-session")];
        if let Some(agent) = agent {
            headers.push(("x-claude-code-agent-id", agent));
        }
        let _ = request(
            bridge.socket_addr(),
            &authorized_with_headers(
                "POST",
                "/v1/messages",
                bridge.bearer_token(),
                &body,
                &headers,
            ),
        );
    }
    let args = crate::toast::statusline::RunArgs {
        session_pid: 79,
        state_dir: directory.path().to_path_buf(),
        chain_b64: None,
    };
    let mut out = Vec::new();
    crate::toast::statusline::render_into_with_effort_env(
        &mut out,
        &args,
        b"{}",
        crate::toast::statusline::now_ms(),
        None,
    );
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("effort: medium"), "{text}");
    assert!(text.contains("agents: 1\u{d7}high"), "{text}");
}

#[test]
fn unified_anthropic_routes_publish_exact_launch_wide_usage_to_statusline() {
    let claude = FakeResponses::start_with_response(Some(anthropic_usage_response(
        r#"{"input_tokens":10,"cache_creation_input_tokens":20,"cache_read_input_tokens":30}"#,
        r#"{"output_tokens":4}"#,
    )));
    let codex = FakeResponses::start();
    let deepseek = FakeResponses::start_with_response(Some(anthropic_usage_response(
        r#"{"prompt_cache_hit_tokens":80,"prompt_cache_miss_tokens":20}"#,
        r#"{"completion_tokens":3}"#,
    )));
    let openrouter = FakeResponses::start_with_response(Some(anthropic_usage_response(
        r#"{"input_tokens":10,"cache_creation_input_tokens":5,"cache_read_input_tokens":35}"#,
        r#"{"output_tokens":2}"#,
    )));
    let config = BridgeConfig::default()
        .with_test_upstream_url(Some(codex.base_url.clone()))
        .with_unified_gateway(
            UnifiedGatewayConfig::new(Some("deepseek-status-key".to_string()), false)
                .with_openrouter(Some("openrouter-status-key".to_string()))
                .with_upstreams(claude.base_url.clone(), deepseek.base_url.clone())
                .with_openrouter_upstream(openrouter.base_url.clone()),
        );
    let directory = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let writer = std::sync::Arc::new(crate::toast::statusline::StatusStateWriter::new(
        crate::toast::statusline::state_path(directory.path(), 78),
    ));
    let bridge = BridgeHandle::start(config).unwrap();
    bridge.set_status_usage_writer(std::sync::Arc::clone(&writer));

    for (model, session) in [
        ("claude-opus-4-1", "native-status"),
        ("clud-claude-deepseek-v4-pro-0813", "deepseek-status"),
        ("clud-claude-openrouter-sonnet", "openrouter-status"),
    ] {
        let body = serde_json::json!({
            "model": model,
            "messages": [{"role": "user", "content": "status fixture"}],
            "stream": true,
        })
        .to_string();
        let response = request(
            bridge.socket_addr(),
            &authorized_with_headers(
                "POST",
                "/v1/messages",
                "claude-oauth-status",
                &body,
                &[
                    (UNIFIED_GATEWAY_TOKEN_HEADER, bridge.bearer_token()),
                    ("X-Claude-Code-Session-Id", session),
                    ("Anthropic-Version", "2023-06-01"),
                ],
            ),
        );
        assert_eq!(status(&response), 200, "{model}: {response}");
        assert!(response.contains("message_start"), "{model}: {response}");
    }

    let deadline = Instant::now() + Duration::from_secs(1);
    let usage = loop {
        if let Some(usage) = crate::toast::statusline::read_live_usage(
            writer.path(),
            crate::toast::statusline::now_ms(),
        ) {
            if usage.request_count == 3 {
                break usage;
            }
        }
        assert!(
            Instant::now() < deadline,
            "unified usage update was not published"
        );
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(usage.provider, "openrouter");
    assert_eq!(usage.model, "~anthropic/claude-sonnet-latest");
    assert_eq!(usage.request_count, 3);
    assert_eq!(usage.cached_input_tokens, 145);
    assert_eq!(usage.uncached_input_tokens, 65);
    assert_eq!(usage.output_tokens, 9);
    assert_eq!(usage.cache_health, "unavailable");
}

#[test]
fn concurrent_turns_recheck_the_fuse_after_the_prior_turn_commits_usage() {
    let upstream = FakeResponses::start_with_response(Some(large_uncached_response()));
    let mut bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_test_upstream_url(Some(upstream.base_url.clone()))
            // Align request handling so the old request-time preflight
            // would admit all five before any terminal usage arrived.
            .with_request_hold(Duration::from_millis(100)),
    )
    .unwrap();
    let session = [("X-Claude-Code-Session-Id", "concurrent-cache-health")];
    let address = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();
    #[expect(
        clippy::disallowed_types,
        reason = "test-only rendezvous barrier synchronizing parallel worker threads"
    )]
    let barrier = Arc::new(std::sync::Barrier::new(5));
    let mut statuses = thread::scope(|scope| {
        let mut turns = Vec::new();
        for _ in 0..5 {
            let barrier = Arc::clone(&barrier);
            let token = token.clone();
            turns.push(scope.spawn(move || {
                barrier.wait();
                let response = request(
                    address,
                    &authorized_with_headers("POST", "/v1/messages", &token, PROBE_BODY, &session),
                );
                status(&response)
            }));
        }
        turns
            .into_iter()
            .map(|turn| turn.join().unwrap())
            .collect::<Vec<_>>()
    });
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 200, 200, 200, 400]);
    assert_eq!(upstream.requests().len(), 4, "the fifth turn stays local");
    bridge.shutdown().unwrap();
}

/// One buffered Anthropic Messages body, as the upstream sends it.
fn chat_messages_response() -> Vec<u8> {
    let body = r#"{"id":"msg_chat_1","type":"message","role":"assistant","model":"claude-x","content":[{"type":"text","text":"hello from messages"}],"stop_reason":"end_turn","usage":{"input_tokens":11,"output_tokens":7}}"#;
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// The same turn as an Anthropic SSE stream.
fn chat_messages_stream() -> Vec<u8> {
    response_with_events(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_chat_2\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-x\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":9,\"output_tokens\":1}}}\n\n\
         event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
         event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello \"}}\n\n\
         event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
         event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":5}}\n\n\
         event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    )
}

fn chat_request(bridge: &BridgeHandle, body: &str, session: &str) -> String {
    request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/chat/completions",
            bridge.bearer_token(),
            body,
            &[
                (UNIFIED_GATEWAY_TOKEN_HEADER, bridge.bearer_token()),
                ("x-claude-code-session-id", session),
                ("content-type", "application/json"),
            ],
        ),
    )
}

fn ingress_cache_payload(responses: bool) -> serde_json::Value {
    let mut turns = serde_json::json!([
        {"role":"system", "content":[{"type":"text", "text":"instructions"}]},
        {"role":"user", "content":[{"type":"text", "text":"first"}]},
        {"role":"assistant", "content":"answer"},
        {"role":"user", "content":"second"}
    ]);
    if responses {
        turns[1]["content"][0]["type"] = serde_json::json!("input_text");
        serde_json::json!({"model":"claude-x", "input":turns,
            "tools":[{"type":"function", "name":"lookup", "parameters":{"type":"object"}}]})
    } else {
        serde_json::json!({"model":"claude-x", "messages":turns,
            "tools":[{"type":"function", "function":{"name":"lookup", "parameters":{"type":"object"}}}]})
    }
}

fn cached_ingress(request: &serde_json::Value, responses: bool) -> serde_json::Value {
    let bytes = serde_json::to_vec(request).unwrap();
    let translated = if responses {
        crate::responses_ingress::translate_responses_request(&bytes).unwrap()
    } else {
        crate::openai_ingress::translate_chat_request(&bytes).unwrap()
    };
    let cached = ingress_cached_body(
        &serde_json::to_vec(&translated).unwrap(),
        ConversationRoute::Claude,
        Some(ChatTranslation {
            model: "claude-x",
            dialect: if responses {
                ClientDialect::Responses
            } else {
                ClientDialect::OpenAi
            },
        }),
    )
    .unwrap();
    serde_json::from_slice(&cached).unwrap()
}

fn strip_cache_fields(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(object) => {
            object.remove("cache_control");
            for child in object.values_mut() {
                strip_cache_fields(child);
            }
        }
        serde_json::Value::Array(array) => {
            for child in array {
                strip_cache_fields(child);
            }
        }
        _ => {}
    }
}

// Serialize the ordered prompt content, excluding envelope delimiters and
// cache metadata. A newly appended turn must extend this exact byte prefix.
fn serialized_prompt_content(mut request: serde_json::Value) -> String {
    strip_cache_fields(&mut request);
    let mut serialized = String::new();
    for key in ["tools", "system", "messages"] {
        for item in request[key].as_array().unwrap() {
            serialized.push_str(&serde_json::to_string(item).unwrap());
        }
    }
    serialized
}

#[test]
fn openai_ingress_cache_control_preserves_content_prefix_across_turns() {
    for responses in [false, true] {
        let mut request = ingress_cache_payload(responses);
        let first = cached_ingress(&request, responses);
        let key = if responses { "input" } else { "messages" };
        request[key].as_array_mut().unwrap().extend([
            serde_json::json!({"role":"assistant", "content":"second answer"}),
            serde_json::json!({"role":"user", "content":"third"}),
        ]);
        let next = cached_ingress(&request, responses);
        for field in ["tools", "system"] {
            assert_eq!(first[field], next[field], "fixed breakpoint moved");
        }
        assert_eq!(
            first["messages"][0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(
            next["messages"][2]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert!(next["messages"][0]["content"][0]
            .get("cache_control")
            .is_none());
        for body in [&first, &next] {
            assert_eq!(body.to_string().matches("cache_control").count(), 3);
        }
        assert!(serialized_prompt_content(next).starts_with(&serialized_prompt_content(first)));
    }
}

#[test]
fn openai_ingress_cache_control_preserves_client_breakpoints_without_defaults() {
    for responses in [false, true] {
        for count in 1..=4 {
            let mut request = ingress_cache_payload(responses);
            let key = if responses { "input" } else { "messages" };
            let control = serde_json::json!({"type":"ephemeral", "ttl":"1h"});
            request[key][0]["content"][0]["cache_control"] = control.clone();
            if count >= 2 {
                request[key][1]["content"][0]["cache_control"] = control.clone();
            }
            if count >= 3 {
                request["tools"][0]["cache_control"] = control.clone();
            }
            if count == 4 {
                request[key][3]["content"] = serde_json::json!([
                    {"type":if responses {"input_text"} else {"text"}, "text":"second", "cache_control":control}
                ]);
            }
            let translated = cached_ingress(&request, responses);
            assert_eq!(
                translated.to_string().matches("cache_control").count(),
                count
            );
            assert_eq!(translated["system"][0]["cache_control"], control);
            assert_eq!(
                translated["messages"][0]["content"][0]
                    .get("cache_control")
                    .is_some(),
                count >= 2
            );
            assert_eq!(
                translated["tools"][0].get("cache_control").is_some(),
                count >= 3
            );
        }
    }
}

#[test]
fn openai_ingress_cache_control_excludes_automatic_cache_routes_and_native_clients() {
    let body = br#"{"tools":[{"name":"lookup"}],"system":[{"type":"text","text":"stable"}],"messages":[{"role":"user","content":[{"type":"text","text":"first"}]}]}"#;
    for route in [
        ConversationRoute::DeepSeek,
        ConversationRoute::Kimi,
        ConversationRoute::Codex,
    ] {
        for dialect in [ClientDialect::OpenAi, ClientDialect::Responses] {
            assert!(ingress_cached_body(
                body,
                route,
                Some(ChatTranslation {
                    model: "m",
                    dialect
                })
            )
            .is_none());
        }
    }
    assert!(ingress_cached_body(body, ConversationRoute::Claude, None).is_none());
    for route in [ConversationRoute::Claude, ConversationRoute::OpenRouter] {
        let cached = ingress_cached_body(
            body,
            route,
            Some(ChatTranslation {
                model: "m",
                dialect: ClientDialect::OpenAi,
            }),
        )
        .unwrap();
        let cached = String::from_utf8(cached).unwrap();
        assert_eq!(cached.matches("cache_control").count(), 2);
    }
}

#[test]
fn openai_ingress_cache_control_reaches_anthropic() {
    for responses in [false, true] {
        let anthropic = FakeResponses::start_with_response(Some(chat_messages_response()));
        let codex = FakeResponses::start_with_response(None);
        let deepseek = FakeResponses::start_with_response(None);
        let mut bridge =
            BridgeHandle::start(unified_config(&anthropic, &codex, &deepseek)).unwrap();
        let mut body = serde_json::json!({
            "model": "claude-x",
            "tools": [{"type":"function", "function":{
                "name":"lookup", "parameters":{"type":"object"}}}],
            "messages": [
                {"role":"system", "content":"stable instructions"},
                {"role":"user", "content":"first question"},
                {"role":"assistant", "content":"first answer"},
                {"role":"user", "content":"second question"}
            ]
        });
        if responses {
            body["input"] = body.as_object_mut().unwrap().remove("messages").unwrap();
            body["tools"] = serde_json::json!([
                {"type":"function", "name":"lookup", "parameters":{"type":"object"}}
            ]);
        }
        let response = if responses {
            responses_request(&bridge, &body.to_string(), "cache-responses")
        } else {
            chat_request(&bridge, &body.to_string(), "cache-chat")
        };
        assert_eq!(status(&response), 200, "{response}");
        let sent: serde_json::Value =
            serde_json::from_str(captured_body(&anthropic.requests()[0])).unwrap();
        assert_eq!(sent["tools"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(sent["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(
            sent["messages"][0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        bridge.shutdown().unwrap();
    }
}

/// `POST /v1/chat/completions` is translated in, routed by the ladder the
/// gateway already owns, and translated back out.
#[test]
fn chat_completions_answers_in_the_openai_shape() {
    let anthropic = FakeResponses::start_with_response(Some(chat_messages_response()));
    let codex = FakeResponses::start_with_response(None);
    let deepseek = FakeResponses::start_with_response(None);
    let mut bridge = BridgeHandle::start(unified_config(&anthropic, &codex, &deepseek)).unwrap();
    let body = r#"{"model":"claude-x","messages":[{"role":"user","content":"hi"}],"stream":false}"#;
    let response = chat_request(&bridge, body, "chat-shaped-session");
    assert_eq!(status(&response), 200, "{response}");
    assert!(response.contains("chat.completion"), "{response}");
    assert!(response.contains("hello from messages"), "{response}");
    assert!(
        response.contains("\"finish_reason\":\"stop\""),
        "{response}"
    );
    // The request that reached the upstream was a Messages request.
    let sent = anthropic.requests();
    assert_eq!(sent.len(), 1, "{}", sent.len());
    assert!(sent[0].contains("\"messages\""), "{}", sent[0]);
    assert!(
        !sent[0].contains("\"max_completion_tokens\""),
        "{}",
        sent[0]
    );
    bridge.shutdown().unwrap();
}

fn completions_request(bridge: &BridgeHandle, body: &str, session: &str) -> String {
    request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/completions",
            bridge.bearer_token(),
            body,
            &[
                (UNIFIED_GATEWAY_TOKEN_HEADER, bridge.bearer_token()),
                ("x-claude-code-session-id", session),
                ("content-type", "application/json"),
            ],
        ),
    )
}

/// `POST /v1/completions` is the legacy OpenAI door: one prompt in, one
/// `text_completion` out, over the same Messages ladder.
#[test]
fn completions_answers_in_the_text_completion_shape() {
    let anthropic = FakeResponses::start_with_response(Some(chat_messages_response()));
    let codex = FakeResponses::start_with_response(None);
    let deepseek = FakeResponses::start_with_response(None);
    let mut bridge = BridgeHandle::start(unified_config(&anthropic, &codex, &deepseek)).unwrap();
    let body = r#"{"model":"claude-x","prompt":"say hi","max_tokens":16}"#;
    let response = completions_request(&bridge, body, "completions-session");
    assert_eq!(status(&response), 200, "{response}");
    assert!(
        response.contains("\"object\":\"text_completion\""),
        "{response}"
    );
    assert!(
        response.contains("\"text\":\"hello from messages\""),
        "{response}"
    );
    assert!(
        response.contains("\"finish_reason\":\"stop\""),
        "{response}"
    );
    // The prompt reached the upstream as a Messages user turn.
    let sent = anthropic.requests();
    assert_eq!(sent.len(), 1, "{}", sent.len());
    assert!(sent[0].contains("\"role\":\"user\""), "{}", sent[0]);
    assert!(sent[0].contains("say hi"), "{}", sent[0]);
    assert!(!sent[0].contains("\"prompt\""), "{}", sent[0]);
    bridge.shutdown().unwrap();
}

/// A `stream: true` completions client receives `text_completion` chunks
/// terminated by `[DONE]`, not chat chunks.
#[test]
fn completions_streams_text_completion_chunks() {
    let anthropic = FakeResponses::start_with_response(Some(chat_messages_stream()));
    let codex = FakeResponses::start_with_response(None);
    let deepseek = FakeResponses::start_with_response(None);
    let mut bridge = BridgeHandle::start(unified_config(&anthropic, &codex, &deepseek)).unwrap();
    let body = r#"{"model":"claude-x","prompt":"say hi","stream":true}"#;
    let response = completions_request(&bridge, body, "completions-stream-session");
    assert_eq!(status(&response), 200, "{response}");
    assert!(
        response.contains("\"object\":\"text_completion\""),
        "{response}"
    );
    assert!(!response.contains("chat.completion.chunk"), "{response}");
    assert!(response.contains("hello "), "{response}");
    assert!(response.contains("data: [DONE]"), "{response}");
    bridge.shutdown().unwrap();
}

/// A knob the gateway cannot honour is refused locally, in the OpenAI error
/// envelope, without spending an upstream turn.
#[test]
fn completions_refuses_multiple_choices_before_the_ladder() {
    let anthropic = FakeResponses::start_with_response(Some(chat_messages_response()));
    let codex = FakeResponses::start_with_response(None);
    let deepseek = FakeResponses::start_with_response(None);
    let mut bridge = BridgeHandle::start(unified_config(&anthropic, &codex, &deepseek)).unwrap();
    let body = r#"{"model":"claude-x","prompt":"say hi","n":3}"#;
    let response = completions_request(&bridge, body, "completions-refusal-session");
    assert_eq!(status(&response), 400, "{response}");
    assert!(response.contains("\"error\""), "{response}");
    assert!(response.contains("`n`"), "{response}");
    assert!(anthropic.requests().is_empty(), "no upstream turn is spent");
    bridge.shutdown().unwrap();
}

/// The standalone (served) surface suppresses upstream error detail. A chat
/// caller must still receive an OpenAI envelope: the suppression path used
/// to answer with the Anthropic shape, which an OpenAI client cannot parse.
#[test]
fn standalone_chat_failure_keeps_the_openai_error_shape() {
    let failure = {
        let body =
            r#"{"type":"error","error":{"type":"api_error","message":"upstream secret detail"}}"#;
        format!(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    };
    let anthropic = FakeResponses::start_with_response(Some(failure));
    let codex = FakeResponses::start_with_response(None);
    let deepseek = FakeResponses::start_with_response(None);
    let mut bridge = BridgeHandle::start(
        unified_config(&anthropic, &codex, &deepseek)
            .with_standalone_client_auth()
            // Without an upstream credential the route refuses before it
            // ever reaches the fake; the failure under test is the
            // upstream's, so supply one.
            .with_standalone_claude_credential(Arc::new(FixedStandaloneClaudeCredential)),
    )
    .unwrap();
    let body = r#"{"model":"claude-x","messages":[{"role":"user","content":"hi"}],"stream":false}"#;
    let response = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/chat/completions",
            bridge.bearer_token(),
            body,
            &[("content-type", "application/json")],
        ),
    );
    assert_eq!(status(&response), 500, "{response}");
    let expected = String::from_utf8(crate::openai_ingress::render_chat_error(
        500,
        "the upstream route refused this turn",
    ))
    .unwrap();
    assert!(
        response.contains(&expected),
        "expected the OpenAI envelope {expected}, got {response}"
    );
    assert!(
        !response.contains("bridge error"),
        "the Anthropic sanitized body leaked to a chat client: {response}"
    );
    assert!(
        !response.contains("upstream secret detail"),
        "sanitization leaked the upstream message: {response}"
    );
    bridge.shutdown().unwrap();
}

/// A served chat caller with no configured upstream credential is refused in
/// the OpenAI shape rather than the Anthropic one.
#[test]
fn standalone_chat_without_a_credential_is_refused_in_the_openai_shape() {
    let anthropic = FakeResponses::start_with_response(None);
    let codex = FakeResponses::start_with_response(None);
    let deepseek = FakeResponses::start_with_response(None);
    let mut bridge = BridgeHandle::start(
        unified_config(&anthropic, &codex, &deepseek).with_standalone_client_auth(),
    )
    .unwrap();
    let body = r#"{"model":"claude-x","messages":[{"role":"user","content":"hi"}],"stream":false}"#;
    let response = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/chat/completions",
            bridge.bearer_token(),
            body,
            &[("content-type", "application/json")],
        ),
    );
    assert_eq!(status(&response), 503, "{response}");
    assert!(
        response.contains("the served backend has no usable upstream credential"),
        "{response}"
    );
    assert!(
        !response.contains("bridge error"),
        "the Anthropic sanitized body leaked to a chat client: {response}"
    );
    bridge.shutdown().unwrap();
}

/// The streaming half keeps its framing: OpenAI chunks, then `[DONE]`.
#[test]
fn chat_completions_streams_openai_chunks_then_done() {
    let anthropic = FakeResponses::start_with_response(Some(chat_messages_stream()));
    let codex = FakeResponses::start_with_response(None);
    let deepseek = FakeResponses::start_with_response(None);
    let mut bridge = BridgeHandle::start(unified_config(&anthropic, &codex, &deepseek)).unwrap();
    let body = r#"{"model":"claude-x","messages":[{"role":"user","content":"hi"}],"stream":true}"#;
    let response = chat_request(&bridge, body, "chat-stream-session");
    assert_eq!(status(&response), 200, "{response}");
    assert!(response.contains("text/event-stream"), "{response}");
    assert!(response.contains("chat.completion.chunk"), "{response}");
    assert!(response.contains("hello "), "{response}");
    assert!(response.contains("data: [DONE]"), "{response}");
    bridge.shutdown().unwrap();
}

/// A part clud has no Anthropic spelling for is refused, not dropped, and
/// the refusal is an OpenAI error envelope.
#[test]
fn chat_completions_refuses_an_untranslatable_part() {
    let anthropic = FakeResponses::start_with_response(Some(chat_messages_response()));
    let codex = FakeResponses::start_with_response(None);
    let deepseek = FakeResponses::start_with_response(None);
    let mut bridge = BridgeHandle::start(unified_config(&anthropic, &codex, &deepseek)).unwrap();
    let body = r#"{"model":"claude-x","messages":[{"role":"user","content":[{"type":"input_audio","input_audio":{"data":"AAA","format":"wav"}}]}],"stream":false}"#;
    let response = chat_request(&bridge, body, "chat-refused-session");
    assert_eq!(status(&response), 400, "{response}");
    assert!(response.contains("invalid_request_error"), "{response}");
    assert!(response.contains("input_audio"), "{response}");
    assert!(
        anthropic.requests().is_empty(),
        "a refused turn must not reach the upstream"
    );
    bridge.shutdown().unwrap();
}

/// A Codex model on the OpenAI door is served: the Messages turn is
/// captured and translated back to a `chat.completion` (codex_chat.rs).
#[test]
fn chat_completions_serves_a_codex_model() {
    let anthropic = FakeResponses::start_with_response(Some(chat_messages_response()));
    let codex = FakeResponses::start_with_response(None);
    let deepseek = FakeResponses::start_with_response(None);
    let mut bridge = BridgeHandle::start(unified_config(&anthropic, &codex, &deepseek)).unwrap();
    let body =
        r#"{"model":"codex-sol","messages":[{"role":"user","content":"hi"}],"stream":false}"#;
    let response = chat_request(&bridge, body, "chat-codex-session");
    assert_eq!(status(&response), 200, "{response}");
    assert!(response.contains("\"chat.completion\""), "{response}");
    assert!(!codex.requests().is_empty(), "the turn must reach Codex");
    assert!(
        anthropic.requests().is_empty(),
        "a Codex turn never reaches Claude"
    );
    bridge.shutdown().unwrap();
}

/// The streamed Codex chat turn ends as OpenAI chunks and `[DONE]`.
#[test]
fn chat_completions_streams_a_codex_model() {
    let anthropic = FakeResponses::start_with_response(Some(chat_messages_response()));
    let codex = FakeResponses::start_with_response(None);
    let deepseek = FakeResponses::start_with_response(None);
    let mut bridge = BridgeHandle::start(unified_config(&anthropic, &codex, &deepseek)).unwrap();
    let body = r#"{"model":"codex-sol","messages":[{"role":"user","content":"hi"}],"stream":true}"#;
    let response = chat_request(&bridge, body, "chat-codex-stream-session");
    assert_eq!(status(&response), 200, "{response}");
    assert!(response.contains("chat.completion.chunk"), "{response}");
    assert!(response.contains("data: [DONE]"), "{response}");
    assert!(!codex.requests().is_empty(), "the turn must reach Codex");
    bridge.shutdown().unwrap();
}

/// A launch with no unified gateway has no OpenAI surface at all, and says
/// so in the shape its client speaks.
#[test]
fn chat_completions_is_refused_without_a_unified_gateway() {
    let upstream = FakeResponses::start_with_response(Some(chat_messages_response()));
    let mut bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let body = r#"{"model":"claude-x","messages":[{"role":"user","content":"hi"}],"stream":false}"#;
    let response = chat_request(&bridge, body, "chat-no-gateway-session");
    assert_eq!(status(&response), 501, "{response}");
    assert!(response.contains("service_unavailable_error"), "{response}");
    assert!(upstream.requests().is_empty(), "{response}");
    bridge.shutdown().unwrap();
}

/// Send one Responses-shaped turn.
fn responses_request(bridge: &BridgeHandle, body: &str, session: &str) -> String {
    request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/responses",
            bridge.bearer_token(),
            body,
            &[
                (UNIFIED_GATEWAY_TOKEN_HEADER, bridge.bearer_token()),
                ("x-claude-code-session-id", session),
                ("content-type", "application/json"),
            ],
        ),
    )
}

/// `POST /v1/responses` is translated in, served by the same relay, and
/// answered as a Responses `response` object.
#[test]
fn responses_answers_in_the_responses_shape() {
    let anthropic = FakeResponses::start_with_response(Some(chat_messages_response()));
    let codex = FakeResponses::start_with_response(None);
    let deepseek = FakeResponses::start_with_response(None);
    let mut bridge = BridgeHandle::start(unified_config(&anthropic, &codex, &deepseek)).unwrap();
    let body = r#"{"model":"claude-x","input":[{"role":"user","content":[{"type":"input_text","text":"hi"}]}],"stream":false}"#;
    let response = responses_request(&bridge, body, "responses-session");
    assert_eq!(status(&response), 200, "{response}");
    assert!(response.contains("\"object\":\"response\""), "{response}");
    assert!(response.contains("\"type\":\"output_text\""), "{response}");
    assert!(response.contains("hello from messages"), "{response}");
    assert!(response.contains("\"status\":\"completed\""), "{response}");
    assert!(
        !response.contains("chat.completion"),
        "a Responses client got a chat.completion: {response}"
    );
    // The request that reached the upstream was a Messages request.
    let sent = anthropic.requests();
    assert_eq!(sent.len(), 1, "{}", sent.len());
    assert!(sent[0].contains("\"messages\""), "{}", sent[0]);
    assert!(!sent[0].contains("\"input\""), "{}", sent[0]);
    bridge.shutdown().unwrap();
}

/// The streaming half speaks the Responses event vocabulary, not chat chunks.
#[test]
fn responses_streams_response_events() {
    let anthropic = FakeResponses::start_with_response(Some(chat_messages_stream()));
    let codex = FakeResponses::start_with_response(None);
    let deepseek = FakeResponses::start_with_response(None);
    let mut bridge = BridgeHandle::start(unified_config(&anthropic, &codex, &deepseek)).unwrap();
    let body = r#"{"model":"claude-x","input":[{"role":"user","content":[{"type":"input_text","text":"hi"}]}],"stream":true}"#;
    let response = responses_request(&bridge, body, "responses-stream-session");
    assert_eq!(status(&response), 200, "{response}");
    assert!(response.contains("text/event-stream"), "{response}");
    assert!(response.contains("event: response.created"), "{response}");
    assert!(
        response.contains("event: response.output_text.delta"),
        "{response}"
    );
    assert!(response.contains("event: response.completed"), "{response}");
    assert!(
        !response.contains("chat.completion.chunk"),
        "a Responses client got a chat chunk: {response}"
    );
    assert!(
        !response.contains("data: [DONE]"),
        "a Responses stream must not end with the chat sentinel: {response}"
    );
    bridge.shutdown().unwrap();
}

/// A part clud has no Anthropic spelling for is refused, not dropped, and
/// the refusal is a Responses-shaped error envelope.
#[test]
fn responses_refuses_a_builtin_tool_in_the_responses_shape() {
    let anthropic = FakeResponses::start_with_response(Some(chat_messages_response()));
    let codex = FakeResponses::start_with_response(None);
    let deepseek = FakeResponses::start_with_response(None);
    let mut bridge = BridgeHandle::start(unified_config(&anthropic, &codex, &deepseek)).unwrap();
    let body = r#"{"model":"claude-x","input":[{"role":"user","content":[{"type":"input_text","text":"hi"}]}],"tools":[{"type":"web_search"}],"stream":false}"#;
    let response = responses_request(&bridge, body, "responses-refused-session");
    assert_eq!(status(&response), 400, "{response}");
    assert!(response.contains("invalid_request_error"), "{response}");
    assert!(response.contains("web_search"), "{response}");
    assert!(
        anthropic.requests().is_empty(),
        "a refused turn must not reach the upstream"
    );
    bridge.shutdown().unwrap();
}

/// A launch with no unified gateway has no Responses surface, and says so in
/// the shape its client speaks.
#[test]
fn responses_is_refused_without_a_unified_gateway() {
    let upstream = FakeResponses::start_with_response(Some(chat_messages_response()));
    let mut bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let body = r#"{"model":"claude-x","input":[{"role":"user","content":[{"type":"input_text","text":"hi"}]}],"stream":false}"#;
    let response = responses_request(&bridge, body, "responses-no-gateway-session");
    assert_eq!(status(&response), 501, "{response}");
    assert!(response.contains("service_unavailable_error"), "{response}");
    assert!(upstream.requests().is_empty(), "{response}");
    bridge.shutdown().unwrap();
}

fn status(response: &str) -> u16 {
    response
        .split_whitespace()
        .nth(1)
        .expect("HTTP status")
        .parse()
        .unwrap()
}

/// Send one compaction body on the Responses compaction door.
///
/// The unified token header rides along so the same helper works in both
/// gateway modes: a unified bridge authenticates on it before routing.
fn responses_compact_request(bridge: &BridgeHandle, body: &str) -> String {
    request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/responses/compact",
            bridge.bearer_token(),
            body,
            &[
                (UNIFIED_GATEWAY_TOKEN_HEADER, bridge.bearer_token()),
                ("x-claude-code-session-id", "compact-session"),
                ("content-type", "application/json"),
            ],
        ),
    )
}

/// `POST /v1/responses/compact` is a Codex passthrough: the upstream's own
/// answer reaches the client, and the body it received has no `stream` key.
#[test]
fn responses_compact_relays_the_codex_answer_verbatim() {
    let codex = FakeResponses::start_with_response(Some(compact_success_response()));
    let mut bridge = BridgeHandle::start(bridged_config(&codex)).unwrap();
    let body = r#"{"model":"gpt-5.1-codex","input":[],"stream":false}"#;
    let response = responses_compact_request(&bridge, body);
    assert_eq!(status(&response), 200, "{response}");
    assert!(
        response.contains("\"encrypted_content\":\"opaque-summary\""),
        "{response}"
    );
    let forwarded = codex.requests();
    assert_eq!(forwarded.len(), 1, "one attempt, never retried");
    let upstream = captured_body(&forwarded[0]);
    assert!(
        upstream.contains("\"model\":\"gpt-5.1-codex\""),
        "the client's model reaches the backend: {upstream}"
    );
    assert!(
        !upstream.contains("\"stream\""),
        "upstream deletes the stream key on this door: {upstream}"
    );
    bridge.shutdown().unwrap();
}

/// A streaming compaction is refused locally, in the Responses envelope, and
/// never reaches the backend.
#[test]
fn responses_compact_refuses_a_streaming_body() {
    let codex = FakeResponses::start_with_response(Some(compact_success_response()));
    let mut bridge = BridgeHandle::start(bridged_config(&codex)).unwrap();
    let body = r#"{"model":"gpt-5.1-codex","input":[],"stream":true}"#;
    let response = responses_compact_request(&bridge, body);
    assert_eq!(status(&response), 400, "{response}");
    assert!(
        response.contains("Streaming not supported for compact responses"),
        "{response}"
    );
    assert!(
        codex.requests().is_empty(),
        "a refused body must not be spent"
    );
    bridge.shutdown().unwrap();
}

/// Without `--codex` the door names the flag instead of reporting a bare 404.
#[test]
fn responses_compact_is_refused_without_the_codex_route() {
    let upstream = FakeResponses::start_with_response(Some(chat_messages_response()));
    let mut bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_test_upstream_url(Some(upstream.base_url.clone()))
            .with_unified_gateway(UnifiedGatewayConfig::new(
                Some("deepseek-route-canary".to_string()),
                false,
            )),
    )
    .unwrap();
    let body = r#"{"model":"gpt-5.1-codex","input":[]}"#;
    let response = responses_compact_request(&bridge, body);
    assert_eq!(status(&response), 501, "{response}");
    assert!(response.contains("--codex"), "{response}");
    assert!(upstream.requests().is_empty(), "{response}");
    bridge.shutdown().unwrap();
}

/// Best-effort RSS snapshot for the opt-in bridge benchmark. It is a
/// reported observation, not a test threshold: host allocators and test
/// harnesses make an absolute memory limit flaky across target lanes.
fn current_rss_bytes() -> u64 {
    let pid = Pid::from_u32(std::process::id());
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_memory(),
    );
    system.process(pid).map_or(0, |process| process.memory())
}

#[test]
fn default_502_is_persisted_with_safe_diagnostics() {
    let secret = "sk-abcdefghijklmnopqrstuvwxyz0123456789SECRET";
    let body = format!(r#"{{"error":{{"message":"bad gateway {secret}"}}}}"#);
    let reply = format!(
        "HTTP/1.1 502 Bad Gateway\r\nContent-Type: application/json\r\ncf-ray: ray_772\r\nx-request-id: req_772\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes();
    let upstream = FakeResponses::start_with_response(Some(reply));
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let config = bridged_config(&upstream).with_log_path(log_path.clone());
    let mut bridge = BridgeHandle::start(config).unwrap();
    let bearer = bridge.bearer_token().to_string();
    let base_url = upstream.base_url.clone();
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    assert_eq!(status(&response), 502);
    bridge.shutdown().unwrap();

    let text = std::fs::read_to_string(log_path).unwrap();
    let outcomes: Vec<_> = terminal_failures(&text).collect();
    assert_eq!(outcomes.len(), 1);
    let outcome = &outcomes[0];
    assert_eq!(outcome.upstream_status, Some(502));
    assert_eq!(outcome.trace.operation, Operation::MessagesComplete);
    let attempts: Vec<_> = text
        .lines()
        .filter_map(|line| match serde_json::from_str::<Event>(line).unwrap() {
            Event::UpstreamAttempt { trace, .. } => {
                assert_eq!(trace.bridge_request_id, outcome.trace.bridge_request_id);
                Some(trace.attempt)
            }
            _ => None,
        })
        .collect();
    assert!(outcome.trace.attempt > 1);
    assert_eq!(attempts, (1..=outcome.trace.attempt).collect::<Vec<_>>());
    assert!(text.contains(r#""class":"transient""#), "{text}");
    assert!(text.contains("ray_772"), "{text}");
    assert!(text.contains("req_772"), "{text}");
    for forbidden in [secret, bearer.as_str(), base_url.as_str(), "Authorization"] {
        assert!(!text.contains(forbidden), "leaked {forbidden:?}: {text}");
    }
}

use diagnostics::{Event, Outcome, Reason};

fn terminal_failures(text: &str) -> impl Iterator<Item = Outcome> + '_ {
    text.lines()
        .filter_map(|line| match serde_json::from_str::<Event>(line).unwrap() {
            Event::PipelineFailure { outcome } => Some(outcome),
            _ => None,
        })
}

#[test]
fn hardening_non_http_reasons() {
    use UpstreamError::{Credentials, Transport};
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let path = tmp.path().join("bridge.jsonl");
    let log = Arc::new(Mutex::new(BridgeLog::new(path.clone())));
    let cases = [
        (
            Credentials(CredentialFailure::RefreshRejected),
            Reason::RefreshRejected,
        ),
        (
            Credentials(CredentialFailure::RefreshTemporary),
            Reason::RefreshTemporary,
        ),
        (
            Credentials(CredentialFailure::RefreshMalformed),
            Reason::RefreshMalformed,
        ),
        (
            Credentials(CredentialFailure::CodexLoginExpired),
            Reason::Expired,
        ),
        (
            Credentials(CredentialFailure::Other("canary")),
            Reason::Unknown,
        ),
        (
            Transport(crate::codex_upstream::TransportFailure::ConnectionFailed),
            Reason::Connect,
        ),
        (
            Transport(crate::codex_upstream::TransportFailure::ReadFailed),
            Reason::Read,
        ),
        (
            Transport(crate::codex_upstream::TransportFailure::ReadTimedOut),
            Reason::ReadTimeout,
        ),
        (
            Transport(crate::codex_upstream::TransportFailure::StreamEndedBeforeTerminal),
            Reason::PrematureEof,
        ),
        (
            Transport(crate::codex_upstream::TransportFailure::ClientWentAway),
            Reason::Unknown,
        ),
    ];
    for (error, _) in &cases {
        log_pipeline_error(
            &PipelineError::Upstream(error.clone()),
            &RequestTrace::new(Some(&log), Operation::MessagesComplete),
            false,
        );
    }
    with_log(&log, BridgeLog::flush);
    let text = std::fs::read_to_string(path).unwrap();
    assert!(!text.contains("canary"));
    assert_eq!(text.lines().count(), cases.len());
    for (event, (_, reason)) in terminal_failures(&text).zip(cases) {
        assert_eq!(event.reason, Some(reason));
        assert!(event.upstream_status.is_none());
    }
}

#[test]
fn hardening_stream_outcomes() {
    for (code, kind, early_status) in [
        ("usage_limit_reached", ProviderKind::BillingError, 429),
        ("rate_limit_exceeded", ProviderKind::RateLimitError, 429),
        ("invalid_token", ProviderKind::AuthenticationError, 502),
        ("model_not_found", ProviderKind::InvalidRequestError, 400),
        ("cyber_policy", ProviderKind::InvalidRequestError, 400),
        (
            "context_length_exceeded",
            ProviderKind::InvalidRequestError,
            400,
        ),
        ("unknown", ProviderKind::Generic, 502),
    ] {
        for visible in [false, true] {
            let prefix = if visible {
                "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"hello\"}\n\n"
            } else {
                ""
            };
            let envelope = if code == "unknown" {
                "other"
            } else {
                "invalid_request_error"
            };
            let failure = serde_json::json!({"type":"response.failed","response":{"error":{"code":code,"type":envelope,"message":"canary"}}});
            let failed = response_with_events(&format!("event: response.created\ndata: {{\"type\":\"response.created\"}}\n\n{prefix}event: response.failed\ndata: {failure}\n\n"));
            let upstream = FakeResponses::start_with_responses(vec![
                Some(failed),
                Some(recovery_success_response()),
            ]);
            let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
            let path = tmp.path().join("bridge.jsonl");
            let mut bridge =
                BridgeHandle::start(bridged_config(&upstream).with_log_path(path.clone())).unwrap();
            let send = || {
                request(
                    bridge.socket_addr(),
                    &authorized(
                        "POST",
                        "/v1/messages",
                        bridge.bearer_token(),
                        PROBE_STREAM_BODY,
                    ),
                )
            };
            let response = send();
            let expected = if visible { 200 } else { early_status };
            assert_eq!(status(&response), expected, "{code}: {response}");
            // A provider login failure is not a failed client bearer check.
            let wire_kind = if !visible && kind == ProviderKind::AuthenticationError {
                ProviderKind::Generic
            } else {
                kind
            };
            assert!(
                response.contains(&wire_kind.to_string()) && !response.contains("canary"),
                "{response}"
            );
            if code == "model_not_found" {
                assert!(response.contains("selected Codex model"));
            }
            assert_eq!(upstream.requests().len(), 1);
            let follow_up = send();
            if kind == ProviderKind::BillingError {
                // #3589: an exhausted account arms the local cooldown fuse so
                // an immediate retry short-circuits with 429 instead of hitting
                // upstream again.
                assert_eq!(status(&follow_up), 429, "{code}: {follow_up}");
                assert_eq!(upstream.requests().len(), 1);
            } else {
                assert_eq!(status(&follow_up), 200, "{code}: {follow_up}");
            }
            bridge.shutdown().unwrap();
            let text = std::fs::read_to_string(path).unwrap();
            assert!(!text.contains("canary"));
            let events: Vec<_> = terminal_failures(&text).collect();
            if kind == ProviderKind::BillingError {
                assert_eq!(events.len(), 2, "{text}");
                assert_eq!(events[1].trace.attempt, 0);
                assert_eq!(events[1].downstream_status, 429);
                assert_eq!(events[1].upstream_status, None);
                assert_eq!(
                    events[1].reason,
                    Some(diagnostics::Reason::ExhaustedCooldown)
                );
            } else {
                assert_eq!(events.len(), 1, "{text}");
            }
            let event = &events[0];
            assert_eq!(event.upstream_status, Some(200));
            assert_eq!(event.downstream_status, expected);
            assert_eq!(event.committed, visible);
            assert_eq!(event.provider_kind, Some(kind));
        }
    }
}

#[test]
fn hardening_upstream_404_only_signals_a_missing_model_for_a_structured_code() {
    let missing = |body| Some(raw_response(404, "Not Found", body));
    let upstream = FakeResponses::start_with_responses(vec![
        missing(r#"{"detail":"Not Found"}"#),
        missing(r#"{"error":{"message":"model_not_found canary"}}"#),
        missing(r#"{"error":{"code":"model_not_found"}}"#),
        Some(recovery_success_response()),
    ]);
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(path.clone())).unwrap();
    let send = |body: &str| {
        request(
            bridge.socket_addr(),
            &authorized("POST", "/v1/messages", bridge.bearer_token(), body),
        )
    };
    let body = PROBE_STREAM_BODY.replace("claude-x", "clud-claude-codex-astra");
    for attempt in 1..=2 {
        let response = send(&body);
        assert_eq!(status(&response), 502, "{response}");
        assert!(response.contains("upstream") && response.contains("404"));
        assert!(response.contains("retry the turn"));
        assert!(response.contains("x-should-retry: false"));
        assert!(response.contains("api_error"));
        assert!(!response.contains("model_not_found") && !response.contains("canary"));
        assert_eq!(upstream.requests().len(), attempt);
    }
    let model_error = send(&body);
    assert_eq!(status(&model_error), 404);
    assert!(model_error.contains("rejected the selected Codex model"));
    let recovered = send(&body);
    assert_eq!(status(&recovered), 200);
    assert!(decode_chunked_body(&recovered).contains("recovered"));
    bridge.shutdown().unwrap();
    let requests = upstream.requests();
    assert_eq!(requests.len(), 4);
    assert!(requests.iter().all(|r| r.contains("gpt-6.3-astra")));
    let log = std::fs::read_to_string(path).unwrap();
    let mut ids = std::collections::HashSet::new();
    let events: Vec<_> = terminal_failures(&log).collect();
    assert_eq!(events.len(), 3);
    for (event, status) in events.into_iter().zip([502, 502, 404]) {
        assert_eq!(event.upstream_status, Some(404));
        assert_eq!(event.downstream_status, status);
        assert_eq!(event.trace.bridge_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(event.trace.operation, Operation::MessagesStream);
        assert_eq!(event.trace.attempt, 1);
        assert_eq!(event.model_not_found, Some(status == 404));
        assert!(ids.insert(event.trace.bridge_request_id));
    }
    assert!(log.contains("upstream_not_found"));
    assert!(!log.contains("canary"));
}

/// A turn on the model the session was launched with has nothing to
/// record. (A turn on a *substituted* model does -- #1007 -- which is why
/// this uses the discovery id the harness really sends rather than
/// `PROBE_BODY`'s `claude-x` placeholder.)
#[test]
fn successful_turn_creates_no_forensic_log() {
    let upstream = FakeResponses::start();
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();
    let body = PROBE_BODY.replace("claude-x", "clud-claude-codex-terra");
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), &body),
    );
    assert_eq!(status(&response), 200);
    bridge.shutdown().unwrap();
    assert!(!log_path.exists());
}

#[test]
fn bearer_rejection_log_never_contains_the_bearer() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(BridgeConfig::default().with_log_path(log_path.clone())).unwrap();
    let bearer = bridge.bearer_token().to_string();
    let response = request(
        bridge.socket_addr(),
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
    );
    assert_eq!(status(&response), 401);
    bridge.shutdown().unwrap();
    let text = std::fs::read_to_string(log_path).unwrap();
    assert!(text.contains(r#""reason":"bearer_mismatch""#));
    assert!(!text.contains(&bearer));
}

#[test]
fn bridge_log_cap_is_visible_through_the_real_bridge() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_log_path(log_path.clone())
            .with_log_max_bytes(150),
    )
    .unwrap();
    for _ in 0..10 {
        let _ = request(
            bridge.socket_addr(),
            "POST /nope HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
        );
    }
    bridge.shutdown().unwrap();
    let text = std::fs::read_to_string(log_path).unwrap();
    assert!(text.contains(r#""event":"truncated""#), "{text}");
    for line in text.lines() {
        serde_json::from_str::<serde_json::Value>(line).unwrap();
    }
}

#[test]
fn binds_ephemeral_loopback_ports_without_collision() {
    let first = BridgeHandle::start(BridgeConfig::default()).unwrap();
    let second = BridgeHandle::start(BridgeConfig::default()).unwrap();
    assert!(first.socket_addr().ip().is_loopback());
    assert!(second.socket_addr().ip().is_loopback());
    assert_ne!(first.socket_addr().port(), 0);
    assert_ne!(first.socket_addr(), second.socket_addr());
}

#[test]
fn bearer_and_route_method_matrix_is_exact() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();

    let missing = request(
        addr,
        "HEAD /v1/messages HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status(&missing), 401);
    let wrong = request(addr, &authorized("HEAD", "/v1/messages", "wrong", ""));
    assert_eq!(status(&wrong), 401);

    let head = request(addr, &authorized("HEAD", "/v1/messages", &token, ""));
    assert_eq!(status(&head), 200);
    assert!(head.ends_with("\r\n\r\n"), "HEAD must not return a body");

    let non_stream = request(
        addr,
        &authorized("POST", "/v1/messages", &token, PROBE_BODY),
    );
    assert_eq!(status(&non_stream), 200);
    assert!(non_stream.contains("application/json"));
    assert!(non_stream.contains("\"type\":\"message\""));
    assert!(non_stream.contains("\"text\":\"bridged reply\""));

    let stream = request(
        addr,
        &authorized("POST", "/v1/messages", &token, PROBE_STREAM_BODY),
    );
    assert_eq!(status(&stream), 200);
    assert!(stream.contains("text/event-stream"));
    assert!(stream.contains("event: message_start\ndata:"));
    assert!(stream.contains("event: message_stop"));
    assert!(!stream.contains(r#"message_start\ndata:"#));

    let count = request(
        addr,
        &authorized("POST", "/v1/messages/count_tokens", &token, "{}"),
    );
    assert_eq!(status(&count), 404);
    assert!(count.contains("not supported"));
    for (method, path) in [
        ("GET", "/v1/messages"),
        ("POST", "/unknown"),
        ("HEAD", "/unknown"),
    ] {
        let response = request(addr, &authorized(method, path, &token, ""));
        assert_eq!(status(&response), 404, "{method} {path}");
    }
}

/// Issue #955: a future Codex row must become both discoverable and
/// routable without adding another bridge-specific model list.
#[test]
fn direct_codex_catalog_advertises_and_routes_every_registered_row() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let token = bridge.bearer_token().to_owned();
    let catalog_response = request(
        bridge.socket_addr(),
        &authorized("GET", "/v1/models?limit=1000", &token, ""),
    );
    assert_eq!(status(&catalog_response), 200, "{catalog_response}");
    let catalog: serde_json::Value = serde_json::from_str(
        catalog_response
            .split("\r\n\r\n")
            .nth(1)
            .expect("catalog response body"),
    )
    .unwrap();
    let ids = catalog["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    let registered = provider_catalog::models_for_provider(ModelProvider::Codex)
        .map(|entry| {
            (
                entry.discovery_id.expect("Codex discovery id"),
                entry.wire_id,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        registered
            .iter()
            .map(|(discovery_id, _)| *discovery_id)
            .collect::<Vec<_>>()
    );

    for (discovery_id, wire_id) in &registered {
        let body = PROBE_BODY.replace("claude-x", &format!("{discovery_id}@high"));
        let response = request(
            bridge.socket_addr(),
            &authorized("POST", "/v1/messages", &token, &body),
        );
        assert_eq!(status(&response), 200, "{discovery_id}: {response}");
        let requests = upstream.requests();
        let sent: serde_json::Value =
            serde_json::from_str(captured_body(requests.last().unwrap())).unwrap();
        assert_eq!(sent["model"], *wire_id);
        assert_eq!(sent["reasoning"]["effort"], "high");
    }

    let unknown = PROBE_BODY.replace("claude-x", "clud-claude-codex-nova");
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", &token, &unknown),
    );
    assert_eq!(status(&response), 400, "{response}");
    assert_eq!(upstream.requests().len(), registered.len());
}

/// Issue #997: only a `claude*` ID is caller-owned on this route. Any
/// other ID the bridge cannot resolve must be refused here rather than
/// translated to the Codex upstream, which would answer with an error
/// about a model the user never knowingly sent there.
///
/// Issue #1000: the two refusals must not read alike. A model clud has
/// never heard of is the caller's to fix; a model clud does know but this
/// gateway does not serve is a clud-side limit and must say so.
#[test]
fn an_unresolvable_non_claude_model_is_refused_before_the_translator() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let body = PROBE_BODY.replace("claude-x", "gpt-6-nonexistent");
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), &body),
    );
    assert_eq!(status(&response), 400, "{response}");
    assert!(response.contains("invalid_request_error"), "{response}");
    assert!(
        response.contains("unknown clud Codex model 'gpt-6-nonexistent'"),
        "{response}"
    );
    assert!(!response.contains("clud knows the model"), "{response}");

    // Case 2: a real catalog row, served by another provider's route.
    let known = PROBE_BODY.replace("claude-x", "clud-claude-kimi-k3");
    let refused = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), &known),
    );
    assert_eq!(status(&refused), 400, "{refused}");
    assert!(
        refused.contains("clud knows the model 'clud-claude-kimi-k3'"),
        "{refused}"
    );
    assert!(!refused.contains("unknown clud Codex model"), "{refused}");
    // Both refusals still say what this gateway can serve.
    for body in [&response, &refused] {
        assert!(body.contains("clud-claude-codex-terra"), "{body}");
    }
    assert!(
        upstream.requests().is_empty(),
        "a refused model must not reach the Codex upstream"
    );
}

#[test]
fn sol_6_1_picker_and_wire_ids_reach_codex_without_a_launch_pin() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let catalog = request(
        bridge.socket_addr(),
        &authorized("GET", "/v1/models", bridge.bearer_token(), ""),
    );
    assert!(catalog.contains("clud-claude-codex-sol-6-1"), "{catalog}");
    for selector in ["gpt-6.1-sol", "codex-sol-6.1", "clud-claude-codex-sol-6-1"] {
        let body = PROBE_BODY.replace("claude-x", &format!("{selector}@high"));
        let response = request(
            bridge.socket_addr(),
            &authorized("POST", "/v1/messages", bridge.bearer_token(), &body),
        );
        assert_eq!(status(&response), 200, "{selector}: {response}");
        let captured = upstream.requests().pop().unwrap();
        let sent: serde_json::Value = serde_json::from_str(captured_body(&captured)).unwrap();
        assert_eq!(sent["model"], "gpt-6.1-sol");
        assert_eq!(sent["reasoning"]["effort"], "high");
    }
    assert_eq!(upstream.requests().len(), 3);
}

/// Issue #1022: an uncataloged full ID the user pinned at launch reaches
/// upstream verbatim.
///
/// `--model gpt-5.7-nova` launched fine and then 400d on every turn after
/// #1005 made the catalog a gate on the request path. `ModelSpec::parse`
/// forwards unknown *full* ids on purpose -- that is how a user reaches a
/// model released after clud's table was written -- and this is the other
/// half of that contract.
#[test]
fn a_launch_pinned_uncataloged_model_reaches_upstream_unchanged() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(
        bridged_config(&upstream)
            .with_default_model(Some(ModelSpec::parse("gpt-5.7-nova@medium").unwrap())),
    )
    .unwrap();
    let body = PROBE_BODY.replace("claude-x", "gpt-5.7-nova");
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), &body),
    );
    assert_eq!(status(&response), 200, "{response}");

    // Verbatim: the point of the escape hatch is that clud does not need a
    // row for the model to get out of the way.
    let sent = upstream.requests().remove(0);
    let sent_body = sent.split("\r\n\r\n").nth(1).expect("upstream body");
    let json: serde_json::Value = serde_json::from_str(sent_body).expect("JSON body");
    assert_eq!(json["model"], "gpt-5.7-nova", "{sent_body}");
}

/// #1007: a built-in Anthropic row picked from `/model` still runs on the
/// launch selection (the picker cannot be constrained, DD-054), but the
/// substitution is now recorded instead of silent.
#[test]
fn an_anthropic_pick_on_the_codex_route_is_served_by_the_default_and_recorded() {
    let upstream = FakeResponses::start();
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge = BridgeHandle::start(
        bridged_config(&upstream)
            .with_default_model(Some(ModelSpec::parse("sol@xhigh").unwrap()))
            .with_log_path(log_path.clone()),
    )
    .unwrap();
    let body = PROBE_BODY.replace("claude-x", "claude-opus-5");
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), &body),
    );
    assert_eq!(status(&response), 200, "{response}");
    let sent = upstream.requests().remove(0);
    let sent_body = sent.split("\r\n\r\n").nth(1).expect("upstream body");
    let json: serde_json::Value = serde_json::from_str(sent_body).expect("JSON body");
    assert_eq!(json["model"], "gpt-6-sol", "{sent_body}");
    bridge.shutdown().unwrap();

    let text = std::fs::read_to_string(&log_path).unwrap();
    assert!(text.contains(r#""event":"model_substituted""#), "{text}");
    assert!(text.contains(r#""requested":"claude-opus-5""#), "{text}");
    assert!(text.contains(r#""served":"gpt-6-sol@xhigh""#), "{text}");
    // Ambient: the session kept working, so it must not end on a
    // "problems were recorded" hint the terminal line already covered.
    let log = bridge.log.as_ref().expect("configured log");
    assert!(!lock_log(log).unwrap().has_notable_records(), "{text}");
}

/// The harness's own side-model calls share the `claude` prefix and must
/// not be reported as a pick, or every session would warn on its first
/// title generation.
#[test]
fn a_haiku_side_call_is_not_reported_as_an_anthropic_pick() {
    let upstream = FakeResponses::start();
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();
    let body = PROBE_BODY.replace("claude-x", "claude-haiku-4-5-20251001");
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), &body),
    );
    assert_eq!(status(&response), 200, "{response}");
    bridge.shutdown().unwrap();

    // A log with nothing to say is never created, which is the point.
    let text = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert!(!text.contains("model_substituted"), "{text}");
}

#[test]
fn anthropic_pick_predicate_keys_on_prefix_and_excludes_haiku() {
    assert!(is_anthropic_main_model_pick("claude-opus-5"));
    assert!(is_anthropic_main_model_pick("Claude-Sonnet-4-5[1m]"));
    assert!(!is_anthropic_main_model_pick("claude-haiku-4-5"));
    assert!(!is_anthropic_main_model_pick("claude-3-5-haiku-latest"));
    assert!(!is_anthropic_main_model_pick("clud-claude-codex-sol"));
    assert!(!is_anthropic_main_model_pick("gpt-5.6-sol"));
}

/// The narrowness is the whole design, so it gets its own test.
///
/// #1005 exists because Claude Code merges this gateway's rows with its
/// own built-in catalog, so IDs the *harness* invented arrive here looking
/// exactly like IDs the *user* typed. Provenance is the only thing that
/// separates them. If the check degraded into "any default is set", an
/// invented ID would sail through on a session that merely happened to
/// pin something -- which is #997 all over again.
#[test]
fn an_uncataloged_model_is_still_refused_when_it_is_not_the_pinned_one() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(
        bridged_config(&upstream)
            .with_default_model(Some(ModelSpec::parse("gpt-5.7-nova@medium").unwrap())),
    )
    .unwrap();
    // A pin *is* in effect -- just not for this ID.
    let body = PROBE_BODY.replace("claude-x", "gpt-9-invented-by-the-harness");
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), &body),
    );
    assert_eq!(status(&response), 400, "{response}");
    assert!(
        response.contains("unknown clud Codex model 'gpt-9-invented-by-the-harness'"),
        "{response}"
    );
    assert!(
        upstream.requests().is_empty(),
        "a refused model must not reach the Codex upstream"
    );
}

/// The caveat #1022 names, pinned so it is a known limit rather than a
/// surprise: the escape hatch is scoped to the launch selection, so
/// `/model <newer-id>` mid-session still refuses. Widening it to any
/// id-shaped string is remedy (a), which reopens what #1005 closed.
#[test]
fn switching_to_a_different_uncataloged_model_mid_session_still_refuses() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    // No launch pin at all: nothing is the user's own selection here.
    let body = PROBE_BODY.replace("claude-x", "gpt-5.7-nova");
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), &body),
    );
    assert_eq!(status(&response), 400, "{response}");
    assert!(
        upstream.requests().is_empty(),
        "a refused model must not reach the Codex upstream"
    );
}

/// Issue #999: a session wedged by a model selection left nothing in the
/// bridge log. The advertised set is the evidence that survives when
/// nothing else does.
#[test]
fn a_catalog_fetch_records_the_advertised_model_ids() {
    let upstream = FakeResponses::start();
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();
    let bearer = bridge.bearer_token().to_string();
    let response = request(
        bridge.socket_addr(),
        &authorized("GET", "/v1/models?limit=1000", &bearer, ""),
    );
    assert_eq!(status(&response), 200, "{response}");
    bridge.shutdown().unwrap();

    let text = std::fs::read_to_string(log_path).unwrap();
    assert!(text.contains(r#""event":"catalog_advertised""#), "{text}");
    assert!(text.contains("clud-claude-codex-terra"), "{text}");
    assert!(!text.contains(&bearer), "{text}");
    // Ambient context only: the shutdown hint stays a signal that this
    // launch left something worth reading, not a footer on every session.
    let log = bridge.log.as_ref().expect("configured log");
    assert!(!lock_log(log).unwrap().has_notable_records());
}

/// Issue #1010 item 2: the unified route kept #1000's message after #1009
/// gave the direct route a quoted ID, so a `--unified` user could not see
/// what the gateway actually received.
///
/// Only the quoting carries over. #1009's *second* case is unreachable
/// here — see the comment at the refusal and
/// `a_clud_claude_alias_would_need_the_unified_second_case`.
#[test]
fn the_unified_refusal_quotes_the_offending_id() {
    let fake = FakeResponses::start();
    let config = BridgeConfig::default().with_unified_gateway(
        UnifiedGatewayConfig::new(Some("deepseek-test-secret".to_string()), true)
            .with_upstreams(fake.base_url.clone(), fake.base_url.clone()),
    );
    let mut bridge = BridgeHandle::start(config).unwrap();
    let token = bridge.bearer_token().to_string();
    let body = PROBE_BODY.replace("claude-x", "clud-claude-nonexistent");
    let refused = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            "native-claude-credential",
            &body,
            &[(UNIFIED_GATEWAY_TOKEN_HEADER, &token)],
        ),
    );
    assert_eq!(status(&refused), 400, "{refused}");
    assert!(
        refused.contains("unknown clud gateway model 'clud-claude-nonexistent'"),
        "{refused}"
    );
    // Still says what this gateway can serve.
    assert!(refused.contains("clud-claude-codex-terra"), "{refused}");
    bridge.shutdown().unwrap();
}

/// Issue #1010 item 1: a model clud *does* know was reported as unknown.
///
/// The case discriminator was the Codex-route resolution chain, and
/// `non_claude_model_by_any_id` excludes Claude **and** OpenRouter rows.
/// So the tier aliases (`opus`/`sonnet`/`haiku`, whose wire ids carry no
/// `claude` prefix and therefore reach this path) and
/// `openrouter-claude-sonnet` were told they do not exist — the worst
/// possible answer for a user in a Codex session trying to get back to
/// Claude.
#[test]
fn a_model_clud_knows_is_never_reported_as_unknown() {
    let upstream = FakeResponses::start();
    let mut bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let bearer = bridge.bearer_token().to_string();
    for model in ["opus", "sonnet", "haiku", "openrouter-claude-sonnet"] {
        let body = PROBE_BODY.replace("claude-x", model);
        let refused = request(
            bridge.socket_addr(),
            &authorized("POST", "/v1/messages", &bearer, &body),
        );
        assert_eq!(status(&refused), 400, "{model}: {refused}");
        assert!(
            refused.contains("clud knows the model"),
            "{model} is in clud's catalog and must not be called unknown: {refused}"
        );
        assert!(
            !refused.contains("unknown clud Codex model"),
            "{model}: {refused}"
        );
    }
    // A genuinely unknown id still gets the case-1 answer, so the split
    // has not simply collapsed the other way.
    let body = PROBE_BODY.replace("claude-x", "gpt-6-nonexistent");
    let refused = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", &bearer, &body),
    );
    assert!(refused.contains("unknown clud Codex model"), "{refused}");
    bridge.shutdown().unwrap();
}

/// Issue #1010 item 3: the guard tested the raw `model`, while
/// `resolve_selection` trims and treats empty as "serve the default".
///
/// So `{"model":""}` was refused as `unknown clud Codex model ''` — a
/// confusing thing to show anyone — and a leading space on an otherwise
/// ordinary Claude id took the refusal too.
#[test]
fn an_empty_or_padded_model_serves_the_default_rather_than_refusing() {
    let upstream = FakeResponses::start();
    let mut bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let bearer = bridge.bearer_token().to_string();
    for model in ["", " claude-opus-5", "claude-opus-5 "] {
        let body = PROBE_BODY.replace("claude-x", model);
        let response = request(
            bridge.socket_addr(),
            &authorized("POST", "/v1/messages", &bearer, &body),
        );
        assert_ne!(
            status(&response),
            400,
            "{model:?} must serve the default, not refuse: {response}"
        );
        assert!(!response.contains("unknown clud Codex model"), "{response}");
    }
    bridge.shutdown().unwrap();
}

/// Issue #1021: #999's catalog record landed on the direct Codex route
/// only, so a `--unified` launch wrote no `catalog_advertised` at all.
///
/// It matters more here than there. The direct route advertises a fixed
/// three rows, so the log adds little; the unified set varies with which
/// provider credentials happen to be stored, and "what did the gateway
/// actually offer this session?" is otherwise unanswerable afterwards.
#[test]
fn a_unified_catalog_fetch_records_the_advertised_model_ids() {
    let fake = FakeResponses::start();
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let config = BridgeConfig::default()
        .with_unified_gateway(
            UnifiedGatewayConfig::new(Some("deepseek-test-secret".to_string()), true)
                .with_upstreams(fake.base_url.clone(), fake.base_url.clone()),
        )
        .with_log_path(log_path.clone());
    let mut bridge = BridgeHandle::start(config).unwrap();
    let token = bridge.bearer_token().to_string();
    let response = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "GET",
            "/v1/models?limit=1000",
            "native-claude-credential",
            "",
            &[(UNIFIED_GATEWAY_TOKEN_HEADER, &token)],
        ),
    );
    assert_eq!(status(&response), 200, "{response}");
    bridge.shutdown().unwrap();

    let text = std::fs::read_to_string(&log_path).unwrap();
    assert!(text.contains(r#""event":"catalog_advertised""#), "{text}");
    // The recorded set must be the one actually served, not the whole
    // catalog: DeepSeek and Codex are credentialed here, Claude never is.
    assert!(text.contains("clud-claude-codex-terra"), "{text}");
    assert!(text.contains("clud-claude-deepseek-flash"), "{text}");
    // Claude rows are never advertised through the unified catalog, so
    // their absence is part of the contract this record captures.
    assert!(!text.contains("clud-claude-openrouter"), "{text}");
    assert!(
        !text.contains(&token),
        "the gateway token must never be logged"
    );
    // Ambient, exactly as on the direct route: this is context to read a
    // failure against, not a reason to look on its own.
    let log = bridge.log.as_ref().expect("configured log");
    assert!(!lock_log(log).unwrap().has_notable_records());
}

/// Issue #1021: the direct route has recorded its refusals since #1000;
/// the unified route's own `unknown clud gateway model` refusal recorded
/// nothing, so a unified session wedged on a picker row left no evidence.
#[test]
fn a_unified_refused_model_is_recorded_with_its_id() {
    let fake = FakeResponses::start();
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let config = BridgeConfig::default()
        .with_unified_gateway(
            UnifiedGatewayConfig::new(Some("deepseek-test-secret".to_string()), true)
                .with_upstreams(fake.base_url.clone(), fake.base_url.clone()),
        )
        .with_log_path(log_path.clone());
    let mut bridge = BridgeHandle::start(config).unwrap();
    let token = bridge.bearer_token().to_string();
    let body = PROBE_BODY.replace("claude-x", "clud-claude-nonexistent");
    let refused = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            "native-claude-credential",
            &body,
            &[(UNIFIED_GATEWAY_TOKEN_HEADER, &token)],
        ),
    );
    assert_eq!(status(&refused), 400, "{refused}");
    bridge.shutdown().unwrap();

    let text = std::fs::read_to_string(&log_path).unwrap();
    assert!(text.contains(r#""event":"request_rejected""#), "{text}");
    assert!(text.contains(r#""reason":"unknown_model""#), "{text}");
    assert!(text.contains("clud-claude-nonexistent"), "{text}");
    assert!(
        !text.contains(&token),
        "the gateway token must never be logged"
    );
    // A refusal *is* worth an operator's attention, unlike the catalog.
    let log = bridge.log.as_ref().expect("configured log");
    assert!(lock_log(log).unwrap().has_notable_records());
}

/// Issue #999: the refusal added by #1005 named the model to the user but
/// not to the log, and #1009's two cases must stay distinguishable there.
#[test]
fn a_refused_model_is_recorded_with_its_id_and_case() {
    let upstream = FakeResponses::start();
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();
    let bearer = bridge.bearer_token().to_string();
    let oversized = "x".repeat(5000);
    for model in ["gpt-6-nonexistent", "clud-claude-kimi-k3", &oversized] {
        let body = PROBE_BODY.replace("claude-x", model);
        let refused = request(
            bridge.socket_addr(),
            &authorized("POST", "/v1/messages", &bearer, &body),
        );
        assert_eq!(status(&refused), 400, "{refused}");
    }
    bridge.shutdown().unwrap();

    let text = std::fs::read_to_string(log_path).unwrap();
    // Serialized field order is insertion order (preserve_order): reason, then model.
    assert!(
        text.contains(r#""reason":"unknown_model","model":"gpt-6-nonexistent""#),
        "{text}"
    );
    assert!(
        text.contains(r#""reason":"model_not_served_here","model":"clud-claude-kimi-k3""#),
        "{text}"
    );
    // The model field comes from a 32 MiB-capped body: one oversized value
    // would otherwise exhaust the 1 MiB budget and silence every later
    // failure, so it is truncated before it reaches the log.
    assert!(text.contains(&"x".repeat(MAX_LOGGED_MODEL_CHARS)), "{text}");
    assert!(
        !text.contains(&"x".repeat(MAX_LOGGED_MODEL_CHARS + 1)),
        "{text}"
    );
    assert!(!text.contains(&bearer), "{text}");
}

// -----------------------------------------------------------------
// #1257: the launch allowlist at the bridge.
// -----------------------------------------------------------------

#[test]
fn a_model_outside_the_launch_allowlist_is_refused_with_the_boundary_named() {
    let upstream = FakeResponses::start();
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let config = bridged_config(&upstream)
        .with_allowed_models(vec!["codex-terra".to_string()])
        .with_log_path(log_path.clone());
    let mut bridge = BridgeHandle::start(config).unwrap();
    let bearer = bridge.bearer_token().to_string();
    let body = PROBE_BODY.replace("claude-x", "gpt-6-sol");
    let refused = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", &bearer, &body),
    );
    assert_eq!(status(&refused), 400, "{refused}");
    let payload = captured_body(&refused);
    assert!(payload.contains("gpt-6-sol"), "{payload}");
    assert!(payload.contains("codex-terra"), "{payload}");
    assert!(payload.contains("not allowed for this launch"), "{payload}");
    assert!(
        upstream.requests().is_empty(),
        "a refused model must not reach the upstream"
    );
    bridge.shutdown().unwrap();

    let text = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        text.contains(r#""reason":"model_not_allowed","model":"gpt-6-sol""#),
        "{text}"
    );
    assert!(!text.contains(&bearer), "{text}");
}

#[test]
fn an_in_allowlist_model_and_the_harness_side_models_flow_normally() {
    let upstream = FakeResponses::start();
    let config = bridged_config(&upstream).with_allowed_models(vec!["codex-terra".to_string()]);
    let mut bridge = BridgeHandle::start(config).unwrap();
    let bearer = bridge.bearer_token().to_string();
    // The pinned row itself, addressed by wire id: forwarded, 200.
    let pinned = PROBE_BODY.replace("claude-x", "gpt-5.6-terra");
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", &bearer, &pinned),
    );
    assert_eq!(status(&response), 200, "{response}");
    assert_eq!(
        upstream.requests().len(),
        1,
        "the in-allowlist model is forwarded"
    );
    // Exemption 1: the harness's side-model machinery shares the haiku
    // substring and is served regardless of the boundary.
    let haiku = PROBE_BODY.replace("claude-x", "claude-haiku-4-5-20251001");
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", &bearer, &haiku),
    );
    assert_eq!(status(&response), 200, "{response}");
    // Exemption 2: a claude* id is the DD-038 / #1007 substitution this
    // route performs with the caller's own Claude credential -- refusing
    // it would refuse clud's own translation.
    let anthropic_pick = PROBE_BODY.replace("claude-x", "claude-opus-5");
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", &bearer, &anthropic_pick),
    );
    assert_eq!(status(&response), 200, "{response}");
    bridge.shutdown().unwrap();
}

#[test]
fn a_pinned_codex_catalog_only_advertises_rows_the_launch_would_serve() {
    let upstream = FakeResponses::start();
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let config = bridged_config(&upstream)
        .with_allowed_models(vec!["codex-terra".to_string()])
        .with_log_path(log_path.clone());
    let mut bridge = BridgeHandle::start(config).unwrap();
    let bearer = bridge.bearer_token().to_string();
    let response = request(
        bridge.socket_addr(),
        &authorized("GET", "/v1/models?limit=1000", &bearer, ""),
    );
    assert_eq!(status(&response), 200, "{response}");
    let payload: serde_json::Value = serde_json::from_str(captured_body(&response)).unwrap();
    let ids = payload["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect::<Vec<_>>();
    assert!(ids.contains(&"clud-claude-codex-terra"), "{ids:?}");
    assert!(!ids.contains(&"clud-claude-codex-sol"), "{ids:?}");
    assert!(!ids.contains(&"clud-claude-codex-luna"), "{ids:?}");
    for id in &ids {
        assert!(
            provider_catalog::model_allowlist_allows(&["codex-terra".to_string()], id),
            "advertised {id} is outside the launch allowlist"
        );
    }
    bridge.shutdown().unwrap();
}

#[test]
fn a_unified_launch_refuses_and_logs_a_model_outside_its_allowlist() {
    let fake = FakeResponses::start();
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let config = BridgeConfig::default()
        .with_unified_gateway(
            UnifiedGatewayConfig::new(Some("deepseek-test-secret".to_string()), true)
                .with_upstreams(fake.base_url.clone(), fake.base_url.clone()),
        )
        .with_allowed_models(vec!["deepseek-v4-pro".to_string()])
        .with_log_path(log_path.clone());
    let mut bridge = BridgeHandle::start(config).unwrap();
    // Outside the boundary: refused before any upstream is touched.
    let outside = PROBE_BODY.replace("claude-x", "deepseek-flash");
    let refused = unified_request(&bridge, &outside, "pin-refused", None);
    assert_eq!(status(&refused), 400, "{refused}");
    let payload = captured_body(&refused);
    assert!(payload.contains("deepseek-flash"), "{payload}");
    assert!(payload.contains("deepseek-v4-pro"), "{payload}");
    assert!(payload.contains("not allowed for this launch"), "{payload}");
    assert!(
        fake.requests().is_empty(),
        "a refused model must not reach any upstream"
    );
    // Inside the boundary: served normally.
    let inside = PROBE_BODY.replace("claude-x", "deepseek-v4-pro");
    let served = unified_request(&bridge, &inside, "pin-served", None);
    assert_eq!(status(&served), 200, "{served}");
    bridge.shutdown().unwrap();

    let text = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        text.contains(r#""reason":"model_not_allowed","model":"deepseek-flash""#),
        "{text}"
    );
}

#[test]
fn a_pinned_unified_catalog_only_advertises_rows_the_launch_would_serve() {
    let fake = FakeResponses::start();
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let config = BridgeConfig::default()
        .with_unified_gateway(
            UnifiedGatewayConfig::new(Some("deepseek-test-secret".to_string()), true)
                .with_upstreams(fake.base_url.clone(), fake.base_url.clone()),
        )
        .with_allowed_models(vec!["deepseek-flash".to_string()])
        .with_log_path(log_path.clone());
    let mut bridge = BridgeHandle::start(config).unwrap();
    let token = bridge.bearer_token().to_string();
    let response = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "GET",
            "/v1/models?limit=1000",
            "native-claude-credential",
            "",
            &[(UNIFIED_GATEWAY_TOKEN_HEADER, token.as_str())],
        ),
    );
    assert_eq!(status(&response), 200, "{response}");
    let payload: serde_json::Value = serde_json::from_str(captured_body(&response)).unwrap();
    let ids = payload["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(ids, vec!["clud-claude-deepseek-flash"], "{ids:?}");
    bridge.shutdown().unwrap();

    let text = std::fs::read_to_string(&log_path).unwrap();
    assert!(text.contains(r#""event":"catalog_advertised""#), "{text}");
    assert!(text.contains("clud-claude-deepseek-flash"), "{text}");
    assert!(!text.contains("clud-claude-codex-terra"), "{text}");
}

#[test]
fn unified_catalog_requires_its_custom_token_and_omits_unavailable_routes() {
    let fake = FakeResponses::start();
    let config = BridgeConfig::default().with_unified_gateway(
        UnifiedGatewayConfig::new(Some("deepseek-test-secret".to_string()), true)
            .with_upstreams(fake.base_url.clone(), fake.base_url.clone()),
    );
    let bridge = BridgeHandle::start(config).unwrap();
    let addr = bridge.socket_addr();
    let missing = request(
        addr,
        &authorized("GET", "/v1/models?limit=1000", bridge.bearer_token(), ""),
    );
    assert_eq!(status(&missing), 401, "bearer auth is never unified auth");
    let response = request(
        addr,
        &authorized_with_headers(
            "GET",
            "/v1/models?limit=1000",
            "native-claude-credential",
            "",
            &[(UNIFIED_GATEWAY_TOKEN_HEADER, bridge.bearer_token())],
        ),
    );
    assert_eq!(status(&response), 200, "{response}");
    let catalog: serde_json::Value = serde_json::from_str(
        response
            .split("\r\n\r\n")
            .nth(1)
            .expect("catalog response body"),
    )
    .unwrap();
    let rows = catalog["data"].as_array().unwrap();
    let ids = rows
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        vec![
            "clud-claude-codex-astra",
            "clud-claude-codex-sol",
            "clud-claude-codex-terra",
            "clud-claude-codex-luna",
            "clud-claude-codex-sol-6-1",
            "clud-claude-codex-terra-6-1",
            "clud-claude-deepseek-v4-pro-0813",
            "clud-claude-deepseek-flash",
        ],
        "catalog ordering is part of the picker contract"
    );
    assert_eq!(
        rows.iter()
            .map(|row| row["display_name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec![
            "Codex · gpt-6.3-astra",
            "Codex · gpt-6-sol",
            "Codex · gpt-5.6-terra",
            "Codex · gpt-6-luna",
            "Codex · gpt-6.1-sol",
            "Codex · gpt-6.1-terra",
            "DeepSeek V4 Pro 0813",
            "DeepSeek V4.1 Flash",
        ]
    );
    for secret in [bridge.bearer_token(), "deepseek-test-secret"] {
        assert!(!format!("{bridge:?}").contains(secret));
        assert!(!response.contains(secret));
    }

    let unavailable = BridgeHandle::start(
        BridgeConfig::default().with_unified_gateway(UnifiedGatewayConfig::new(None, false)),
    )
    .unwrap();
    let response = request(
        unavailable.socket_addr(),
        &authorized_with_headers(
            "GET",
            "/v1/models?limit=1000",
            "native-claude-credential",
            "",
            &[(UNIFIED_GATEWAY_TOKEN_HEADER, unavailable.bearer_token())],
        ),
    );
    assert_eq!(status(&response), 200, "{response}");
    assert!(response.contains(r#""data":[]"#), "{response}");
}

fn unified_message_request(
    bridge: &BridgeHandle,
    model: &str,
    session_id: &str,
    caller_credential: &str,
) -> String {
    let body = serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": format!("route {model}")}],
        "stream": false,
    })
    .to_string();
    authorized_with_headers(
        "POST",
        "/v1/messages",
        caller_credential,
        &body,
        &[
            (UNIFIED_GATEWAY_TOKEN_HEADER, bridge.bearer_token()),
            ("X-Claude-Code-Session-Id", session_id),
            ("X-Api-Key", "native-claude-api-key"),
            ("Anthropic-Version", "2023-06-01"),
            ("Anthropic-Beta", "context-1m-2025-08-07"),
        ],
    )
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "complexity ratchet baseline (zackees/ci.yml#229); split this function"
)]
fn unified_routes_all_six_ids_with_provider_credential_isolation() {
    let codex = FakeResponses::start();
    let claude = FakeResponses::start();
    let deepseek = FakeResponses::start();
    let config = BridgeConfig::default()
        .with_test_upstream_url(Some(codex.base_url.clone()))
        .with_unified_gateway(
            UnifiedGatewayConfig::new(Some("deepseek-vault-canary".to_string()), true)
                .with_upstreams(claude.base_url.clone(), deepseek.base_url.clone()),
        );
    let bridge = BridgeHandle::start(config).unwrap();

    let native = request(
        bridge.socket_addr(),
        &unified_message_request(
            &bridge,
            "claude-opus-4-1",
            "unified-native",
            "native-claude-oauth-canary",
        ),
    );
    assert_eq!(status(&native), 200, "{native}");

    for model in [
        "clud-claude-codex-sol",
        "clud-claude-codex-terra",
        "clud-claude-codex-luna",
        "clud-claude-codex-sol-6-1",
        "clud-claude-deepseek-v4-pro-0813",
        "clud-claude-deepseek-flash",
    ] {
        let response = request(
            bridge.socket_addr(),
            &unified_message_request(
                &bridge,
                model,
                "unified-synthetic",
                "native-claude-oauth-canary",
            ),
        );
        assert_eq!(status(&response), 200, "{model}: {response}");
    }

    let claude_request = claude.requests().pop().unwrap();
    assert!(claude_request.starts_with("POST /v1/messages "));
    assert!(claude_request.contains("claude-opus-4-1"));
    assert!(claude_request.contains("Bearer native-claude-oauth-canary"));
    assert!(claude_request.contains("native-claude-api-key"));
    assert!(claude_request.contains("Anthropic-Beta: context-1m-2025-08-07"));
    assert!(!claude_request.contains(bridge.bearer_token()));
    assert!(!claude_request.contains("deepseek-vault-canary"));
    assert!(!claude_request.contains("clud-test-upstream-key"));

    let codex_requests = codex.requests();
    assert_eq!(codex_requests.len(), 4);
    for (raw, wire_id) in
        codex_requests
            .iter()
            .zip(["gpt-6-sol", "gpt-5.6-terra", "gpt-6-luna", "gpt-6.1-sol"])
    {
        assert!(raw.starts_with("POST /v1/responses "));
        assert!(raw.contains(wire_id), "{raw}");
        assert!(raw.contains("Bearer clud-test-upstream-key"));
        for forbidden in [
            bridge.bearer_token(),
            "native-claude-oauth-canary",
            "native-claude-api-key",
            "deepseek-vault-canary",
        ] {
            assert!(!raw.contains(forbidden), "Codex leaked {forbidden}: {raw}");
        }
    }

    let deepseek_requests = deepseek.requests();
    assert_eq!(deepseek_requests.len(), 2);
    for (raw, wire_id) in deepseek_requests
        .iter()
        .zip(["deepseek-v4-pro[1m]", "deepseek-flash[1m]"])
    {
        assert!(raw.starts_with("POST /v1/messages "));
        assert!(raw.contains(wire_id), "{raw}");
        assert!(raw.contains("Bearer deepseek-vault-canary"));
        assert!(raw.contains("Anthropic-Version: 2023-06-01"));
        assert!(raw.contains("Anthropic-Beta: context-1m-2025-08-07"));
        for forbidden in [
            bridge.bearer_token(),
            "native-claude-oauth-canary",
            "native-claude-api-key",
            "clud-test-upstream-key",
        ] {
            assert!(
                !raw.contains(forbidden),
                "DeepSeek leaked {forbidden}: {raw}"
            );
        }
    }

    let before = codex.requests().len() + claude.requests().len() + deepseek.requests().len();
    let unknown = request(
        bridge.socket_addr(),
        &unified_message_request(
            &bridge,
            "clud-claude-unknown",
            "unified-unknown",
            "native-claude-oauth-canary",
        ),
    );
    assert_eq!(status(&unknown), 400, "{unknown}");
    assert_eq!(
        codex.requests().len() + claude.requests().len() + deepseek.requests().len(),
        before,
        "reserved unknown IDs must fail before any upstream request"
    );
}

fn unified_catalog_ids_of(bridge: &BridgeHandle) -> Vec<String> {
    let response = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "GET",
            "/v1/models?limit=1000",
            "native-claude-credential",
            "",
            &[(UNIFIED_GATEWAY_TOKEN_HEADER, bridge.bearer_token())],
        ),
    );
    assert_eq!(status(&response), 200, "{response}");
    let catalog: serde_json::Value =
        serde_json::from_str(response.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    catalog["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            format!(
                "{} | {}",
                row["id"].as_str().unwrap(),
                row["display_name"].as_str().unwrap()
            )
        })
        .collect()
}

/// #937 Phase 4: Kimi is a unified route like DeepSeek -- advertised only
/// with its own key, served with only that key, and structurally unable
/// to see another provider's credential or have its key seen by one.
#[test]
fn unified_kimi_route_is_key_gated_and_credential_isolated() {
    let claude = FakeResponses::start();
    let deepseek = FakeResponses::start();
    let kimi = FakeResponses::start();

    let without = BridgeHandle::start(
        BridgeConfig::default().with_unified_gateway(
            UnifiedGatewayConfig::new(Some("deepseek-vault-canary".to_string()), false)
                .with_upstreams(claude.base_url.clone(), deepseek.base_url.clone())
                .with_route_upstream(ModelProvider::Kimi, kimi.base_url.clone()),
        ),
    )
    .unwrap();
    assert!(
        !unified_catalog_ids_of(&without)
            .iter()
            .any(|row| row.contains("kimi")),
        "no Kimi key, no Kimi row"
    );
    let refused = request(
        without.socket_addr(),
        &unified_message_request(&without, "clud-claude-kimi-k3", "no-kimi", "native-oauth"),
    );
    assert_eq!(status(&refused), 400, "{refused}");
    assert!(
        kimi.requests().is_empty(),
        "a keyless route must never be dialed"
    );

    // The key is added after the upstream override on purpose: the
    // override must survive, or a test key would dial the real endpoint.
    let bridge = BridgeHandle::start(
        BridgeConfig::default().with_unified_gateway(
            UnifiedGatewayConfig::new(Some("deepseek-vault-canary".to_string()), false)
                .with_upstreams(claude.base_url.clone(), deepseek.base_url.clone())
                .with_route_upstream(ModelProvider::Kimi, kimi.base_url.clone())
                .with_route(ModelProvider::Kimi, Some("kimi-vault-canary".to_string())),
        ),
    )
    .unwrap();
    assert_eq!(
        unified_catalog_ids_of(&bridge),
        vec![
            "clud-claude-deepseek-v4-pro-0813 | DeepSeek V4 Pro 0813",
            "clud-claude-deepseek-flash | DeepSeek V4.1 Flash",
            "clud-claude-kimi-k3 | Kimi K3",
        ]
    );
    for model in ["clud-claude-kimi-k3", "kimi-k3", "kimi-k3[1m]"] {
        let response = request(
            bridge.socket_addr(),
            &unified_message_request(&bridge, model, "kimi-session", "native-oauth-canary"),
        );
        assert_eq!(status(&response), 200, "{model}: {response}");
    }
    let deepseek_turn = request(
        bridge.socket_addr(),
        &unified_message_request(
            &bridge,
            "clud-claude-deepseek-flash",
            "kimi-session",
            "native-oauth-canary",
        ),
    );
    assert_eq!(status(&deepseek_turn), 200, "{deepseek_turn}");

    let kimi_requests = kimi.requests();
    assert_eq!(kimi_requests.len(), 3);
    for raw in &kimi_requests {
        assert!(raw.starts_with("POST /v1/messages "), "{raw}");
        assert!(raw.contains("kimi-k3[1m]"), "{raw}");
        assert!(raw.contains("Bearer kimi-vault-canary"), "{raw}");
        for forbidden in [
            bridge.bearer_token(),
            "native-oauth-canary",
            "native-claude-api-key",
            "deepseek-vault-canary",
        ] {
            assert!(!raw.contains(forbidden), "Kimi leaked {forbidden}: {raw}");
        }
    }
    let deepseek_requests = deepseek.requests();
    assert_eq!(deepseek_requests.len(), 1);
    assert!(deepseek_requests[0].contains("Bearer deepseek-vault-canary"));
    assert!(!deepseek_requests[0].contains("kimi-vault-canary"));
    assert!(
        claude.requests().is_empty(),
        "no Kimi or DeepSeek ID may fall through to Anthropic"
    );
    assert!(!format!("{bridge:?}").contains("kimi-vault-canary"));

    // Token counting is provider-specific, so a Kimi ID gets the local
    // 404 that makes Claude Code estimate instead of asking Anthropic.
    let count = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages/count_tokens",
            "native-oauth-canary",
            r#"{"model":"clud-claude-kimi-k3","messages":[{"role":"user","content":"x"}]}"#,
            &[(UNIFIED_GATEWAY_TOKEN_HEADER, bridge.bearer_token())],
        ),
    );
    assert_eq!(status(&count), 404, "{count}");
    assert_eq!(kimi.requests().len(), 3, "count_tokens never reaches Kimi");
    assert!(claude.requests().is_empty(), "or Anthropic");
}

/// Build a raw upstream HTTP response for a canary to replay verbatim.
fn raw_response(status: u16, reason: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

#[test]
fn non_message_json_from_a_provider_fails_over_before_http_200_is_committed() {
    let valid = r#"{"id":"msg_ok","type":"message","role":"assistant","model":"claude-opus-4-1","content":[],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#;
    let claude = FakeResponses::start_with_response(Some(raw_response(200, "OK", valid)));
    let deepseek = FakeResponses::start_with_response(Some(raw_response(
        200,
        "OK",
        r#"{"error":{"message":"provider gateway fault"}}"#,
    )));
    let config = BridgeConfig::default().with_unified_gateway(
        UnifiedGatewayConfig::new(Some("deepseek-vault-canary".to_string()), false)
            .with_upstreams(claude.base_url.clone(), deepseek.base_url.clone())
            .with_failover(FailoverLadder::parse("claude-opus-4-1", true).unwrap()),
    );
    let bridge = BridgeHandle::start(config).unwrap();
    let response = request(
        bridge.socket_addr(),
        &unified_message_request(
            &bridge,
            "clud-claude-deepseek-flash",
            "malformed-json-session",
            "native-claude-oauth-canary",
        ),
    );
    assert_eq!(status(&response), 200, "{response}");
    assert!(response.contains("msg_ok"), "{response}");
    assert!(!response.contains("provider gateway fault"), "{response}");
    assert_eq!(deepseek.requests().len(), 1);
    assert_eq!(claude.requests().len(), 1);
}

#[test]
fn non_message_json_without_a_fallback_is_a_named_gateway_error() {
    let claude = FakeResponses::start();
    let deepseek =
        FakeResponses::start_with_response(Some(raw_response(200, "OK", r#"{"choices":[]}"#)));
    let config = BridgeConfig::default().with_unified_gateway(
        UnifiedGatewayConfig::new(Some("deepseek-vault-canary".to_string()), false)
            .with_upstreams(claude.base_url.clone(), deepseek.base_url.clone()),
    );
    let bridge = BridgeHandle::start(config).unwrap();
    let response = request(
        bridge.socket_addr(),
        &unified_message_request(
            &bridge,
            "clud-claude-deepseek-flash",
            "malformed-no-fallback",
            "native-claude-oauth-canary",
        ),
    );
    assert_eq!(status(&response), 502, "{response}");
    assert!(response.contains("gateway route deepseek"), "{response}");
    assert_eq!(deepseek.requests().len(), 1, "do not reissue malformed 200");
    assert!(claude.requests().is_empty());
}

#[test]
fn zero_complete_sse_events_use_the_same_fault_as_non_message_json() {
    for body in ["", "event: message_start\n", ": data: fake event\n\n"] {
        let claude = FakeResponses::start();
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes();
        let deepseek = FakeResponses::start_with_response(Some(reply));
        let config = BridgeConfig::default().with_unified_gateway(
            UnifiedGatewayConfig::new(Some("deepseek-vault-canary".to_string()), false)
                .with_upstreams(claude.base_url.clone(), deepseek.base_url.clone()),
        );
        let bridge = BridgeHandle::start(config).unwrap();
        let response = request(
            bridge.socket_addr(),
            &unified_message_request(
                &bridge,
                "clud-claude-deepseek-flash",
                "empty-stream-session",
                "native-claude-oauth-canary",
            ),
        );
        assert_eq!(status(&response), 502, "{body:?}: {response}");
        assert!(
            response.contains("gateway route deepseek"),
            "{body:?}: {response}"
        );
    }
}

#[test]
fn empty_sse_stream_descends_to_a_healthy_route() {
    let valid = r#"{"id":"msg_ok","type":"message","role":"assistant","model":"claude-opus-4-1","content":[],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#;
    let claude = FakeResponses::start_with_response(Some(raw_response(200, "OK", valid)));
    let empty = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
    let deepseek = FakeResponses::start_with_response(Some(empty));
    let config = BridgeConfig::default().with_unified_gateway(
        UnifiedGatewayConfig::new(Some("deepseek-vault-canary".to_string()), false)
            .with_upstreams(claude.base_url.clone(), deepseek.base_url.clone())
            .with_failover(FailoverLadder::parse("claude-opus-4-1", true).unwrap()),
    );
    let bridge = BridgeHandle::start(config).unwrap();
    let response = request(
        bridge.socket_addr(),
        &unified_message_request(
            &bridge,
            "clud-claude-deepseek-flash",
            "empty-stream-failover",
            "native-claude-oauth-canary",
        ),
    );
    assert_eq!(status(&response), 200, "{response}");
    assert!(response.contains("msg_ok"), "{response}");
    assert_eq!(deepseek.requests().len(), 1);
    assert_eq!(claude.requests().len(), 1);
}

#[test]
fn text_plain_response_keeps_the_existing_proxy_behavior() {
    let claude = FakeResponses::start();
    let body = "legacy plain response";
    let plain = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes();
    let deepseek = FakeResponses::start_with_response(Some(plain));
    let config = BridgeConfig::default().with_unified_gateway(
        UnifiedGatewayConfig::new(Some("deepseek-vault-canary".to_string()), false)
            .with_upstreams(claude.base_url.clone(), deepseek.base_url.clone()),
    );
    let bridge = BridgeHandle::start(config).unwrap();
    let response = request(
        bridge.socket_addr(),
        &unified_message_request(
            &bridge,
            "clud-claude-deepseek-flash",
            "plain-session",
            "native-claude-oauth-canary",
        ),
    );
    assert_eq!(status(&response), 200, "{response}");
    assert!(response.contains(body), "{response}");
    assert!(claude.requests().is_empty());
}

/// The whole point of #968: a spent route is replayed onto the next rung
/// *before* a byte reaches the client, so the client sees one ordinary 200
/// and never learns a provider declined.
#[test]
fn an_exhausted_route_is_replayed_onto_the_next_rung_before_the_client_sees_anything() {
    let claude = FakeResponses::start();
    let deepseek = FakeResponses::start_with_responses(vec![Some(raw_response(
        429,
        "Too Many Requests",
        r#"{"error":{"message":"Rate limit exceeded: free-models-per-day-stealth"}}"#,
    ))]);
    let config = BridgeConfig::default().with_unified_gateway(
        UnifiedGatewayConfig::new(Some("deepseek-vault-canary".to_string()), false)
            .with_upstreams(claude.base_url.clone(), deepseek.base_url.clone())
            .with_failover(FailoverLadder::parse("claude-opus-4-1", true).unwrap()),
    );
    let bridge = BridgeHandle::start(config).unwrap();

    let response = request(
        bridge.socket_addr(),
        &unified_message_request(
            &bridge,
            "clud-claude-deepseek-flash",
            "failover-session",
            "native-claude-oauth-canary",
        ),
    );

    assert_eq!(
        status(&response),
        200,
        "the client must never see the exhausted route's 429: {response}"
    );
    assert!(
        !response.contains("free-models-per-day"),
        "no part of the declined response may reach the client: {response}"
    );

    let deepseek_requests = deepseek.requests();
    assert_eq!(
        deepseek_requests.len(),
        1,
        "the spent route must be tried exactly once"
    );

    let replayed = claude.requests().pop().expect("the rung was taken");
    assert!(
        replayed.contains("claude-opus-4-1"),
        "the replay must carry the rung's model: {replayed}"
    );
    assert!(
        replayed.contains("route clud-claude-deepseek-flash"),
        "the replay must carry the caller's original transcript: {replayed}"
    );
    assert!(
        !replayed.contains("deepseek-vault-canary"),
        "credentials must not cross a provider boundary: {replayed}"
    );
}

/// The reported wedge, reproduced and fixed (#968).
///
/// A session on OpenRouter's free daily tier exhausted its quota and had no
/// in-session escape: `/model` moves the model ID, not the upstream. Routed
/// through the gateway, the same exhaustion lands on the Claude rung and
/// the turn completes.
#[test]
fn an_exhausted_openrouter_route_continues_on_claude_without_the_client_noticing() {
    let claude = FakeResponses::start();
    let openrouter = FakeResponses::start_with_responses(vec![Some(raw_response(
        429,
        "Too Many Requests",
        r#"{"error":{"message":"Rate limit exceeded: free-models-per-day-stealth"}}"#,
    ))]);
    let config = BridgeConfig::default().with_unified_gateway(
        UnifiedGatewayConfig::new(None, false)
            .with_openrouter(Some("openrouter-vault-canary".to_string()))
            .with_upstreams(claude.base_url.clone(), String::new())
            .with_openrouter_upstream(openrouter.base_url.clone())
            .with_failover(FailoverLadder::parse("claude-opus-4-1", true).unwrap()),
    );
    let bridge = BridgeHandle::start(config).unwrap();

    let response = request(
        bridge.socket_addr(),
        &unified_message_request(
            &bridge,
            "clud-claude-openrouter-sonnet",
            "openrouter-session",
            "native-claude-oauth-canary",
        ),
    );

    assert_eq!(status(&response), 200, "{response}");
    let sent = openrouter.requests().pop().expect("openrouter was tried");
    assert!(
        sent.contains("~anthropic/claude-sonnet-latest"),
        "the reviewed OpenRouter wire ID must be used: {sent}"
    );
    assert!(
        sent.contains("Bearer openrouter-vault-canary"),
        "OpenRouter must receive its own credential: {sent}"
    );

    let rescued = claude.requests().pop().expect("the Claude rung was taken");
    assert!(rescued.contains("claude-opus-4-1"), "{rescued}");
    assert!(
        !rescued.contains("openrouter-vault-canary"),
        "credentials must not cross a provider boundary: {rescued}"
    );
}

/// The operator surface: what the ladder is, what each route's health is,
/// and the escape hatch for a clock-less failure.
#[test]
fn route_status_reports_health_and_clear_restores_a_drained_route() {
    let claude = FakeResponses::start();
    let deepseek = FakeResponses::start_with_responses(vec![Some(raw_response(
        402,
        "Payment Required",
        r#"{"error":{"message":"This request requires more credits"}}"#,
    ))]);
    let config = BridgeConfig::default().with_unified_gateway(
        UnifiedGatewayConfig::new(Some("deepseek-vault-canary".to_string()), false)
            .with_upstreams(claude.base_url.clone(), deepseek.base_url.clone())
            .with_failover(FailoverLadder::parse("claude-opus-4-1,deepseek-flash", false).unwrap()),
    );
    let bridge = BridgeHandle::start(config).unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();

    let status_request = || {
        request(
            addr,
            &authorized_with_headers(
                "GET",
                "/_clud/route/status",
                "native-claude-oauth-canary",
                "",
                &[(UNIFIED_GATEWAY_TOKEN_HEADER, &token)],
            ),
        )
    };

    let before = status_request();
    assert_eq!(status(&before), 200, "{before}");
    assert!(
        before.contains("\"cost\":\"subscription\""),
        "the ladder must name who pays: {before}"
    );
    assert!(
        before.contains("\"withheld_for_consent\":true"),
        "a metered rung without consent must say so: {before}"
    );

    // Drain DeepSeek, then confirm the ledger reports it with no clock.
    let drained = request(
        addr,
        &unified_message_request(
            &bridge,
            "clud-claude-deepseek-flash",
            "status-session",
            "native-claude-oauth-canary",
        ),
    );
    assert_eq!(
        status(&drained),
        200,
        "the Claude rung serves it: {drained}"
    );

    let after = status_request();
    assert!(
        after.contains("\"status\":\"down\"") && after.contains("\"reason\":\"drained\""),
        "a spent balance must be reported as down, not cooling: {after}"
    );

    let cleared = request(
        addr,
        &authorized_with_headers(
            "POST",
            "/_clud/route/clear",
            "native-claude-oauth-canary",
            r#"{"route":"deepseek"}"#,
            &[(UNIFIED_GATEWAY_TOKEN_HEADER, &token)],
        ),
    );
    assert_eq!(status(&cleared), 200, "{cleared}");
    let restored = status_request();
    assert!(
        !restored.contains("\"reason\":\"drained\""),
        "clearing must restore the route a top-up fixed: {restored}"
    );
}

/// `route_health` asserts this at the unit level; this pins the gateway
/// wiring to the same contract. A committed *failure* says nothing about
/// the route, so it must not clear a cooldown the ledger is still serving.
#[test]
fn a_committed_failure_does_not_clear_a_cooling_route() {
    let claude = FakeResponses::start();
    let deepseek = FakeResponses::start_with_responses(vec![
        // First: drains the route and is failed over.
        Some(raw_response(
            402,
            "Payment Required",
            r#"{"error":{"message":"This request requires more credits"}}"#,
        )),
        // Second: a malformed request, committed straight through.
        Some(raw_response(
            400,
            "Bad Request",
            r#"{"error":{"type":"invalid_request_error","message":"bad shape"}}"#,
        )),
    ]);
    let config = BridgeConfig::default().with_unified_gateway(
        UnifiedGatewayConfig::new(Some("deepseek-vault-canary".to_string()), false)
            .with_upstreams(claude.base_url.clone(), deepseek.base_url.clone())
            .with_failover(FailoverLadder::parse("claude-opus-4-1", true).unwrap()),
    );
    let bridge = BridgeHandle::start(config).unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();

    for session in ["drain", "fatal"] {
        let _ = request(
            addr,
            &unified_message_request(
                &bridge,
                "clud-claude-deepseek-flash",
                session,
                "native-claude-oauth-canary",
            ),
        );
    }

    let status_body = request(
        addr,
        &authorized_with_headers(
            "GET",
            "/_clud/route/status",
            "native-claude-oauth-canary",
            "",
            &[(UNIFIED_GATEWAY_TOKEN_HEADER, &token)],
        ),
    );
    assert!(
        status_body.contains("\"reason\":\"drained\""),
        "the 400 must not have resurrected the drained route: {status_body}"
    );
}

/// The control surface is gateway-token gated exactly like `/v1/messages`.
#[test]
fn route_status_requires_the_gateway_token() {
    let claude = FakeResponses::start();
    let config = BridgeConfig::default().with_unified_gateway(
        UnifiedGatewayConfig::new(None, false)
            .with_upstreams(claude.base_url.clone(), String::new()),
    );
    let bridge = BridgeHandle::start(config).unwrap();
    let denied = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "GET",
            "/_clud/route/status",
            "native-claude-oauth-canary",
            "",
            &[(UNIFIED_GATEWAY_TOKEN_HEADER, "wrong-token")],
        ),
    );
    assert_eq!(status(&denied), 401, "{denied}");
}

/// A malformed request fails identically everywhere, so replaying it would
/// only spend a second account to reproduce the same error.
#[test]
fn a_request_fatal_failure_never_descends_the_ladder() {
    let claude = FakeResponses::start();
    let deepseek = FakeResponses::start_with_responses(vec![Some(raw_response(
        400,
        "Bad Request",
        r#"{"error":{"type":"invalid_request_error","message":"bad shape"}}"#,
    ))]);
    let config = BridgeConfig::default().with_unified_gateway(
        UnifiedGatewayConfig::new(Some("deepseek-vault-canary".to_string()), false)
            .with_upstreams(claude.base_url.clone(), deepseek.base_url.clone())
            .with_failover(FailoverLadder::parse("claude-opus-4-1", true).unwrap()),
    );
    let bridge = BridgeHandle::start(config).unwrap();

    let response = request(
        bridge.socket_addr(),
        &unified_message_request(
            &bridge,
            "clud-claude-deepseek-flash",
            "fatal-session",
            "native-claude-oauth-canary",
        ),
    );

    assert_eq!(status(&response), 400, "{response}");
    assert!(
        claude.requests().is_empty(),
        "a 400 must not be replayed onto a second account"
    );
}

/// The one 400 that *does* descend the ladder. A guardrail exclusion leaves
/// the request well-formed and only the route's own configuration
/// unwilling, so replaying the identical bytes onto the next rung is safe
/// and is the difference between a relaunch and a re-route.
#[test]
fn a_policy_rejected_route_is_replayed_onto_the_next_rung() {
    let claude = FakeResponses::start();
    let deepseek = FakeResponses::start_with_responses(vec![Some(raw_response(
        400,
        "Bad Request",
        "API Error: 400 0 endpoints out of 1 requested are available \
         matching your guardrail restrictions and data policy. \
         ZDR violation (guardrail)",
    ))]);
    let config = BridgeConfig::default().with_unified_gateway(
        UnifiedGatewayConfig::new(Some("deepseek-vault-canary".to_string()), false)
            .with_upstreams(claude.base_url.clone(), deepseek.base_url.clone())
            .with_failover(FailoverLadder::parse("claude-opus-4-1", true).unwrap()),
    );
    let bridge = BridgeHandle::start(config).unwrap();

    let response = request(
        bridge.socket_addr(),
        &unified_message_request(
            &bridge,
            "clud-claude-deepseek-flash",
            "policy-rejected-session",
            "native-claude-oauth-canary",
        ),
    );

    // The client sees one 200 and never learns the first rung declined —
    // the pre-commit replay is what keeps a policy rejection invisible.
    assert_eq!(status(&response), 200, "{response}");
    assert_eq!(
        claude.requests().len(),
        1,
        "the identical bytes must be replayed onto the fallback rung"
    );
}

/// With no ladder configured the gateway takes exactly today's path: the
/// upstream status reaches the client unchanged and nothing is buffered.
#[test]
fn without_a_ladder_the_upstream_status_reaches_the_client_unchanged() {
    let claude = FakeResponses::start();
    let deepseek = FakeResponses::start_with_responses(vec![Some(raw_response(
        429,
        "Too Many Requests",
        r#"{"error":{"message":"Rate limit exceeded: free-models-per-day-stealth"}}"#,
    ))]);
    let config = BridgeConfig::default().with_unified_gateway(
        UnifiedGatewayConfig::new(Some("deepseek-vault-canary".to_string()), false)
            .with_upstreams(claude.base_url.clone(), deepseek.base_url.clone()),
    );
    let bridge = BridgeHandle::start(config).unwrap();

    let response = request(
        bridge.socket_addr(),
        &unified_message_request(
            &bridge,
            "clud-claude-deepseek-flash",
            "no-ladder-session",
            "native-claude-oauth-canary",
        ),
    );

    assert_eq!(status(&response), 429, "{response}");
    assert!(
        claude.requests().is_empty(),
        "an unconfigured ladder must never reach another provider"
    );
}

#[test]
fn unified_wire_ids_route_to_their_own_provider_not_anthropic() {
    let codex = FakeResponses::start();
    let claude = FakeResponses::start();
    let deepseek = FakeResponses::start();
    let config = BridgeConfig::default()
        .with_test_upstream_url(Some(codex.base_url.clone()))
        .with_unified_gateway(
            UnifiedGatewayConfig::new(Some("deepseek-vault-canary".to_string()), true)
                .with_upstreams(claude.base_url.clone(), deepseek.base_url.clone()),
        );
    let bridge = BridgeHandle::start(config).unwrap();

    // A persisted or continued session can carry provider wire IDs
    // instead of discovery IDs. Each must reach its own upstream.
    let deepseek_wire = request(
        bridge.socket_addr(),
        &unified_message_request(
            &bridge,
            "deepseek-v4-pro[1m]",
            "unified-wire-deepseek",
            "native-claude-oauth-canary",
        ),
    );
    assert_eq!(status(&deepseek_wire), 200, "{deepseek_wire}");
    let deepseek_request = deepseek.requests().pop().unwrap();
    assert!(deepseek_request.starts_with("POST /v1/messages "));
    assert!(deepseek_request.contains("deepseek-v4-pro[1m]"));
    assert!(deepseek_request.contains("Bearer deepseek-vault-canary"));
    assert!(!deepseek_request.contains("native-claude-oauth-canary"));

    let codex_wire = request(
        bridge.socket_addr(),
        &unified_message_request(
            &bridge,
            "gpt-5.6-terra",
            "unified-wire-codex",
            "native-claude-oauth-canary",
        ),
    );
    assert_eq!(status(&codex_wire), 200, "{codex_wire}");
    let codex_request = codex.requests().pop().unwrap();
    assert!(codex_request.starts_with("POST /v1/responses "));
    assert!(codex_request.contains("gpt-5.6-terra"));
    assert!(codex_request.contains("Bearer clud-test-upstream-key"));
    assert!(!codex_request.contains("native-claude-oauth-canary"));

    assert!(
        claude.requests().is_empty(),
        "a known provider wire ID must never reach Anthropic"
    );
}

#[test]
fn unified_native_count_tokens_is_proxied_with_claude_auth() {
    let body = r#"{"input_tokens":7}"#;
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes();
    let claude = FakeResponses::start_with_response(Some(reply));
    let other = FakeResponses::start();
    let config = BridgeConfig::default().with_unified_gateway(
        UnifiedGatewayConfig::new(None, false)
            .with_upstreams(claude.base_url.clone(), other.base_url.clone()),
    );
    let bridge = BridgeHandle::start(config).unwrap();
    let request_body =
        r#"{"model":"claude-opus-4-1","messages":[{"role":"user","content":"measure"}]}"#;
    let response = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages/count_tokens",
            "native-count-token-canary",
            request_body,
            &[
                (UNIFIED_GATEWAY_TOKEN_HEADER, bridge.bearer_token()),
                ("Anthropic-Version", "2023-06-01"),
            ],
        ),
    );
    assert_eq!(status(&response), 200, "{response}");
    assert!(response.contains(r#"{"input_tokens":7}"#));
    let upstream = claude.requests().pop().unwrap();
    assert!(upstream.starts_with("POST /v1/messages/count_tokens "));
    assert!(upstream.contains("Bearer native-count-token-canary"));
    assert!(!upstream.contains(bridge.bearer_token()));

    for synthetic in [
        serde_json::json!({
            "model": "clud-claude-codex-sol",
            "messages": [{"role": "user", "content": "measure"}],
        })
        .to_string(),
        // A persisted session may name the provider wire ID instead of
        // its discovery ID; it must not be proxied to Anthropic.
        serde_json::json!({
            "model": "deepseek-v4-pro[1m]",
            "messages": [{"role": "user", "content": "measure"}],
        })
        .to_string(),
    ] {
        let unsupported = request(
            bridge.socket_addr(),
            &authorized_with_headers(
                "POST",
                "/v1/messages/count_tokens",
                "native-count-token-canary",
                &synthetic,
                &[(UNIFIED_GATEWAY_TOKEN_HEADER, bridge.bearer_token())],
            ),
        );
        assert_eq!(status(&unsupported), 404, "{unsupported}");
    }
    assert_eq!(
        claude.requests().len(),
        1,
        "only the native Claude count request may reach Anthropic"
    );
}

#[test]
fn unified_provider_switches_reseed_codex_without_private_output_items() {
    let codex = FakeResponses::start_with_responses(vec![Some(recovery_success_response()), None]);
    let claude = FakeResponses::start();
    let deepseek = FakeResponses::start();
    let config = BridgeConfig::default()
        .with_test_upstream_url(Some(codex.base_url.clone()))
        .with_unified_gateway(
            UnifiedGatewayConfig::new(Some("deepseek-route-key".to_string()), true)
                .with_upstreams(claude.base_url.clone(), deepseek.base_url.clone()),
        );
    let bridge = BridgeHandle::start(config).unwrap();
    let session = "provider-switch-session";
    let turn = |model: &str, messages: serde_json::Value| {
        let body = serde_json::json!({
            "model": model,
            "messages": messages,
            "stream": false,
        })
        .to_string();
        request(
            bridge.socket_addr(),
            &authorized_with_headers(
                "POST",
                "/v1/messages",
                "native-route-credential",
                &body,
                &[
                    (UNIFIED_GATEWAY_TOKEN_HEADER, bridge.bearer_token()),
                    ("X-Claude-Code-Session-Id", session),
                    ("Anthropic-Version", "2023-06-01"),
                ],
            ),
        )
    };

    let first_claude = turn(
        "claude-opus-4-1",
        serde_json::json!([{"role": "user", "content": "first claude prompt"}]),
    );
    assert_eq!(status(&first_claude), 200, "{first_claude}");
    let first_codex = turn(
        "clud-claude-codex-sol",
        serde_json::json!([
            {"role": "user", "content": "first claude prompt"},
            {"role": "assistant", "content": "first claude visible answer"},
            {"role": "user", "content": "first codex prompt"}
        ]),
    );
    assert_eq!(status(&first_codex), 200, "{first_codex}");
    let switched_deepseek = turn(
        "clud-claude-deepseek-flash",
        serde_json::json!([
            {"role": "user", "content": "first claude prompt"},
            {"role": "assistant", "content": "first claude visible answer"},
            {"role": "user", "content": "first codex prompt"},
            {"role": "assistant", "content": "recovered"},
            {"role": "user", "content": "deepseek prompt"}
        ]),
    );
    assert_eq!(status(&switched_deepseek), 200, "{switched_deepseek}");
    let switched_claude = turn(
        "claude-opus-4-1",
        serde_json::json!([
            {"role": "user", "content": "first claude prompt"},
            {"role": "assistant", "content": "first claude visible answer"},
            {"role": "user", "content": "first codex prompt"},
            {"role": "assistant", "content": "recovered"},
            {"role": "user", "content": "deepseek prompt"},
            {"role": "assistant", "content": "deepseek visible answer"},
            {"role": "user", "content": "second claude prompt"}
        ]),
    );
    assert_eq!(status(&switched_claude), 200, "{switched_claude}");
    let final_codex = turn(
        "clud-claude-codex-terra",
        serde_json::json!([
            {"role": "user", "content": "first claude prompt"},
            {"role": "assistant", "content": "first claude visible answer"},
            {"role": "user", "content": "first codex prompt"},
            {"role": "assistant", "content": "recovered"},
            {"role": "user", "content": "deepseek prompt"},
            {"role": "assistant", "content": "deepseek visible answer"},
            {"role": "user", "content": "second claude prompt"},
            {"role": "assistant", "content": "second claude visible answer"},
            {"role": "user", "content": "final codex prompt"}
        ]),
    );
    assert_eq!(status(&final_codex), 200, "{final_codex}");

    let requests = codex.requests();
    assert_eq!(requests.len(), 2);
    let final_request = &requests[1];
    assert!(final_request.contains("first claude prompt"));
    assert!(final_request.contains("deepseek visible answer"));
    assert!(final_request.contains("second claude visible answer"));
    assert!(final_request.contains("final codex prompt"));
    assert!(
        !final_request.contains("msg_recovered"),
        "provider-private Codex output IDs crossed a route epoch: {final_request}"
    );
}

/// The epoch cycle with every route: Claude -> Codex -> DeepSeek -> Kimi
/// -> Claude -> Codex. Kimi is its own epoch, so Codex's private output
/// items still cannot survive the trip.
#[test]
fn unified_route_epoch_cycle_includes_kimi() {
    let codex = FakeResponses::start_with_responses(vec![Some(recovery_success_response()), None]);
    let claude = FakeResponses::start();
    let deepseek = FakeResponses::start();
    let kimi = FakeResponses::start();
    let config = BridgeConfig::default()
        .with_test_upstream_url(Some(codex.base_url.clone()))
        .with_unified_gateway(
            UnifiedGatewayConfig::new(Some("deepseek-route-key".to_string()), true)
                .with_upstreams(claude.base_url.clone(), deepseek.base_url.clone())
                .with_route(ModelProvider::Kimi, Some("kimi-route-key".to_string()))
                .with_route_upstream(ModelProvider::Kimi, kimi.base_url.clone()),
        );
    let bridge = BridgeHandle::start(config).unwrap();
    let mut history = Vec::new();
    let mut turn = |model: &str, prompt: &str, answer: Option<&str>| {
        history.push(serde_json::json!({"role": "user", "content": prompt}));
        let body = serde_json::json!({
            "model": model,
            "messages": history,
            "stream": false,
        })
        .to_string();
        let response = request(
            bridge.socket_addr(),
            &authorized_with_headers(
                "POST",
                "/v1/messages",
                "native-route-credential",
                &body,
                &[
                    (UNIFIED_GATEWAY_TOKEN_HEADER, bridge.bearer_token()),
                    ("X-Claude-Code-Session-Id", "kimi-epoch-session"),
                    ("Anthropic-Version", "2023-06-01"),
                ],
            ),
        );
        assert_eq!(status(&response), 200, "{model}: {response}");
        if let Some(answer) = answer {
            history.push(serde_json::json!({"role": "assistant", "content": answer}));
        }
    };
    turn("claude-opus-4-1", "claude prompt", Some("claude answer"));
    turn("clud-claude-codex-sol", "codex prompt", Some("recovered"));
    turn(
        "clud-claude-deepseek-flash",
        "deepseek prompt",
        Some("deepseek answer"),
    );
    turn("clud-claude-kimi-k3", "kimi prompt", Some("kimi answer"));
    turn(
        "claude-opus-4-1",
        "second claude prompt",
        Some("second claude answer"),
    );
    turn("clud-claude-codex-terra", "final codex prompt", None);

    assert_eq!(kimi.requests().len(), 1);
    assert!(kimi.requests()[0].contains("Bearer kimi-route-key"));
    let requests = codex.requests();
    assert_eq!(requests.len(), 2);
    let final_request = &requests[1];
    assert!(final_request.contains("kimi answer"));
    assert!(final_request.contains("final codex prompt"));
    assert!(
        !final_request.contains("msg_recovered"),
        "provider-private Codex output IDs crossed a route epoch: {final_request}"
    );
    for raw in codex.requests().iter().chain(deepseek.requests().iter()) {
        assert!(!raw.contains("kimi-route-key"), "{raw}");
    }
}

#[test]
fn unified_routes_come_from_the_registry_and_drop_on_a_missing_key() {
    let config = UnifiedGatewayConfig::new(Some("d".to_string()), false)
        .with_openrouter(Some("o".to_string()))
        .with_route(ModelProvider::Kimi, Some("k".to_string()));
    for provider in [
        ModelProvider::DeepSeek,
        ModelProvider::Kimi,
        ModelProvider::OpenRouter,
    ] {
        let route = config.route_for(provider).unwrap();
        assert_eq!(
            route.base_url,
            crate::provider_registry::descriptor_for(provider)
                .unwrap()
                .anthropic_base_url
        );
        assert!(config.provider_available(provider));
    }
    // Claude and Codex have no descriptor, so no direct route.
    let config = config
        .with_route(ModelProvider::Claude, Some("c".to_string()))
        .with_route(ModelProvider::Kimi, None);
    assert!(config.route_for(ModelProvider::Claude).is_none());
    assert!(!config.provider_available(ModelProvider::Claude));
    assert!(!config.provider_available(ModelProvider::Kimi));
    assert!(!config.provider_available(ModelProvider::Codex));
    assert!(!format!("{config:?}").contains("\"d\""));
}

#[test]
fn unified_native_claude_preserves_effort_payload_and_required_headers_byte_for_byte() {
    let anthropic = FakeResponses::start();
    let codex = FakeResponses::start();
    let deepseek = FakeResponses::start();
    let bridge = BridgeHandle::start(unified_config(&anthropic, &codex, &deepseek)).unwrap();
    let body = r#"{ "model":"claude-opus-4-8", "messages":[{"role":"user","content":"fixture prompt"}], "thinking":{"type":"adaptive","fixture":{"keep":true}}, "output_config":{"effort":"xhigh","format":{"type":"json_schema"}}, "stream":false }"#;

    let response = unified_request(&bridge, body, "native-byte-session", None);
    assert_eq!(status(&response), 200, "{response}");
    let requests = anthropic.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(captured_body(&requests[0]), body);
    let sent = requests[0].to_ascii_lowercase();
    for required in [
        "authorization: bearer claude-oauth-canary",
        "x-api-key: claude-api-key-canary",
        "anthropic-version: 2023-06-01",
        "anthropic-beta: oauth-2025-04-20,fixture-capability",
    ] {
        assert!(sent.contains(required), "missing {required}: {sent}");
    }
    for forbidden in [bridge.bearer_token(), "deepseek-route-canary"] {
        assert!(!requests[0].contains(forbidden), "leaked {forbidden}");
    }
    assert!(codex.requests().is_empty());
    assert!(deepseek.requests().is_empty());
}

#[test]
fn unified_codex_models_and_efforts_reach_the_exact_responses_fields() {
    let anthropic = FakeResponses::start();
    let codex = FakeResponses::start();
    let deepseek = FakeResponses::start();
    let bridge = BridgeHandle::start(unified_config(&anthropic, &codex, &deepseek)).unwrap();
    let models = provider_catalog::models_for_provider(ModelProvider::Codex).collect::<Vec<_>>();
    let mut expected = Vec::new();
    for (model_index, model) in models.iter().enumerate() {
        let discovery = model.discovery_id.expect("Codex discovery id");
        for effort in model.supported_efforts {
            let body = serde_json::json!({
                "model": discovery,
                "messages": [{"role": "user", "content": "route matrix"}],
                "thinking": {"type": "adaptive"},
                "output_config": {"effort": effort.as_str()},
                "stream": false,
            })
            .to_string();
            let session = format!("codex-{model_index}");
            let response = unified_request(&bridge, &body, &session, None);
            assert_eq!(status(&response), 200, "{discovery} {effort}: {response}");
            expected.push((model.wire_id, effort.as_str()));
        }
    }

    let suffix = r#"{"model":"clud-claude-codex-terra@max","messages":[{"role":"user","content":"suffix wins"}],"thinking":{"type":"enabled","budget_tokens":9000},"output_config":{"effort":"low"},"stream":false}"#;
    assert_eq!(
        status(&unified_request(&bridge, suffix, "codex-suffix", None)),
        200
    );
    expected.push(("gpt-5.6-terra", "max"));

    let thinking = r#"{"model":"clud-claude-codex-luna","messages":[{"role":"user","content":"thinking fallback"}],"thinking":{"type":"enabled","budget_tokens":9000},"stream":false}"#;
    assert_eq!(
        status(&unified_request(&bridge, thinking, "codex-thinking", None)),
        200
    );
    expected.push(("gpt-6-luna", "high"));

    let catalog_default = r#"{"model":"clud-claude-codex-sol","messages":[{"role":"user","content":"default fallback"}],"thinking":{"type":"adaptive"},"stream":false}"#;
    assert_eq!(
        status(&unified_request(
            &bridge,
            catalog_default,
            "codex-default",
            None
        )),
        200
    );
    expected.push(("gpt-6-sol", "low"));

    let requests = codex.requests();
    assert_eq!(requests.len(), expected.len());
    for (request, (model, effort)) in requests.iter().zip(expected) {
        let body: serde_json::Value =
            serde_json::from_str(captured_body(request)).expect("Responses JSON");
        assert_eq!(body["model"], model);
        assert_eq!(body["reasoning"]["effort"], effort);
        assert!(!request.contains("claude-oauth-canary"));
        assert!(!request.contains("claude-api-key-canary"));
        assert!(!request.contains("deepseek-route-canary"));
    }

    let before_rejection = codex.requests().len();
    for rejected in ["minimal", "ultra"] {
        let body = serde_json::json!({
            "model": "clud-claude-codex-terra",
            "messages": [{"role": "user", "content": "reject locally"}],
            "output_config": {"effort": rejected},
            "stream": false,
        })
        .to_string();
        let response = unified_request(&bridge, &body, &format!("codex-reject-{rejected}"), None);
        assert_eq!(status(&response), 400, "{response}");
        assert!(response.contains(rejected), "{response}");
        assert!(response.contains("xhigh"), "{response}");
    }
    assert_eq!(
        codex.requests().len(),
        before_rejection,
        "a rejected effort must make zero upstream requests"
    );
    assert!(anthropic.requests().is_empty());
    assert!(deepseek.requests().is_empty());
}

#[test]
fn unified_deepseek_preserves_effort_for_both_models_without_codex_validation() {
    fn provider_effective_effort(incoming: &str) -> Option<&'static str> {
        match incoming {
            "low" | "medium" | "high" => Some("high"),
            "xhigh" | "max" => Some("max"),
            _ => None,
        }
    }

    let anthropic = FakeResponses::start();
    let codex = FakeResponses::start();
    let deepseek = FakeResponses::start();
    let bridge = BridgeHandle::start(unified_config(&anthropic, &codex, &deepseek)).unwrap();
    let models = [
        ("clud-claude-deepseek-v4-pro-0813", "deepseek-v4-pro[1m]"),
        ("clud-claude-deepseek-flash", "deepseek-flash[1m]"),
    ];
    // DeepSeek, not clud, owns this compatibility mapping. Assert both the
    // unchanged gateway payload and the provider-documented effective
    // level so this acceptance matrix cannot silently drift.
    let efforts = [
        ("low", "high"),
        ("medium", "high"),
        ("high", "high"),
        ("xhigh", "max"),
        ("max", "max"),
    ];
    for (model_index, (discovery, wire)) in models.iter().enumerate() {
        for (effort_index, (incoming, effective)) in efforts.iter().enumerate() {
            let body = serde_json::json!({
                "model": discovery,
                "messages": [{"role": "user", "content": "deepseek matrix"}],
                "thinking": {"type": "adaptive", "fixture": {"keep": true}},
                "output_config": {"effort": incoming, "fixture": {"keep": true}},
                "stream": false,
            })
            .to_string();
            let response = unified_request(
                &bridge,
                &body,
                &format!("deepseek-{model_index}-{effort_index}"),
                None,
            );
            assert_eq!(status(&response), 200, "{discovery} {incoming}: {response}");
            let requests = deepseek.requests();
            let sent = requests.last().expect("DeepSeek request");
            let sent_body: serde_json::Value =
                serde_json::from_str(captured_body(sent)).expect("Anthropic JSON");
            assert_eq!(sent_body["model"], *wire);
            assert_eq!(
                sent_body["thinking"],
                serde_json::json!({
                    "type": "adaptive",
                    "fixture": {"keep": true},
                })
            );
            assert_eq!(
                sent_body["output_config"],
                serde_json::json!({
                    "effort": incoming,
                    "fixture": {"keep": true},
                })
            );
            assert_eq!(
                provider_effective_effort(
                    sent_body["output_config"]["effort"]
                        .as_str()
                        .expect("DeepSeek effort string")
                ),
                Some(*effective),
                "provider mapping for {incoming}"
            );
            assert!(sent
                .to_ascii_lowercase()
                .contains("authorization: bearer deepseek-route-canary"));
            assert!(!sent.contains("claude-oauth-canary"));
            assert!(!sent.contains("claude-api-key-canary"));
            assert!(!sent.contains(bridge.bearer_token()));
        }
    }

    let future = r#"{"model":"clud-claude-deepseek-flash","messages":[{"role":"user","content":"future effort"}],"output_config":{"effort":"future-provider-level"},"stream":false}"#;
    assert_eq!(
        status(&unified_request(&bridge, future, "deepseek-future", None)),
        200
    );
    let requests = deepseek.requests();
    let body: serde_json::Value =
        serde_json::from_str(captured_body(requests.last().unwrap())).expect("Anthropic JSON");
    assert_eq!(body["output_config"]["effort"], "future-provider-level");
    assert!(anthropic.requests().is_empty());
    assert!(codex.requests().is_empty());
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "complexity ratchet baseline (zackees/ci.yml#229); split this function"
)]
fn unified_provider_switch_reseeds_codex_and_keeps_main_and_agent_efforts_independent() {
    let anthropic = FakeResponses::start();
    let codex = FakeResponses::start();
    let deepseek = FakeResponses::start();
    let bridge = BridgeHandle::start(unified_config(&anthropic, &codex, &deepseek)).unwrap();
    let session = "switch-session";
    let turn = |model: &str, messages: serde_json::Value, effort: &str| {
        serde_json::json!({
            "model": model,
            "messages": messages,
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": effort},
            "stream": false,
        })
        .to_string()
    };

    let claude_first = turn(
        "claude-opus-4-8",
        serde_json::json!([{"role": "user", "content": "claude first"}]),
        "high",
    );
    assert_eq!(
        status(&unified_request(&bridge, &claude_first, session, None)),
        200
    );
    let codex_first = turn(
        "clud-claude-codex-terra",
        serde_json::json!([
            {"role": "user", "content": "claude first"},
            {"role": "assistant", "content": "claude reply"},
            {"role": "user", "content": "codex first"}
        ]),
        "high",
    );
    assert_eq!(
        status(&unified_request(&bridge, &codex_first, session, None)),
        200
    );
    let deepseek_turn = turn(
        "clud-claude-deepseek-v4-pro-0813",
        serde_json::json!([
            {"role": "user", "content": "claude first"},
            {"role": "assistant", "content": "claude reply"},
            {"role": "user", "content": "codex first"},
            {"role": "assistant", "content": "bridged reply"},
            {"role": "user", "content": "deepseek turn"}
        ]),
        "high",
    );
    assert_eq!(
        status(&unified_request(&bridge, &deepseek_turn, session, None)),
        200
    );
    let claude_return = turn(
        "claude-opus-4-8",
        serde_json::json!([
            {"role": "user", "content": "claude first"},
            {"role": "assistant", "content": "claude reply"},
            {"role": "user", "content": "codex first"},
            {"role": "assistant", "content": "bridged reply"},
            {"role": "user", "content": "deepseek turn"},
            {"role": "assistant", "content": "deepseek reply"},
            {"role": "user", "content": "claude return"}
        ]),
        "high",
    );
    assert_eq!(
        status(&unified_request(&bridge, &claude_return, session, None)),
        200
    );
    let codex_return = turn(
        "clud-claude-codex-luna",
        serde_json::json!([
            {"role": "user", "content": "claude first"},
            {"role": "assistant", "content": "claude reply"},
            {"role": "user", "content": "codex first"},
            {"role": "assistant", "content": "bridged reply"},
            {"role": "user", "content": "deepseek turn"},
            {"role": "assistant", "content": "deepseek reply"},
            {"role": "user", "content": "claude return"},
            {"role": "assistant", "content": "claude return reply"},
            {"role": "user", "content": "codex return"}
        ]),
        "high",
    );
    assert_eq!(
        status(&unified_request(&bridge, &codex_return, session, None)),
        200
    );

    let agent = turn(
        "clud-claude-deepseek-flash",
        serde_json::json!([{"role": "user", "content": "agent override"}]),
        "xhigh",
    );
    assert_eq!(
        status(&unified_request(
            &bridge,
            &agent,
            session,
            Some("child-agent")
        )),
        200
    );

    let codex_requests = codex.requests();
    let reseeded: serde_json::Value = serde_json::from_str(captured_body(
        codex_requests.last().expect("returning Codex request"),
    ))
    .expect("Responses JSON");
    assert_eq!(reseeded["model"], "gpt-6-luna");
    assert_eq!(reseeded["reasoning"]["effort"], "high");
    let text = reseeded["input"].to_string();
    for visible in [
        "claude first",
        "claude reply",
        "codex first",
        "deepseek turn",
        "deepseek reply",
        "claude return",
        "claude return reply",
        "codex return",
    ] {
        assert!(text.contains(visible), "missing {visible}: {text}");
    }
    let deepseek_requests = deepseek.requests();
    let agent_body: serde_json::Value = serde_json::from_str(captured_body(
        deepseek_requests.last().expect("agent DeepSeek request"),
    ))
    .expect("Anthropic JSON");
    assert_eq!(agent_body["output_config"]["effort"], "xhigh");
    for request in anthropic.requests() {
        let body: serde_json::Value =
            serde_json::from_str(captured_body(&request)).expect("Anthropic JSON");
        assert_eq!(body["output_config"]["effort"], "high");
    }
}

#[test]
fn transport_context_failure_compacts_and_retries_once() {
    let upstream = FakeResponses::start_with_responses(vec![
        None,
        Some(context_length_status_response()),
        Some(compact_success_response()),
        None,
    ]);
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let first = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    assert_eq!(status(&first), 200, "{first}");
    let continuation = r#"{"model":"claude-x","messages":[{"role":"user","content":"first"},{"role":"assistant","content":"done"},{"role":"user","content":"pending"}],"stream":false}"#;
    let recovered = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), continuation),
    );
    assert_eq!(status(&recovered), 200, "{recovered}");
    assert!(recovered.contains("bridged reply"), "{recovered}");
    let requests = upstream.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.starts_with("POST /v1/responses/compact HTTP/1.1"))
            .count(),
        1,
        "{requests:#?}"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.starts_with("POST /v1/responses HTTP/1.1"))
            .count(),
        3,
        "the transport error must be one bounded recovery cycle: {requests:#?}"
    );
}

#[test]
fn provider_compaction_finished_removes_summarize_turn() {
    let upstream = FakeResponses::start_with_responses(vec![
        Some(canonical_compaction_reply()),
        Some(compact_success_response()),
        Some(canonical_compaction_reply()),
        None,
    ]);
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();
    let headers = [("X-Claude-Code-Session-Id", "session-provider-compact")];
    let reply = request(
        addr,
        &authorized_with_headers("POST", "/v1/messages", &token, PROBE_BODY, &headers),
    );
    assert_eq!(status(&reply), 200, "{reply}");
    let compact = request(
        addr,
        &authorized(
            "POST",
            "/_clud/context/compact",
            &token,
            r#"{"hook_event_name":"PreCompact","trigger":"manual","session_id":"session-provider-compact"}"#,
        ),
    );
    assert_eq!(status(&compact), 204, "{compact}");
    let summarize = request(
        addr,
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            &token,
            r#"{"model":"claude-x","messages":[{"role":"user","content":"CRITICAL: Respond with TEXT ONLY summarize this context"}],"tools":[{"name":"Read","description":"Read a file","input_schema":{"type":"object"}}],"stream":false}"#,
            &headers,
        ),
    );
    assert_eq!(status(&summarize), 200, "{summarize}");
    let finished = request(
        addr,
        &authorized(
            "POST",
            "/_clud/context/compact-finished",
            &token,
            r#"{"hook_event_name":"SessionStart","source":"compact","session_id":"session-provider-compact"}"#,
        ),
    );
    assert_eq!(status(&finished), 204, "{finished}");
    let after = request(
        addr,
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            &token,
            r#"{"model":"claude-x","messages":[{"role":"user","content":"normal turn"}],"stream":false}"#,
            &headers,
        ),
    );
    assert_eq!(status(&after), 200, "{after}");
    let requests = upstream.requests();
    let final_body: serde_json::Value =
        serde_json::from_str(captured_body(requests.last().unwrap())).unwrap();
    let input = final_body["input"].to_string();
    assert!(input.contains("opaque-summary"), "{input}");
    assert!(input.contains("normal turn"), "{input}");
    assert!(!input.contains("CRITICAL:"), "{input}");
    assert!(!input.contains("rs_canonical"), "{input}");
}

#[test]
fn unfinished_provider_compaction_preserves_real_turns_even_after_failure() {
    for compact_reply in [
        compact_success_response(),
        raw_response(503, "Service Unavailable", "{}"),
    ] {
        let upstream = FakeResponses::start_with_responses(vec![
            Some(canonical_compaction_reply()),
            Some(compact_reply),
            None,
            None,
        ]);
        let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
        let addr = bridge.socket_addr();
        let token = bridge.bearer_token().to_owned();
        let headers = [("X-Claude-Code-Session-Id", "session-unfinished-compact")];
        let first = request(
            addr,
            &authorized_with_headers("POST", "/v1/messages", &token, PROBE_BODY, &headers),
        );
        assert_eq!(status(&first), 200, "{first}");
        let compact = request(
            addr,
            &authorized(
                "POST",
                "/_clud/context/compact",
                &token,
                r#"{"hook_event_name":"PreCompact","trigger":"manual","session_id":"session-unfinished-compact"}"#,
            ),
        );
        assert_eq!(status(&compact), 204, "{compact}");
        for text in ["real user turn", "later user turn"] {
            let body = serde_json::json!({"model":"claude-x","messages":[{"role":"user","content":text}],"stream":false}).to_string();
            let reply = request(
                addr,
                &authorized_with_headers("POST", "/v1/messages", &token, &body, &headers),
            );
            assert_eq!(status(&reply), 200, "{reply}");
        }
        let requests = upstream.requests();
        let last = requests.last().unwrap();
        assert!(last.contains("real user turn"), "{last}");
        assert!(last.contains("later user turn"), "{last}");
    }
}

#[test]
fn authenticated_lifecycle_hook_payloads_compact_and_clear_the_bridge_session() {
    let upstream = FakeResponses::start_with_responses(vec![
        None,
        Some(compact_success_response()),
        None,
        None,
    ]);
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();
    let first = request(
        addr,
        &authorized("POST", "/v1/messages", &token, PROBE_BODY),
    );
    assert_eq!(status(&first), 200, "{first}");

    let mismatched = request(
        addr,
        &authorized(
            "POST",
            "/_clud/context/compact",
            &token,
            r#"{"hook_event_name":"SessionStart","source":"clear"}"#,
        ),
    );
    assert_eq!(status(&mismatched), 400, "{mismatched}");

    let compact = request(
        addr,
        &authorized(
            "POST",
            "/_clud/context/compact",
            &token,
            r#"{"hook_event_name":"PreCompact","trigger":"manual"}"#,
        ),
    );
    assert_eq!(status(&compact), 204, "{compact}");
    let compact_requests = upstream.requests();
    assert_eq!(
        compact_requests
            .iter()
            .filter(|request| request.starts_with("POST /v1/responses/compact HTTP/1.1"))
            .count(),
        1,
        "{compact_requests:#?}"
    );

    let wrong = request(
        addr,
        &authorized("POST", "/_clud/context/clear", "wrong", ""),
    );
    assert_eq!(status(&wrong), 401, "{wrong}");
    let clear = request(
        addr,
        &authorized(
            "POST",
            "/_clud/context/clear",
            &token,
            r#"{"hook_event_name":"SessionStart","source":"clear"}"#,
        ),
    );
    assert_eq!(status(&clear), 204, "{clear}");
    let fresh = request(
        addr,
        &authorized(
            "POST",
            "/v1/messages",
            &token,
            r#"{"model":"claude-x","messages":[{"role":"user","content":"fresh"}],"stream":false}"#,
        ),
    );
    assert_eq!(status(&fresh), 200, "{fresh}");
    let requests = upstream.requests();
    let post_clear = requests
        .iter()
        .filter(|request| request.starts_with("POST /v1/responses HTTP/1.1"))
        .nth(1)
        .expect("post-clear inference request");
    let post_clear_body = post_clear
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .expect("upstream request has an HTTP body");
    let fresh_input = regex::Regex::new(r#""text"\s*:\s*"fresh""#).unwrap();
    let stale_input = regex::Regex::new(r#""text"\s*:\s*"hi""#).unwrap();
    assert!(fresh_input.is_match(post_clear_body), "{post_clear}");
    assert!(
        !stale_input.is_match(post_clear_body),
        "stale pre-clear input leaked: {post_clear}"
    );
}

#[test]
fn automatic_compaction_fallback_resets_rehydrated_tool_history() {
    let upstream = FakeResponses::start_with_responses(vec![
        Some(parallel_function_call_response(3)),
        None,
        None,
    ]);
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();
    let headers = [("X-Claude-Code-Session-Id", "session-auto-compact")];
    let first = request(
        addr,
        &authorized_with_headers("POST", "/v1/messages", &token, PROBE_STREAM_BODY, &headers),
    );
    assert_eq!(status(&first), 200, "{first}");

    let compact = request(
        addr,
        &authorized(
            "POST",
            "/_clud/context/compact",
            &token,
            r#"{"hook_event_name":"PreCompact","trigger":"auto","session_id":"session-auto-compact"}"#,
        ),
    );
    assert_eq!(status(&compact), 204, "{compact}");
    assert!(
        !upstream
            .requests()
            .iter()
            .any(|request| request.starts_with("POST /v1/responses/compact HTTP/1.1")),
        "an incomplete continuation must be discarded locally, not sent upstream"
    );

    let mut replay: serde_json::Value =
        serde_json::from_str(&split_parallel_result_body(3, true)).unwrap();
    replay["messages"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"role": "user", "content": "compact this context"}));
    let replay = replay.to_string();
    let compaction_inference = request(
        addr,
        &authorized_with_headers("POST", "/v1/messages", &token, &replay, &headers),
    );
    assert_eq!(status(&compaction_inference), 200, "{compaction_inference}");

    let finished = request(
        addr,
        &authorized(
            "POST",
            "/_clud/context/compact-finished",
            &token,
            r#"{"hook_event_name":"SessionStart","source":"compact","session_id":"session-auto-compact"}"#,
        ),
    );
    assert_eq!(status(&finished), 204, "{finished}");

    let compacted_turn = request(
        addr,
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            &token,
            r#"{"model":"claude-x","messages":[{"role":"user","content":"COMPACTED SUMMARY"},{"role":"user","content":"after compact"}],"stream":false}"#,
            &headers,
        ),
    );
    assert_eq!(status(&compacted_turn), 200, "{compacted_turn}");
    let requests = upstream.requests();
    let compaction_request = requests
        .iter()
        .filter(|request| request.starts_with("POST /v1/responses HTTP/1.1"))
        .nth(1)
        .expect("Claude compaction inference");
    assert!(
        compaction_request.contains("call_0"),
        "{compaction_request}"
    );
    assert!(
        compaction_request.contains("result-0"),
        "{compaction_request}"
    );
    let fresh_request = requests
        .iter()
        .filter(|request| request.starts_with("POST /v1/responses HTTP/1.1"))
        .nth(2)
        .expect("post-compaction inference");
    assert!(
        fresh_request.contains("COMPACTED SUMMARY"),
        "{fresh_request}"
    );
    assert!(
        !fresh_request.contains("call_0"),
        "the post-compaction reset must not retain the old tool replay: {fresh_request}"
    );
}

#[test]
fn automatic_compaction_fallback_handles_unavailable_endpoint() {
    let upstream =
        FakeResponses::start_with_responses(vec![None, Some(not_found_response()), None, None]);
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();
    let headers = [("X-Claude-Code-Session-Id", "session-compact-404")];
    let first = request(
        addr,
        &authorized_with_headers("POST", "/v1/messages", &token, PROBE_BODY, &headers),
    );
    assert_eq!(status(&first), 200, "{first}");

    let compact = request(
        addr,
        &authorized(
            "POST",
            "/_clud/context/compact",
            &token,
            r#"{"hook_event_name":"PreCompact","trigger":"auto","session_id":"session-compact-404"}"#,
        ),
    );
    assert_eq!(status(&compact), 204, "{compact}");

    let compaction_inference = request(
        addr,
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            &token,
            r#"{"model":"claude-x","messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"bridged reply"},{"role":"user","content":"compact this context"}],"stream":false}"#,
            &headers,
        ),
    );
    assert_eq!(status(&compaction_inference), 200, "{compaction_inference}");
    let finished = request(
        addr,
        &authorized(
            "POST",
            "/_clud/context/compact-finished",
            &token,
            r#"{"hook_event_name":"SessionStart","source":"compact","session_id":"session-compact-404"}"#,
        ),
    );
    assert_eq!(status(&finished), 204, "{finished}");
    let after = request(
        addr,
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            &token,
            r#"{"model":"claude-x","messages":[{"role":"user","content":"SUMMARY AFTER 404"}],"stream":false}"#,
            &headers,
        ),
    );
    assert_eq!(status(&after), 200, "{after}");
    let requests = upstream.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.starts_with("POST /v1/responses/compact HTTP/1.1"))
            .count(),
        1
    );
    let final_request = requests.last().expect("post-compaction inference");
    assert!(
        final_request.contains("SUMMARY AFTER 404"),
        "{final_request}"
    );
    assert!(!final_request.contains("bridged reply"), "{final_request}");
}

#[test]
fn automatic_compaction_fallback_clears_outstanding_tool_batch_immediately() {
    let upstream =
        FakeResponses::start_with_responses(vec![Some(parallel_function_call_response(3)), None]);
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let headers = [("X-Claude-Code-Session-Id", "session-invalid-compact")];
    let first = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_STREAM_BODY,
            &headers,
        ),
    );
    assert_eq!(status(&first), 200, "{first}");
    let compact = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/_clud/context/compact",
            bridge.bearer_token(),
            r#"{"hook_event_name":"PreCompact","trigger":"auto","session_id":"session-invalid-compact"}"#,
        ),
    );
    assert_eq!(status(&compact), 204, "{compact}");
    let summary = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_BODY,
            &headers,
        ),
    );
    assert_eq!(status(&summary), 200, "{summary}");
    let requests = upstream.requests();
    assert_eq!(requests.len(), 2, "invalid history must not reach compact");
    assert!(!requests[1].contains("call_0"), "{}", requests[1]);
}

fn canonical_compaction_reply() -> Vec<u8> {
    let output = serde_json::json!([
        {"type":"reasoning","id":"rs_canonical","encrypted_content":"opaque-reasoning","summary":[]},
        {"type":"message","id":"msg_canonical","role":"assistant","content":[{"type":"output_text","text":"bridged reply","annotations":[]}]}
    ]);
    let events = output.as_array().unwrap().iter().enumerate().map(|(index, item)| {
        let event = serde_json::json!({"type":"response.output_item.done","output_index":index,"item":item});
        format!("event: response.output_item.done\ndata: {event}\n\n")
    }).collect::<String>();
    let events = format!("{events}event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{}}}}\n\n");
    response_with_events(&events)
}

#[test]
fn automatic_compaction_fallback_preserves_canonical_prefix_after_503() {
    let upstream = FakeResponses::start_with_responses(vec![
        Some(canonical_compaction_reply()),
        // #3591 classifies 503 as Transient, so `compact()` retries up to its
        // clamped 3-attempt cap before falling back to harness compaction.
        Some(raw_response(503, "Service Unavailable", "{}")),
        Some(raw_response(503, "Service Unavailable", "{}")),
        Some(raw_response(503, "Service Unavailable", "{}")),
        None,
        None,
    ]);
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();
    let headers = [("X-Claude-Code-Session-Id", "session-compact-503")];
    let first = request(
        addr,
        &authorized_with_headers("POST", "/v1/messages", &token, PROBE_BODY, &headers),
    );
    assert_eq!(status(&first), 200, "{first}");

    let compact = request(
        addr,
        &authorized(
            "POST",
            "/_clud/context/compact",
            &token,
            r#"{"hook_event_name":"PreCompact","trigger":"auto","session_id":"session-compact-503"}"#,
        ),
    );
    assert_eq!(status(&compact), 204, "{compact}");

    let compaction_inference = request(
        addr,
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            &token,
            r#"{"model":"claude-x","messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"bridged reply"},{"role":"user","content":"compact this context"}],"stream":false}"#,
            &headers,
        ),
    );
    assert_eq!(status(&compaction_inference), 200, "{compaction_inference}");
    let finished = request(
        addr,
        &authorized(
            "POST",
            "/_clud/context/compact-finished",
            &token,
            r#"{"hook_event_name":"SessionStart","source":"compact","session_id":"session-compact-503"}"#,
        ),
    );
    assert_eq!(status(&finished), 204, "{finished}");
    let after = request(
        addr,
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            &token,
            r#"{"model":"claude-x","messages":[{"role":"user","content":"SUMMARY AFTER 503"}],"stream":false}"#,
            &headers,
        ),
    );
    assert_eq!(status(&after), 200, "{after}");
    let requests = upstream.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.starts_with("POST /v1/responses/compact HTTP/1.1"))
            .count(),
        3
    );
    let compact_body: serde_json::Value =
        serde_json::from_str(captured_body(&requests[1])).unwrap();
    let summarize_body: serde_json::Value =
        serde_json::from_str(captured_body(&requests[4])).unwrap();
    let prefix = compact_body["input"].as_array().unwrap();
    assert!(prefix.iter().any(|item| item["id"] == "rs_canonical"));
    assert!(
        summarize_body["input"]
            .as_array()
            .unwrap()
            .starts_with(prefix),
        "summarize must preserve the canonical prefix: {summarize_body}"
    );
    let final_request = requests.last().expect("post-compaction inference");
    assert!(
        final_request.contains("SUMMARY AFTER 503"),
        "{final_request}"
    );
    assert!(!final_request.contains("bridged reply"), "{final_request}");
}

#[test]
fn automatic_compaction_fallback_resets_an_initially_empty_history() {
    let upstream = FakeResponses::start_with_responses(vec![None, None]);
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();
    let headers = [("X-Claude-Code-Session-Id", "session-empty-compact")];

    let compact = request(
        addr,
        &authorized(
            "POST",
            "/_clud/context/compact",
            &token,
            r#"{"hook_event_name":"PreCompact","trigger":"auto","session_id":"session-empty-compact"}"#,
        ),
    );
    assert_eq!(status(&compact), 204, "{compact}");
    let compaction_inference = request(
        addr,
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            &token,
            r#"{"model":"claude-x","messages":[{"role":"user","content":"FULL PRECOMPACTION HISTORY"},{"role":"user","content":"compact this context"}],"stream":false}"#,
            &headers,
        ),
    );
    assert_eq!(status(&compaction_inference), 200, "{compaction_inference}");
    let finished = request(
        addr,
        &authorized(
            "POST",
            "/_clud/context/compact-finished",
            &token,
            r#"{"hook_event_name":"SessionStart","source":"compact","session_id":"session-empty-compact"}"#,
        ),
    );
    assert_eq!(status(&finished), 204, "{finished}");
    let after = request(
        addr,
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            &token,
            r#"{"model":"claude-x","messages":[{"role":"user","content":"SUMMARY FROM EMPTY"}],"stream":false}"#,
            &headers,
        ),
    );
    assert_eq!(status(&after), 200, "{after}");
    let final_request = upstream
        .requests()
        .pop()
        .expect("post-compaction inference");
    assert!(
        final_request.contains("SUMMARY FROM EMPTY"),
        "{final_request}"
    );
    assert!(
        !final_request.contains("FULL PRECOMPACTION HISTORY"),
        "{final_request}"
    );
}

#[test]
/// Admission/concurrency behaviour moved to its own tests when queueing
/// replaced immediate rejection; this one owns the size and time bounds.
fn enforces_body_header_and_timeout_bounds() {
    let config = BridgeConfig {
        max_body_bytes: 64,
        max_header_bytes: 256,
        header_timeout: Duration::from_millis(100),
        max_concurrency: 1,
        ..BridgeConfig::default()
    };
    let bridge = BridgeHandle::start(config).unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();

    let oversized_body = request(
        addr,
        &format!(
            "POST /v1/messages HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 65\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(status(&oversized_body), 413);

    let large_header = "x".repeat(300);
    let oversized_header = request(
        addr,
        &format!("GET / HTTP/1.1\r\nX-Large: {large_header}\r\n\r\n"),
    );
    assert_eq!(status(&oversized_header), 431);

    let mut slow = TcpStream::connect(addr).unwrap();
    slow.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    slow.write_all(b"GET / HTTP/1.1\r\nHost: local").unwrap();
    thread::sleep(Duration::from_millis(175));
    let mut timeout_response = String::new();
    slow.read_to_string(&mut timeout_response).unwrap();
    assert_eq!(status(&timeout_response), 408);

    let (admitted_tx, admitted_rx) = std::sync::mpsc::sync_channel(1);
    let bridge = BridgeHandle::start(
        BridgeConfig {
            header_timeout: Duration::from_millis(150),
            ..BridgeConfig::default()
        }
        .with_admission_notifier(admitted_tx),
    )
    .unwrap();
    let mut dripping = TcpStream::connect(bridge.socket_addr()).unwrap();
    dripping
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    dripping.write_all(b"G").unwrap();
    admitted_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("slow-drip request worker admission signal");
    let mut drip_writer = dripping.try_clone().unwrap();
    let (drip_started_tx, drip_started_rx) = std::sync::mpsc::sync_channel(1);
    let writer = thread::spawn(move || {
        for (index, byte) in b"ET / HTTP/1.1\r\nHost: slow-drip"
            .iter()
            .cycle()
            .take(60)
            .enumerate()
        {
            if drip_writer.write_all(&[*byte]).is_err() {
                break;
            }
            if index == 0 {
                let _ = drip_started_tx.send(());
            }
            thread::sleep(Duration::from_millis(50));
        }
    });
    drip_started_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("slow-drip writer start signal");
    let started = Instant::now();
    let mut absolute_timeout_response = String::new();
    let read_result = dripping.read_to_string(&mut absolute_timeout_response);
    if let Err(error) = read_result {
        assert!(matches!(
            error.kind(),
            io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset
        ));
    }
    if !absolute_timeout_response.is_empty() {
        assert_eq!(status(&absolute_timeout_response), 408);
    }
    assert!(started.elapsed() < Duration::from_secs(2));
    drop(dripping);
    writer.join().unwrap();
}

#[test]
fn shutdown_and_drop_are_idempotent_and_close_the_listener() {
    let (admitted_tx, admitted_rx) = std::sync::mpsc::sync_channel(1);
    let mut bridge = BridgeHandle::start(
        BridgeConfig {
            header_timeout: Duration::from_secs(10),
            max_concurrency: 1,
            ..BridgeConfig::default()
        }
        .with_admission_notifier(admitted_tx),
    )
    .unwrap();
    let addr = bridge.socket_addr();
    let mut slow_drip = TcpStream::connect(addr).unwrap();
    slow_drip
        .write_all(b"GET / HTTP/1.1\r\nHost: local")
        .unwrap();
    admitted_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("request worker admission signal");
    assert_eq!(bridge.active_requests(), 1);
    let shutdown_started = Instant::now();
    bridge.shutdown().unwrap();
    assert!(shutdown_started.elapsed() < Duration::from_secs(5));
    bridge.shutdown().unwrap();

    // A queued upstream request waiting on a saturated upstream slot must
    // also be torn down cleanly without writing an HTTP reply on shutdown.
    let upstream = FakeResponses::start();
    let (upstream_tx, upstream_rx) = std::sync::mpsc::sync_channel(4);
    let mut saturated = BridgeHandle::start(
        BridgeConfig {
            header_timeout: Duration::from_secs(10),
            max_concurrency: 1,
            ..bridged_config(&upstream)
        }
        .with_request_hold(Duration::from_secs(10))
        .with_admission_notifier(upstream_tx),
    )
    .unwrap();
    let sat_addr = saturated.socket_addr();
    let sat_token = saturated.bearer_token().to_owned();
    let mut occupied = TcpStream::connect(sat_addr).unwrap();
    occupied
        .write_all(authorized("POST", "/v1/messages", &sat_token, PROBE_BODY).as_bytes())
        .unwrap();
    upstream_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("occupied upstream worker admitted");
    let wait_deadline = Instant::now() + Duration::from_secs(5);
    while saturated.active_upstream_requests() == 0 && Instant::now() < wait_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(saturated.active_upstream_requests(), 1);
    let mut queued = TcpStream::connect(sat_addr).unwrap();
    queued
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    queued
        .write_all(authorized("POST", "/v1/messages", &sat_token, PROBE_BODY).as_bytes())
        .unwrap();
    upstream_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("queued upstream connection accepted");
    thread::sleep(Duration::from_millis(50));
    assert_eq!(saturated.active_upstream_requests(), 1);
    let sat_shutdown_started = Instant::now();
    saturated.shutdown().unwrap();
    assert!(sat_shutdown_started.elapsed() < Duration::from_secs(5));
    let mut byte = [0_u8; 1];
    let queued_result = queued.read(&mut byte);
    assert!(
        matches!(queued_result, Ok(0))
            || queued_result.as_ref().is_err_and(|error| {
                matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::NotConnected
                )
            }),
        "listener shutdown must tear down a queued socket: {queued_result:?}"
    );
    drop(occupied);
    saturated.shutdown().unwrap();

    // Probing a released ephemeral port is racy: a test running in
    // parallel can bind it, so the connect succeeds (#1929). Prove drop
    // closes the listener through a socket it had already accepted.
    let mut held = {
        let bridge = BridgeHandle::start(BridgeConfig::default()).unwrap();
        TcpStream::connect(bridge.socket_addr()).unwrap()
    };
    // macOS refuses setsockopt with EINVAL once the peer has already
    // closed the socket; the read below still observes the close.
    let _ = held.set_read_timeout(Some(Duration::from_secs(5)));
    let held_result = held.read(&mut byte);
    assert!(
        matches!(held_result, Ok(0))
            || held_result.as_ref().is_err_and(|error| {
                matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::NotConnected
                )
            }),
        "dropping the bridge must close its sockets: {held_result:?}"
    );
}

#[test]
fn diagnostics_redact_token_base_url_and_test_upstream() {
    let config = BridgeConfig::default().with_test_upstream_url(Some(
        "http://127.0.0.1:45678/private-test-upstream".to_string(),
    ));
    let bridge = BridgeHandle::start(config.clone()).unwrap();
    let rendered_config = format!("{config:?}");
    let rendered_handle = format!("{bridge:?}");
    for secret in [
        bridge.bearer_token(),
        bridge.base_url(),
        "http://127.0.0.1:45678/private-test-upstream",
    ] {
        assert!(!rendered_config.contains(secret));
        assert!(!rendered_handle.contains(secret));
    }
}

#[test]
fn test_upstream_override_requires_debug_and_integration_gate() {
    let value = Some("http://127.0.0.1:45678".to_string());
    assert_eq!(
        resolve_test_upstream_override(true, true, value.clone()),
        value
    );
    assert_eq!(
        resolve_test_upstream_override(false, true, value.clone()),
        None
    );
    assert_eq!(resolve_test_upstream_override(true, false, value), None);
}

#[test]
fn unified_integration_upstreams_are_all_or_nothing_and_explicitly_gated() {
    let urls = || {
        (
            Some("http://127.0.0.1:4100".to_string()),
            Some("http://127.0.0.1:4101".to_string()),
            Some("http://127.0.0.1:4102".to_string()),
            Some("http://127.0.0.1:4103".to_string()),
        )
    };
    let (codex, anthropic, deepseek, openrouter) = urls();
    assert!(resolve_unified_integration_upstreams(
        true,
        codex.clone(),
        anthropic.clone(),
        deepseek.clone(),
        openrouter.clone(),
    )
    .is_some());
    assert!(
        resolve_unified_integration_upstreams(false, codex, anthropic, deepseek, openrouter)
            .is_none()
    );
    let (codex, anthropic, deepseek, _) = urls();
    assert!(
        resolve_unified_integration_upstreams(true, codex, anthropic, deepseek, None).is_none()
    );
    let (_, anthropic, deepseek, openrouter) = urls();
    assert!(
        resolve_unified_integration_upstreams(true, None, anthropic, deepseek, openrouter,)
            .is_none()
    );
    let (codex, anthropic, _deepseek, openrouter) = urls();
    assert!(resolve_unified_integration_upstreams(
        true,
        codex,
        anthropic,
        Some("  ".to_string()),
        openrouter,
    )
    .is_none());
}

/// Split a chunked response into its decoded body. Deliberately strict:
/// a malformed chunk header panics rather than silently returning a short
/// body, so a framing regression fails loudly.
fn decode_chunked_body(response: &str) -> String {
    let (headers, mut rest) = response.split_once("\r\n\r\n").expect("header terminator");
    assert!(
        headers.contains("Transfer-Encoding: chunked"),
        "streamed response must be chunked, got headers: {headers}"
    );
    assert!(
        !headers.contains("Content-Length"),
        "a streamed response cannot carry Content-Length: {headers}"
    );
    let mut body = String::new();
    loop {
        let (size_line, remainder) = rest.split_once("\r\n").expect("chunk size line");
        let size = usize::from_str_radix(size_line.trim(), 16).expect("hex chunk size");
        if size == 0 {
            break;
        }
        let (chunk, remainder) = remainder.split_at(size);
        body.push_str(chunk);
        rest = remainder
            .strip_prefix("\r\n")
            .expect("chunk data must be CRLF terminated");
    }
    body
}

#[test]
fn streamed_responses_are_chunked_and_flushed_frame_by_frame() {
    let frame_hold = Duration::from_millis(120);
    let upstream = FakeResponses::start();
    let bridge =
        BridgeHandle::start(bridged_config(&upstream).with_frame_hold(frame_hold)).unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();

    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .write_all(authorized("POST", "/v1/messages", &token, PROBE_STREAM_BODY).as_bytes())
        .unwrap();

    // Read incrementally and timestamp the first frame against completion.
    // A single buffered write would make these two instants identical.
    let started = Instant::now();
    let mut raw = Vec::new();
    let mut chunk = [0_u8; 512];
    let mut first_frame_at = None;
    loop {
        let count = stream.read(&mut chunk).unwrap();
        if count == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..count]);
        if first_frame_at.is_none()
            && String::from_utf8_lossy(&raw).contains("\"type\":\"message_start\"")
        {
            first_frame_at = Some(started.elapsed());
        }
    }
    let completed_at = started.elapsed();
    let first_frame_at = first_frame_at.expect("message_start frame never arrived");

    let response = String::from_utf8(raw).expect("utf-8 response");
    assert_eq!(status(&response), 200);
    assert!(response.contains("text/event-stream"));

    // The whole point of the phase: usable output well before the end.
    assert!(
        completed_at >= first_frame_at + frame_hold * 2,
        "stream was not progressive: first frame at {first_frame_at:?}, done at {completed_at:?}"
    );

    let body = decode_chunked_body(&response);
    // Translated upstream content, not a canned fixture.
    assert!(body.contains(r#""text":"bridged "#));
    assert!(body.contains("event: content_block_stop"));
    assert!(body.starts_with("event: message_start\ndata:"));
    assert!(body.ends_with("\n\n"));
    assert!(body.contains("event: message_stop"));
}

/// An upstream that answers with `reply` (if any) and then holds the socket
/// open without saying anything more, so a read from it can only end in a
/// timeout rather than an EOF.
///
/// #1263 needs exactly that shape: a *quiet* peer, which is what a stalled
/// provider looks like from the bridge. `FakeResponses` cannot express it --
/// it always writes a complete reply and shuts the socket down, which reads
/// as a clean end of stream. The sockets stay alive in the returned vector
/// for as long as the caller holds it.
fn quiet_upstream(reply: Option<&'static str>) -> (String, JoinHandle<Vec<TcpStream>>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let handle = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut held = Vec::new();
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    let mut request = [0_u8; 8192];
                    let _ = stream.read(&mut request);
                    if let Some(reply) = reply {
                        let _ = stream.write_all(reply.as_bytes());
                        let _ = stream.flush();
                    }
                    held.push(stream);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        held
    });
    (url, handle)
}

/// #1263: a hung upstream is not a broken one. The proxy answered *every*
/// transport failure with 502 `api_error`, which tells the harness "this
/// route is dead" rather than "retry me" -- while the 504 `timeout_error`
/// mapping already existed for every other timeout the bridge raises
/// (`codex_pipeline`). Nothing has been written at this point, so the
/// status is still ours to choose (DD-029).
#[test]
fn a_hung_upstream_answers_504_not_502() {
    let (url, upstream) = quiet_upstream(None);
    let config = BridgeConfig {
        stream_idle_timeout: Duration::from_millis(200),
        ..BridgeConfig::default()
    }
    .with_unified_gateway(
        UnifiedGatewayConfig::new(Some("deepseek-test-secret".to_string()), true)
            .with_upstreams(url.clone(), url),
    );
    let mut bridge = BridgeHandle::start(config).unwrap();

    let response = request(
        bridge.socket_addr(),
        &unified_message_request(
            &bridge,
            "claude-opus-4-1",
            "hung-upstream",
            "native-claude-oauth-canary",
        ),
    );

    assert_eq!(status(&response), 504, "{response}");
    assert!(
        response.contains(r#""type":"timeout_error""#),
        "a timeout must read as retryable, not as a dead route: {response}"
    );
    assert!(
        !response.contains("gateway upstream unavailable"),
        "a quiet socket is not an unavailable gateway: {response}"
    );
    bridge.shutdown().unwrap();
    drop(upstream.join().unwrap());
}

/// #1263 / DD-029: once the first frame is committed the status is spent,
/// so a mid-stream failure can only be reported in-band. This arm used to
/// write the terminating chunk and close, which on the wire is
/// byte-identical to a stream that ended because the model finished -- a
/// client still waiting on its `message_stop` saw a truncated turn with no
/// reason attached, and nothing anywhere said the upstream had gone quiet.
#[test]
fn a_stalled_upstream_stream_reports_an_in_band_error() {
    let (url, upstream) = quiet_upstream(Some(concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/event-stream\r\n",
        "Content-Length: 1000000\r\n",
        "Connection: close\r\n\r\n",
        "event: message_start\ndata: {\"type\":\"message_start\"}\n\n",
    )));
    let config = BridgeConfig {
        stream_idle_timeout: Duration::from_millis(200),
        ..BridgeConfig::default()
    }
    .with_unified_gateway(
        UnifiedGatewayConfig::new(Some("deepseek-test-secret".to_string()), true)
            .with_upstreams(url.clone(), url),
    );
    let mut bridge = BridgeHandle::start(config).unwrap();

    let response = request(
        bridge.socket_addr(),
        &unified_message_request(
            &bridge,
            "claude-opus-4-1",
            "stalled-stream",
            "native-claude-oauth-canary",
        ),
    );

    assert_eq!(status(&response), 200, "{response}");
    assert!(
        response.contains("event: error"),
        "a stalled stream must not look like a clean end: {response}"
    );
    assert!(
        response.contains(r#""type":"timeout_error""#),
        "the in-band frame must say the request stalled: {response}"
    );
    assert!(response.contains("model request stalled"), "{response}");
    bridge.shutdown().unwrap();
    drop(upstream.join().unwrap());
}

/// #1263: the hop's budget is *idle*, not total -- which is what
/// `DEFAULT_STREAM_IDLE_TIMEOUT`'s doc comment always claimed and what the
/// code did not do. A stream that keeps producing frames is healthy however
/// long it runs (a model that thinks for minutes emits deltas the whole
/// time), so a long turn must not be cut off for the crime of outlasting
/// the timeout. Under `Request::timeout()` -- a whole-request deadline that
/// *overrides* `timeout_read()` -- this exact upstream was truncated
/// mid-turn, and the truncation was invisible.
///
/// The margin is deliberately lopsided: the turn outlasts the budget by a
/// factor of two, while every *gap* sits 30x inside it. A test of "idle,
/// not total" fails when a gap exceeds the budget, so the gap is what needs
/// the headroom on a shared runner -- see the loop below.
#[test]
fn a_long_but_continuously_streaming_turn_is_not_cut_off() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let upstream = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut held = Vec::new();
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    // Nagle off. The drip below is a long run of small
                    // writes, which is exactly the shape Nagle coalesces:
                    // with an unacknowledged segment in flight it holds the
                    // next one until the ACK lands, and against a delayed
                    // ACK that is a ~200ms stall on macOS. The bridge is
                    // reading this with an idle budget, so the kernel's
                    // batching would be indistinguishable from the upstream
                    // going quiet -- the test would fail on the runner's
                    // TCP settings rather than on the behaviour under test.
                    stream.set_nodelay(true).unwrap();
                    let mut request = [0_u8; 8192];
                    let _ = stream.read(&mut request);
                    let frames = (0..60)
                        .map(|index| {
                            format!(
                                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"tick{index}\"}}}}\n\n"
                            )
                        })
                        .collect::<Vec<_>>();
                    let length: usize = frames.iter().map(String::len).sum();
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.flush();
                    // One frame every 100ms against an *absolute* schedule,
                    // so the gaps cannot drift: each gap sits 30x inside the
                    // 3s idle budget while the turn as a whole runs twice as
                    // long as it. The first shape of this test paired 80ms
                    // frames with a 200ms budget -- only 120ms of slack --
                    // and failed on a loaded macOS runner, where the bridge
                    // logged "upstream stream stalled after 120 bytes:
                    // timed out reading response" (#1264's CI). The property
                    // under test is "idle, not total", so the *gap* margin is
                    // the one that has to be wide; jitter can only make the
                    // total-duration side more true, never less.
                    let started = Instant::now();
                    for (index, frame) in frames.iter().enumerate() {
                        let target = started + Duration::from_millis(100 * (index as u64 + 1));
                        if let Some(wait) = target.checked_duration_since(Instant::now()) {
                            thread::sleep(wait);
                        }
                        let _ = stream.write_all(frame.as_bytes());
                        let _ = stream.flush();
                    }
                    held.push(stream);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        held
    });
    let config = BridgeConfig {
        stream_idle_timeout: Duration::from_secs(3),
        ..BridgeConfig::default()
    }
    .with_unified_gateway(
        UnifiedGatewayConfig::new(Some("deepseek-test-secret".to_string()), true)
            .with_upstreams(url.clone(), url),
    );
    let mut bridge = BridgeHandle::start(config).unwrap();

    let response = request(
        bridge.socket_addr(),
        &unified_message_request(
            &bridge,
            "claude-opus-4-1",
            "long-stream",
            "native-claude-oauth-canary",
        ),
    );

    assert_eq!(status(&response), 200, "{response}");
    assert!(
        response.contains("tick59"),
        "a continuously streaming turn must not be cut off at the idle budget: {response}"
    );
    assert!(
        !response.contains("event: error"),
        "a healthy long stream must not be reported as stalled: {response}"
    );
    bridge.shutdown().unwrap();
    drop(upstream.join().unwrap());
}

/// The SSE a compat upstream sends for one `Bash` tool call whose
/// arguments arrive as several `input_json_delta` fragments (#1532). The
/// command carries a multi-byte character so a byte-level split can land
/// inside it.
fn fragmented_tool_use_sse() -> (String, &'static str) {
    let full_input = r#"{"command":"echo héllo && ls -la","description":"list files"}"#;
    let fragments = [
        "",
        r#"{"comm"#,
        r#"and":"echo h"#,
        "é",
        r#"llo && ls -la","desc"#,
        r#"ription":"list files"}"#,
    ];
    let mut sse = String::from(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"m\",\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\n\
         event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_01\",\"name\":\"Bash\",\"input\":{}}}\n\n",
    );
    for fragment in fragments {
        let data = serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": fragment},
        });
        sse.push_str(&format!("event: content_block_delta\ndata: {data}\n\n"));
    }
    sse.push_str(
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
         event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":9}}\n\n\
         event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    );
    (sse, full_input)
}

/// An upstream that answers every request with `body`, written in
/// `piece`-byte writes with a pause between them, so the bridge's reads
/// land mid-frame, mid-JSON and mid-UTF-8.
fn dribbling_sse_upstream(
    body: String,
    piece: usize,
    connections: usize,
) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        for _ in 0..connections {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_nodelay(true).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            let mut request = [0_u8; 16384];
            let _ = stream.read(&mut request);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            for segment in body.as_bytes().chunks(piece) {
                stream.write_all(segment).unwrap();
                stream.flush().unwrap();
                thread::sleep(Duration::from_millis(2));
            }
            let _ = stream.shutdown(Shutdown::Write);
        }
    });
    (url, handle)
}

/// Byte-level chunked decode: the relayed chunks may split a UTF-8
/// sequence, so the response cannot be read as a `String` first.
fn decode_chunked_bytes(raw: &[u8]) -> Vec<u8> {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("header terminator");
    let headers = String::from_utf8_lossy(&raw[..split]);
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    assert!(headers.contains("Transfer-Encoding: chunked"), "{headers}");
    let mut rest = &raw[split + 4..];
    let mut body = Vec::new();
    loop {
        let line_end = rest
            .windows(2)
            .position(|window| window == b"\r\n")
            .expect("chunk size line");
        let size =
            usize::from_str_radix(std::str::from_utf8(&rest[..line_end]).unwrap().trim(), 16)
                .expect("hex chunk size");
        rest = &rest[line_end + 2..];
        if size == 0 {
            return body;
        }
        body.extend_from_slice(&rest[..size]);
        assert_eq!(
            &rest[size..size + 2],
            b"\r\n",
            "chunk must be CRLF terminated"
        );
        rest = &rest[size + 2..];
    }
}

/// What a client rebuilds from the stream: the concatenated
/// `partial_json` of every `input_json_delta` for block 0.
fn reassembled_tool_input(sse: &str) -> String {
    sse.split("\n\n")
        .filter_map(|frame| frame.lines().find_map(|line| line.strip_prefix("data: ")))
        .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
        .filter(|event| event["delta"]["type"] == "input_json_delta")
        .map(|event| event["delta"]["partial_json"].as_str().unwrap().to_string())
        .collect()
}

/// #1532: a streamed `tool_use` whose arguments arrive as fragmented
/// `input_json_delta` frames -- delivered in 1-, 5- and 7-byte writes, so
/// every frame, JSON string and multi-byte character straddles a read
/// boundary -- reaches the client byte-for-byte on the OpenRouter,
/// DeepSeek and Kimi compat routes. The relay forwards response bytes
/// verbatim and never re-frames SSE, so an empty tool call seen on a
/// compat route did not originate in the bridge.
#[test]
fn compat_routes_relay_fragmented_tool_use_input_intact() {
    let (sse, full_input) = fragmented_tool_use_sse();
    assert_eq!(reassembled_tool_input(&sse), full_input, "fixture sanity");
    for piece in [1_usize, 5, 7] {
        for route in ["openrouter", "deepseek", "kimi"] {
            let (url, upstream) = dribbling_sse_upstream(sse.clone(), piece, 1);
            let unused = FakeResponses::start();
            let (gateway, model) = match route {
                "openrouter" => (
                    UnifiedGatewayConfig::new(None, false)
                        .with_openrouter(Some("openrouter-key".to_string()))
                        .with_upstreams(unused.base_url.clone(), String::new())
                        .with_openrouter_upstream(url),
                    "clud-claude-openrouter-sonnet",
                ),
                "deepseek" => (
                    UnifiedGatewayConfig::new(Some("deepseek-key".to_string()), false)
                        .with_upstreams(unused.base_url.clone(), url),
                    "clud-claude-deepseek-flash",
                ),
                _ => (
                    UnifiedGatewayConfig::new(Some("deepseek-key".to_string()), false)
                        .with_upstreams(unused.base_url.clone(), unused.base_url.clone())
                        .with_route_upstream(ModelProvider::Kimi, url)
                        .with_route(ModelProvider::Kimi, Some("kimi-key".to_string())),
                    "clud-claude-kimi-k3",
                ),
            };
            let mut bridge =
                BridgeHandle::start(BridgeConfig::default().with_unified_gateway(gateway)).unwrap();
            let mut client = TcpStream::connect(bridge.socket_addr()).unwrap();
            client.set_read_timeout(Some(CLIENT_READ_TIMEOUT)).unwrap();
            client
                .write_all(
                    unified_message_request(&bridge, model, "tool-session", "native-oauth")
                        .as_bytes(),
                )
                .unwrap();
            client.shutdown(Shutdown::Write).unwrap();
            let mut raw = Vec::new();
            client.read_to_end(&mut raw).unwrap();
            let body = decode_chunked_bytes(&raw);
            assert_eq!(
                body,
                sse.as_bytes(),
                "{route} ({piece}-byte upstream writes): relayed SSE must be byte-identical"
            );
            let relayed = String::from_utf8(body).unwrap();
            assert_eq!(
                reassembled_tool_input(&relayed),
                full_input,
                "{route} ({piece}-byte upstream writes): tool_use input lost"
            );
            assert!(
                unused.requests().is_empty(),
                "{route}: the turn must stay on its own route"
            );
            bridge.shutdown().unwrap();
            upstream.join().unwrap();
        }
    }
}

#[test]
fn first_frame_timeout_returns_a_pre_commit_gateway_error() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let upstream_url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = thread::spawn(move || {
        for _ in 0..4 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            thread::sleep(Duration::from_millis(80));
        }
    });
    let bridge = BridgeHandle::start(
        BridgeConfig {
            first_frame_timeout: Duration::from_millis(20),
            ..BridgeConfig::default()
        }
        .with_test_upstream_url(Some(upstream_url)),
    )
    .unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );

    assert_eq!(status(&response), 504);
    assert!(!response.contains("text/event-stream"));
    upstream.join().unwrap();
}

#[test]
fn header_body_and_stream_timeouts_are_independent() {
    // Header budget is short; body budget is long. A client that sends its
    // headers promptly and its body slowly must succeed -- under the single
    // whole-connection deadline this replaced, it returned 408.
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(BridgeConfig {
        header_timeout: Duration::from_millis(300),
        body_timeout: Duration::from_secs(5),
        ..bridged_config(&upstream)
    })
    .unwrap();
    let token = bridge.bearer_token().to_owned();
    let body = PROBE_BODY;

    let mut stream = TcpStream::connect(bridge.socket_addr()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .write_all(
            format!(
                "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .unwrap();
    stream.flush().unwrap();

    // Longer than the header budget, comfortably inside the body budget.
    thread::sleep(Duration::from_millis(600));
    stream.write_all(body.as_bytes()).unwrap();
    stream.flush().unwrap();

    let mut raw = Vec::new();
    let mut chunk = [0_u8; 512];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => raw.extend_from_slice(&chunk[..count]),
            Err(error) => panic!("read failed after {} bytes: {error}", raw.len()),
        }
    }
    let response = String::from_utf8_lossy(&raw).into_owned();
    assert_eq!(
        status(&response),
        200,
        "slow body must not be charged the header budget: {response}"
    );
    assert!(response.contains("bridged reply"));
}

/// Regression guard: a body split across many segments must be reassembled.
/// Accepted sockets inherit the listener's non-blocking mode on Windows,
/// which made every read that outran the client's next segment look like a
/// timeout and answered 408. Real Claude requests carrying a transcript or
/// an image always span segments, so this is the shape that matters.
#[test]
fn bodies_split_across_segments_are_reassembled() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let token = bridge.bearer_token().to_owned();
    let filler = "x".repeat(4096);
    let body = format!(
        r#"{{"model":"claude-x","messages":[{{"role":"user","content":"hi"}}],"stream":false,"note":"{filler}"}}"#
    );

    let mut stream = TcpStream::connect(bridge.socket_addr()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .write_all(
            format!(
                "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .unwrap();
    stream.flush().unwrap();

    for segment in body.as_bytes().chunks(512) {
        thread::sleep(Duration::from_millis(20));
        stream.write_all(segment).unwrap();
        stream.flush().unwrap();
    }

    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert_eq!(
        status(&response),
        200,
        "segmented body must not read as a timeout: {response}"
    );
    assert!(response.contains("bridged reply"));
}

/// Justifies `DEFAULT_MAX_BODY_BYTES`.
///
/// This is a *constructed* representative request, not captured production
/// traffic -- stated plainly because the distinction matters. It is built
/// from the parts a real Claude Code turn always carries: a system prompt,
/// a set of tool definitions with JSON Schemas, a multi-turn transcript,
/// and one screenshot. The screenshot alone is what breaks the fixture-era
/// cap: base64 inflates bytes by 4/3, so even a modest image clears 1 MiB
/// before any text is counted.
#[test]
fn a_representative_request_fits_the_body_cap() {
    let system = "You are Claude Code. ".repeat(500);
    let tools: Vec<serde_json::Value> = (0..15)
        .map(|index| {
            serde_json::json!({
                "name": format!("tool_{index}"),
                "description": "A tool with a realistic schema. ".repeat(20),
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "x".repeat(200)},
                        "content": {"type": "string", "description": "y".repeat(200)},
                    },
                    "required": ["path"],
                },
            })
        })
        .collect();
    let mut messages: Vec<serde_json::Value> = (0..20)
        .map(|index| {
            serde_json::json!({
                "role": if index % 2 == 0 { "user" } else { "assistant" },
                "content": format!("turn {index}: {}", "transcript text ".repeat(120)),
            })
        })
        .collect();
    // One 1-megapixel screenshot. 3 bytes per pixel, then base64's 4/3.
    let screenshot = "A".repeat(1024 * 1024 * 3 / 3 * 4);
    messages.push(serde_json::json!({
        "role": "user",
        "content": [{
            "type": "image",
            "source": {"type": "base64", "media_type": "image/png", "data": screenshot},
        }],
    }));
    let request = serde_json::json!({
        "model": "claude-sonnet-5",
        "max_tokens": 8192,
        "system": system,
        "tools": tools,
        "messages": messages,
        "stream": true,
    });
    let encoded = serde_json::to_vec(&request).unwrap();

    const FIXTURE_ERA_CAP: usize = 1024 * 1024;
    assert!(
        encoded.len() > FIXTURE_ERA_CAP,
        "the old 1 MiB cap was meant to be the thing this outgrows; got {} bytes",
        encoded.len()
    );
    assert!(
        encoded.len() < DEFAULT_MAX_BODY_BYTES,
        "representative request ({} bytes) must fit the configured cap ({DEFAULT_MAX_BODY_BYTES})",
        encoded.len()
    );
    // It must also translate: a cap that admits a request the translator
    // then refuses would not have bought anything.
    crate::codex_translate::translate_bytes(
        &encoded,
        &crate::codex_translate::TranslateOptions::default(),
    )
    .expect("a representative request must translate");
}

/// Justifies the admission policy: concurrent requests beyond the bound
/// wait in the listen backlog instead of collecting a 503.
#[test]
fn concurrent_requests_beyond_the_bound_queue_rather_than_fail() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(
        BridgeConfig {
            max_concurrency: 1,
            ..bridged_config(&upstream)
        }
        .with_request_hold(Duration::from_millis(100)),
    )
    .unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();

    let handles: Vec<_> = (0..4)
        .map(|_| {
            let token = token.clone();
            thread::spawn(move || {
                request(
                    addr,
                    &authorized("POST", "/v1/messages", &token, PROBE_BODY),
                )
            })
        })
        .collect();

    for handle in handles {
        let response = handle.join().expect("request thread");
        assert_eq!(
            status(&response),
            200,
            "a queued request must not be answered 503: {response}"
        );
        assert!(response.contains("bridged reply"));
    }
    assert_eq!(
        upstream
            .requests()
            .iter()
            .filter(|request| request.starts_with("POST /v1/responses HTTP/1.1"))
            .count(),
        4,
        "each queued original must reach upstream once"
    );
}

/// Opt-in, repeatable bridge overhead report for #630. Run this locally
/// on a quiet machine; it deliberately has no wall-clock assertion.
#[test]
#[ignore = "opt-in benchmark; see bench/codex_bridge/README.md"]
fn benchmark_loopback_bridge_overhead() {
    const REQUESTS: usize = 200;
    let upstream = FakeResponses::start();
    let mut bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();
    let rss_before = current_rss_bytes();
    let started = Instant::now();

    for _ in 0..REQUESTS {
        let response = request(
            addr,
            &authorized("POST", "/v1/messages", &token, PROBE_BODY),
        );
        assert_eq!(
            status(&response),
            200,
            "benchmark request failed: {response}"
        );
    }
    bridge.shutdown().unwrap();
    let elapsed = started.elapsed();
    let rss_after = current_rss_bytes();
    println!(
        "{}",
        serde_json::json!({
            "schema": "clud.bench.codex_bridge.v1",
            "requests": REQUESTS,
            "elapsed_ms": elapsed.as_millis(),
            "requests_per_second": REQUESTS as f64 / elapsed.as_secs_f64(),
            "rss_before_bytes": rss_before,
            "rss_after_bytes": rss_after,
            "rss_growth_bytes": rss_after.saturating_sub(rss_before),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        })
    );
}

/// #1054 RED: local admission saturation is not an API error. A second
/// upstream request waits past the old finite budget, then its original
/// request is admitted exactly once when the sole upstream slot opens.
#[test]
fn a_saturated_bridge_admits_the_original_request_after_the_old_budget() {
    let (admitted_tx, admitted_rx) = std::sync::mpsc::sync_channel(2);
    let upstream = FakeResponses::start();
    let log_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = log_dir.path().join("bridge.jsonl");
    // Keep the first upstream worker alive past the former admission deadline.
    // The second upstream request must wait rather than collecting a synthetic
    // 503, then make one normal upstream call after admission.
    let bridge = BridgeHandle::start(
        BridgeConfig {
            max_concurrency: 1,
            header_timeout: Duration::from_secs(5),
            ..bridged_config(&upstream)
        }
        .with_request_hold(Duration::from_secs(2))
        .with_admission_notifier(admitted_tx)
        .with_log_path(log_path.clone()),
    )
    .unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();

    let occupied_token = token.clone();
    let occupied = thread::spawn(move || {
        request(
            addr,
            &authorized_with_headers(
                "POST",
                "/v1/messages",
                &occupied_token,
                PROBE_BODY,
                &[("X-Claude-Code-Agent-Id", "occupied-1054")],
            ),
        )
    });
    admitted_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("first request admitted");
    let wait_deadline = Instant::now() + Duration::from_secs(5);
    while bridge.active_upstream_requests() == 0 && Instant::now() < wait_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(bridge.active_upstream_requests(), 1);

    let queued_token = token.clone();
    let queued = thread::spawn(move || {
        request(
            addr,
            &authorized_with_headers(
                "POST",
                "/v1/messages",
                &queued_token,
                PROBE_BODY,
                &[("X-Claude-Code-Agent-Id", "queued-1054")],
            ),
        )
    });
    thread::sleep(Duration::from_millis(500));
    assert!(
        !queued.is_finished(),
        "the queued request must outlive the old admission budget"
    );
    let occupied_response = occupied.join().expect("occupied request thread");
    assert_eq!(
        status(&occupied_response),
        200,
        "occupied request: {occupied_response}"
    );
    let response = queued.join().expect("queued request thread");
    assert_eq!(status(&response), 200, "queued request: {response}");
    assert!(!response.contains("bridge busy"));
    assert_eq!(
        upstream
            .requests()
            .iter()
            .filter(|request| request.starts_with("POST /v1/responses HTTP/1.1"))
            .count(),
        2,
        "occupied and queued originals must each reach upstream exactly once"
    );
    let mut bridge = bridge;
    bridge.shutdown().unwrap();
    let log = std::fs::read_to_string(log_path).unwrap_or_default();
    assert!(!log.contains("admission_queued"), "{log}");
    assert!(log.contains("admission_acquired"), "{log}");
    assert!(log.contains("wait_ms"), "{log}");
}

/// Saturation alone is not an admission queue.  The listener must have an
/// actual later socket before the aggregate queue observability is emitted.
#[test]
fn a_lone_held_request_emits_no_admission_events() {
    let log_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = log_dir.path().join("bridge.jsonl");
    let upstream = FakeResponses::start();
    let mut bridge = BridgeHandle::start(
        bridged_config(&upstream)
            .with_request_hold(Duration::from_millis(250))
            .with_log_path(log_path.clone()),
    )
    .unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    assert_eq!(status(&response), 200, "{response}");
    bridge.shutdown().unwrap();
    let log = std::fs::read_to_string(log_path).unwrap_or_default();
    assert!(!log.contains("admission_queued"), "{log}");
    assert!(!log.contains("admission_acquired"), "{log}");
}

/// #989 / #3584: the default must admit concurrent upstream turns without
/// queueing while keeping lazy per-connection workers. The assertion here is
/// the *absence* of admission events rather than a wall-clock threshold,
/// because a timing threshold is flaky across exec lanes.
#[test]
fn two_concurrent_requests_are_admitted_under_the_default_concurrency() {
    assert_eq!(
        BridgeConfig::default().max_concurrency,
        8,
        "the default must leave room for a foreground turn, parallel subagents, and side-model calls"
    );
    let (admitted_tx, admitted_rx) = std::sync::mpsc::sync_channel(1);
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = dir.path().join("bridge.jsonl");
    let upstream = FakeResponses::start();
    let mut bridge = BridgeHandle::start(
        bridged_config(&upstream)
            .with_request_hold(Duration::from_secs(2))
            .with_admission_notifier(admitted_tx)
            .with_log_path(log_path.clone()),
    )
    .unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();

    let first_token = token.clone();
    let first = thread::spawn(move || {
        request(
            addr,
            &authorized("POST", "/v1/messages", &first_token, PROBE_BODY),
        )
    });
    admitted_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("first request admitted");

    let second_token = token.clone();
    let second = thread::spawn(move || {
        request(
            addr,
            &authorized("POST", "/v1/messages", &second_token, PROBE_BODY),
        )
    });

    let first = first.join().expect("first request thread");
    let second = second.join().expect("second request thread");
    assert_eq!(status(&first), 200, "first request: {first}");
    assert_eq!(status(&second), 200, "second request: {second}");
    assert_eq!(
        upstream
            .requests()
            .iter()
            .filter(|request| request.starts_with("POST /v1/responses HTTP/1.1"))
            .count(),
        2,
        "both requests must reach upstream once each"
    );

    bridge.shutdown().unwrap();
    let log = std::fs::read_to_string(log_path).unwrap_or_default();
    assert!(
        !log.contains("admission_queued"),
        "the second connection must not wait in the backlog: {log}"
    );
    assert!(!log.contains("admission_acquired"), "{log}");
}

fn request_with_timeout(addr: SocketAddr, payload: &str, timeout: Duration) -> io::Result<String> {
    let mut stream = TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.write_all(payload.as_bytes())?;
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    Ok(response)
}

/// Multi-threaded upstream SSE fixture for #3584 tests. Any request whose body
/// contains `hold_marker` streams `response.created`, signals `in_flight_tx`,
/// and stays genuinely open on the wire until `release()` is called (or the
/// safety deadline expires). All other requests complete immediately.
struct GatedStreamingUpstream {
    base_url: String,
    in_flight_rx: std::sync::mpsc::Receiver<()>,
    release: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl GatedStreamingUpstream {
    fn start(hold_marker: &'static str) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let (in_flight_tx, in_flight_rx) = std::sync::mpsc::channel();
        let release = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_release = Arc::clone(&release);
        let thread_shutdown = Arc::clone(&shutdown);
        let handle = thread::spawn(move || {
            let mut workers = Vec::new();
            while !thread_shutdown.load(Ordering::Acquire) {
                let (stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                let worker_tx = in_flight_tx.clone();
                let worker_release = Arc::clone(&thread_release);
                let worker_shutdown = Arc::clone(&thread_shutdown);
                workers.push(thread::spawn(move || {
                    serve_gated_sse_connection(
                        stream,
                        hold_marker,
                        &worker_tx,
                        &worker_release,
                        &worker_shutdown,
                    );
                }));
            }
            for worker in workers {
                let _ = worker.join();
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            in_flight_rx,
            release,
            shutdown,
            handle: Some(handle),
        }
    }

    fn wait_in_flight(&self, count: usize) {
        for index in 0..count {
            self.in_flight_rx
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|error| {
                    panic!("expected held stream #{index} to reach upstream: {error}")
                });
        }
    }

    fn release(&self) {
        self.release.store(true, Ordering::Release);
    }
}

impl Drop for GatedStreamingUpstream {
    fn drop(&mut self) {
        self.release.store(true, Ordering::Release);
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve_gated_sse_connection(
    mut upstream: TcpStream,
    hold_marker: &str,
    in_flight_tx: &std::sync::mpsc::Sender<()>,
    release: &AtomicBool,
    shutdown: &AtomicBool,
) {
    upstream.set_nonblocking(false).unwrap();
    upstream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut raw = Vec::new();
    let mut byte = [0_u8; 1];
    while !raw.windows(4).any(|window| window == b"\r\n\r\n") {
        match upstream.read(&mut byte) {
            Ok(0) | Err(_) => return,
            Ok(_) => raw.push(byte[0]),
        }
    }
    let head = String::from_utf8_lossy(&raw).to_string();
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    let mut body = vec![0_u8; length];
    if length > 0 && upstream.read_exact(&mut body).is_err() {
        return;
    }
    let should_hold = String::from_utf8_lossy(&body).contains(hold_marker);
    let first_event = "event: response.created\ndata: {\"type\":\"response.created\"}\n\n";
    let tail_events = concat!(
        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"bridged \"}\n\n",
        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"reply\"}\n\n",
        "event: response.output_text.done\ndata: {\"type\":\"response.output_text.done\",\"output_index\":0,\"content_index\":0}\n\n",
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":4,\"output_tokens\":2}}}\n\n",
    );
    let total_len = first_event.len() + tail_events.len();
    let response_head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {total_len}\r\nConnection: close\r\n\r\n{first_event}"
    );
    if upstream.write_all(response_head.as_bytes()).is_err() || upstream.flush().is_err() {
        return;
    }
    if should_hold {
        let _ = in_flight_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(10);
        while !release.load(Ordering::Acquire)
            && !shutdown.load(Ordering::Acquire)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
    }
    let _ = upstream.write_all(tail_events.as_bytes());
    let _ = upstream.flush();
    let _ = upstream.shutdown(Shutdown::Both);
}

#[derive(serde::Deserialize)]
struct AdmissionLogRecord {
    event: String,
    wait_ms: Option<u64>,
}

/// #3584 RED -> GREEN: under `BridgeConfig::default()`, holding 2 concurrent
/// streaming `/v1/messages` turns in flight must not block a 3rd streaming
/// `/v1/messages` turn or local control-plane endpoints (`/v1/models` and
/// `/_clud/context/compact`), nor trigger admission queueing.
#[test]
fn default_concurrency_serves_third_turn_and_control_endpoints_without_blocking_on_two_streams() {
    let upstream = GatedStreamingUpstream::start("hold-stream");
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = dir.path().join("bridge.jsonl");
    let mut bridge = BridgeHandle::start(
        BridgeConfig::default()
            .with_test_upstream_url(Some(upstream.base_url.clone()))
            .with_log_path(log_path.clone()),
    )
    .unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();

    let spawn_stream_turn = |agent_id: &'static str, content: &'static str| {
        let token = token.clone();
        thread::spawn(move || {
            let body = format!(
                r#"{{"model":"claude-x","messages":[{{"role":"user","content":"{content}"}}],"stream":true}}"#
            );
            request(
                addr,
                &authorized_with_headers(
                    "POST",
                    "/v1/messages",
                    &token,
                    &body,
                    &[("X-Claude-Code-Agent-Id", agent_id)],
                ),
            )
        })
    };

    let first = spawn_stream_turn("sub-1", "hold-stream-1");
    let second = spawn_stream_turn("sub-2", "hold-stream-2");
    upstream.wait_in_flight(2);

    // While both streaming turns remain genuinely in flight, a 3rd streaming
    // turn and local control-plane endpoints must all complete promptly.
    let third_body = r#"{"model":"claude-x","messages":[{"role":"user","content":"fast-turn-3"}],"stream":true}"#;
    let third = request_with_timeout(
        addr,
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            &token,
            third_body,
            &[("X-Claude-Code-Agent-Id", "sub-3")],
        ),
        Duration::from_secs(2),
    )
    .expect("3rd streaming /v1/messages turn must not block behind 2 active streams");
    assert_eq!(status(&third), 200, "3rd turn: {third}");
    assert!(third.contains("bridged "), "3rd turn body: {third}");

    let models = request_with_timeout(
        addr,
        &authorized("GET", "/v1/models", &token, ""),
        Duration::from_secs(2),
    )
    .expect("GET /v1/models must not block behind 2 active streams");
    assert_eq!(status(&models), 200, "models: {models}");

    let compact = request_with_timeout(
        addr,
        &authorized(
            "POST",
            "/_clud/context/compact",
            &token,
            r#"{"hook_event_name":"PreCompact","trigger":"auto","session_id":"compact-3584"}"#,
        ),
        Duration::from_secs(2),
    )
    .expect("POST /_clud/context/compact must not block behind 2 active streams");
    assert_eq!(status(&compact), 204, "compact: {compact}");

    upstream.release();
    assert_eq!(status(&first.join().unwrap()), 200);
    assert_eq!(status(&second.join().unwrap()), 200);

    bridge.shutdown().unwrap();
    let log = std::fs::read_to_string(log_path).unwrap_or_default();
    assert!(
        !log.contains("admission_queued"),
        "default concurrency must not queue on 3 concurrent turns + control calls: {log}"
    );
    assert!(!log.contains("admission_acquired"), "{log}");
}

/// #3584 RED -> GREEN: even when every upstream concurrency slot is occupied
/// (`max_concurrency = 1`), local control-plane endpoints must run on an
/// isolated lane and complete without waiting on the in-flight stream or
/// logging admission queueing.
#[test]
fn local_control_endpoints_complete_when_upstream_slots_are_saturated() {
    let upstream = GatedStreamingUpstream::start("hold-stream");
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = dir.path().join("bridge.jsonl");
    let mut bridge = BridgeHandle::start(
        BridgeConfig {
            max_concurrency: 1,
            ..BridgeConfig::default()
        }
        .with_test_upstream_url(Some(upstream.base_url.clone()))
        .with_log_path(log_path.clone()),
    )
    .unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();

    let first_token = token.clone();
    let first = thread::spawn(move || {
        request(
            addr,
            &authorized_with_headers(
                "POST",
                "/v1/messages",
                &first_token,
                r#"{"model":"claude-x","messages":[{"role":"user","content":"hold-stream-only"}],"stream":true}"#,
                &[("X-Claude-Code-Agent-Id", "saturated-stream")],
            ),
        )
    });
    upstream.wait_in_flight(1);

    let models = request_with_timeout(
        addr,
        &authorized("GET", "/v1/models", &token, ""),
        Duration::from_secs(2),
    )
    .expect("GET /v1/models must bypass saturated upstream slots");
    assert_eq!(status(&models), 200, "models: {models}");

    let compact = request_with_timeout(
        addr,
        &authorized(
            "POST",
            "/_clud/context/compact",
            &token,
            r#"{"hook_event_name":"PreCompact","trigger":"auto","session_id":"compact-sat-3584"}"#,
        ),
        Duration::from_secs(2),
    )
    .expect("POST /_clud/context/compact must bypass saturated upstream slots");
    assert_eq!(status(&compact), 204, "compact: {compact}");

    let compact_finished = request_with_timeout(
        addr,
        &authorized(
            "POST",
            "/_clud/context/compact-finished",
            &token,
            r#"{"hook_event_name":"SessionStart","source":"compact","session_id":"compact-sat-3584"}"#,
        ),
        Duration::from_secs(2),
    )
    .expect("POST /_clud/context/compact-finished must bypass saturated upstream slots");
    assert_eq!(
        status(&compact_finished),
        204,
        "compact-finished: {compact_finished}"
    );

    let clear = request_with_timeout(
        addr,
        &authorized(
            "POST",
            "/_clud/context/clear",
            &token,
            r#"{"hook_event_name":"SessionStart","source":"clear","session_id":"compact-sat-3584"}"#,
        ),
        Duration::from_secs(2),
    )
    .expect("POST /_clud/context/clear must bypass saturated upstream slots");
    assert_eq!(status(&clear), 204, "clear: {clear}");

    let count_tokens = request_with_timeout(
        addr,
        &authorized("POST", "/v1/messages/count_tokens", &token, "{}"),
        Duration::from_secs(2),
    )
    .expect("POST /v1/messages/count_tokens must bypass saturated upstream slots");
    assert_eq!(status(&count_tokens), 404, "count_tokens: {count_tokens}");

    upstream.release();
    assert_eq!(status(&first.join().unwrap()), 200);

    bridge.shutdown().unwrap();
    let log = std::fs::read_to_string(log_path).unwrap_or_default();
    assert!(!log.contains("admission_queued"), "{log}");
    assert!(!log.contains("admission_acquired"), "{log}");
}

/// #3584 RED -> GREEN: `wait_ms` on `admission_acquired` must measure the
/// queued request's own wait for an upstream permit (~500 ms), not the earlier
/// request's total slot-occupancy duration (~1500 ms).
#[test]
fn queued_request_records_actual_permit_wait_not_pool_saturation_age() {
    let (admitted_tx, admitted_rx) = std::sync::mpsc::sync_channel(2);
    let upstream = FakeResponses::start();
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = dir.path().join("bridge.jsonl");
    let mut bridge = BridgeHandle::start(
        BridgeConfig {
            max_concurrency: 1,
            ..bridged_config(&upstream)
        }
        .with_request_hold(Duration::from_millis(1500))
        .with_admission_notifier(admitted_tx)
        .with_log_path(log_path.clone()),
    )
    .unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();

    let first_token = token.clone();
    let first = thread::spawn(move || {
        request(
            addr,
            &authorized_with_headers(
                "POST",
                "/v1/messages",
                &first_token,
                PROBE_BODY,
                &[("X-Claude-Code-Agent-Id", "wait-1")],
            ),
        )
    });
    admitted_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("first request admitted");

    // Let request #1 occupy the sole slot for 1.0 s before request #2 arrives,
    // so request #2 only waits ~0.5 s for the remaining hold duration.
    thread::sleep(Duration::from_secs(1));

    let second_token = token.clone();
    let second = thread::spawn(move || {
        request(
            addr,
            &authorized_with_headers(
                "POST",
                "/v1/messages",
                &second_token,
                PROBE_BODY,
                &[("X-Claude-Code-Agent-Id", "wait-2")],
            ),
        )
    });

    assert_eq!(status(&first.join().unwrap()), 200);
    assert_eq!(status(&second.join().unwrap()), 200);

    bridge.shutdown().unwrap();
    let log = std::fs::read_to_string(log_path).unwrap_or_default();
    let waits: Vec<u64> = log
        .lines()
        .filter_map(|line| serde_json::from_str::<AdmissionLogRecord>(line).ok())
        .filter(|record| record.event == "admission_acquired")
        .filter_map(|record| record.wait_ms)
        .collect();
    assert_eq!(
        waits.len(),
        1,
        "expected exactly one admission_acquired event in log: {log}"
    );
    let wait_ms = waits[0];
    assert!(
        (200..1000).contains(&wait_ms),
        "expected request #2 actual wait (~500 ms, < 1000 ms), got {wait_ms} ms in log: {log}"
    );
}

/// Regression guard: Claude Code sends `POST /v1/messages?beta=true`.
/// Matching the raw request target 404s a valid request -- and the mock
/// probe never caught it because it sends a bare path. Found only by
/// running a real client against the bridge.
#[test]
fn a_query_string_does_not_change_the_route() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let token = bridge.bearer_token().to_owned();
    for path in [
        "/v1/messages",
        "/v1/messages?beta=true",
        "/v1/messages?beta=true&foo=bar",
    ] {
        let response = request(
            bridge.socket_addr(),
            &authorized("POST", path, &token, PROBE_BODY),
        );
        assert_eq!(status(&response), 200, "path {path}: {response}");
        assert!(response.contains("bridged reply"), "path {path}");
    }
    // Unknown routes still 404, query string or not.
    let unknown = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/unknown?beta=true", &token, PROBE_BODY),
    );
    assert_eq!(status(&unknown), 404);
}

#[test]
fn the_debug_seam_speaks_the_responses_protocol_and_carries_no_downstream_secret() {
    // Phase 2's seam passed the Anthropic body through unchanged, so the
    // end-to-end tests proved transport and auth but nothing about
    // translation. Assert on what the fake actually receives, so a
    // translation regression fails here.
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    assert_eq!(status(&response), 200);
    assert!(response.contains(r#""text":"bridged reply""#));

    let sent = upstream.requests().remove(0);
    assert!(
        sent.starts_with("POST /v1/responses HTTP/1.1"),
        "the bridge must address the Responses endpoint: {sent}"
    );
    assert!(sent.contains("Authorization: Bearer clud-test-upstream-key"));
    // Translated shape, not a passed-through Anthropic body.
    let body = sent.split("\r\n\r\n").nth(1).expect("upstream body");
    let json: serde_json::Value = serde_json::from_str(body).expect("JSON body");
    assert_eq!(json["model"], "gpt-6.3-astra");
    assert_eq!(json["stream"], true, "upstream is always streamed");
    assert_eq!(json["input"][0]["content"][0]["type"], "input_text");
    assert!(json.get("messages").is_none(), "Anthropic shape leaked");

    // The harness's own downstream bearer must never travel upstream.
    assert!(!sent.contains(bridge.bearer_token()));
}

#[test]
fn codex_bridge_advertises_astra_and_accepts_served_codex_wire_ids() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let catalog = request(
        bridge.socket_addr(),
        &authorized("GET", "/v1/models", bridge.bearer_token(), ""),
    );
    assert_eq!(status(&catalog), 200, "{catalog}");
    assert!(catalog.contains("clud-claude-codex-astra"), "{catalog}");

    for (selector, expected_wire) in [
        ("clud-claude-codex-astra", "gpt-6.3-astra"),
        ("codex-astra", "gpt-6.3-astra"),
        ("gpt-6.3-astra", "gpt-6.3-astra"),
        ("gpt-6.2-sol", "gpt-6.2-sol"),
    ] {
        let body = PROBE_BODY.replace("claude-x", selector);
        let response = request(
            bridge.socket_addr(),
            &authorized("POST", "/v1/messages", bridge.bearer_token(), &body),
        );
        assert_eq!(status(&response), 200, "{selector}: {response}");
        let sent = upstream.requests().pop().expect("upstream request");
        let json: serde_json::Value =
            serde_json::from_str(sent.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(json["model"], expected_wire, "{selector}");
    }
}

#[test]
fn cache_identity_is_conversation_scoped_not_request_scoped() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let session = "claude-session-private";
    let turns = [
        None,
        None,
        Some("agent-a-private"),
        Some("agent-a-private"),
        Some("agent-b-private"),
    ];

    for agent in turns {
        let mut headers = vec![("X-Claude-Code-Session-Id", session)];
        if let Some(agent) = agent {
            headers.push(("x-claude-code-agent-id", agent));
        }
        let response = request(
            bridge.socket_addr(),
            &authorized_with_headers(
                "POST",
                "/v1/messages",
                bridge.bearer_token(),
                PROBE_BODY,
                &headers,
            ),
        );
        assert_eq!(status(&response), 200, "{response}");
    }

    let requests = upstream.requests();
    assert_eq!(requests.len(), 5);
    let identity = |request: &str| {
        let body: serde_json::Value = serde_json::from_str(captured_body(request)).unwrap();
        (
            captured_header(request, "session-id").to_string(),
            captured_header(request, "thread-id").to_string(),
            captured_header(request, "x-client-request-id").to_string(),
            body["prompt_cache_key"].as_str().unwrap().to_string(),
        )
    };
    let identities = requests
        .iter()
        .map(|request| identity(request))
        .collect::<Vec<_>>();
    let main = ConversationKey::from_headers(Some(session), None).id;
    let agent_a = ConversationKey::from_headers(Some(session), Some("agent-a-private")).id;
    let agent_b = ConversationKey::from_headers(Some(session), Some("agent-b-private")).id;

    for index in [0, 1] {
        assert_eq!(
            identities[index],
            (main.clone(), main.clone(), main.clone(), main.clone())
        );
    }
    for index in [2, 3] {
        assert_eq!(
            identities[index],
            (
                agent_a.clone(),
                agent_a.clone(),
                agent_a.clone(),
                agent_a.clone()
            )
        );
    }
    assert_eq!(
        identities[4],
        (
            agent_b.clone(),
            agent_b.clone(),
            agent_b.clone(),
            agent_b.clone()
        )
    );
    assert_ne!(main, agent_a);
    assert_ne!(main, agent_b);
    assert_ne!(agent_a, agent_b);
    for request in &requests {
        for forbidden in [session, "agent-a-private", "agent-b-private"] {
            assert!(
                !request.contains(forbidden),
                "raw Claude identity leaked: {request}"
            );
        }
    }
}

/// Claude Code's tool-less side calls (session titles, summaries) carry
/// the main session header with no agent id. They must not read or write
/// the main conversation's history, or the main turn is sent with the
/// side call's transcript spliced in and its cache prefix moves.
#[test]
fn a_tool_less_side_call_does_not_enter_the_main_history() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let session = [("X-Claude-Code-Session-Id", "claude-session-side")];
    let side = r#"{"model":"claude-x","system":"You are naming a coding session","tools":[],"messages":[{"role":"user","content":"SIDE-CALL-TRANSCRIPT"}],"stream":false}"#;
    let main = r#"{"model":"claude-x","system":"main agent","tools":[{"name":"Bash","description":"run","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"MAIN-TURN"}],"stream":false}"#;
    for body in [side, main] {
        let response = request(
            bridge.socket_addr(),
            &authorized_with_headers(
                "POST",
                "/v1/messages",
                bridge.bearer_token(),
                body,
                &session,
            ),
        );
        assert_eq!(status(&response), 200, "{response}");
    }
    let requests = upstream.requests();
    assert_eq!(requests.len(), 2);
    let main_sent = captured_body(&requests[1]);
    assert!(main_sent.contains("MAIN-TURN"), "{main_sent}");
    assert!(!main_sent.contains("SIDE-CALL-TRANSCRIPT"), "{main_sent}");
    let key = |request: &str| {
        let body: serde_json::Value = serde_json::from_str(captured_body(request)).unwrap();
        body["prompt_cache_key"].as_str().unwrap().to_string()
    };
    assert_ne!(key(&requests[0]), key(&requests[1]));
}

/// #2561: disabling tools must preserve canonical history and cache identity.
#[test]
fn tool_less_main_turns_reuse_main_history() {
    for controls in [
        serde_json::json!({"thinking": {"type": "adaptive"}}),
        serde_json::json!({"context_management": {"edits": []}}),
        serde_json::json!({
            "thinking": {"type": "adaptive"},
            "context_management": {"edits": []}
        }),
    ] {
        let upstream = FakeResponses::start();
        let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
        let session = [("X-Claude-Code-Session-Id", "tool-less-main")];
        for content in ["FIRST-MAIN-TURN", "SECOND-MAIN-TURN"] {
            let mut body = serde_json::json!({
                "model": "claude-x", "system": "main agent", "tools": [],
                "messages": [{"role": "user", "content": content}], "stream": false
            });
            body.as_object_mut()
                .unwrap()
                .extend(controls.as_object().unwrap().clone());
            let response = request(
                bridge.socket_addr(),
                &authorized_with_headers(
                    "POST",
                    "/v1/messages",
                    bridge.bearer_token(),
                    &body.to_string(),
                    &session,
                ),
            );
            assert_eq!(status(&response), 200, "{response}");
        }
        let requests = upstream.requests();
        assert_eq!(requests.len(), 2);
        let second: serde_json::Value = serde_json::from_str(captured_body(&requests[1])).unwrap();
        assert!(second["input"].to_string().contains("FIRST-MAIN-TURN"));
        assert!(second["input"].to_string().contains("SECOND-MAIN-TURN"));
        let main = ConversationKey::from_headers(Some("tool-less-main"), None);
        assert_eq!(second["prompt_cache_key"], main.id);
    }
}

/// #2554: a standalone client without a session header used to get a new
/// upstream prompt-cache key on every request.
#[test]
fn standalone_sessionless_turns_with_one_prefix_share_a_cache_key() {
    let upstream = FakeResponses::start();
    let bridge =
        BridgeHandle::start(bridged_config(&upstream).with_standalone_client_auth()).unwrap();
    for _ in 0..2 {
        let response = request(
            bridge.socket_addr(),
            &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
        );
        assert_eq!(status(&response), 200, "{response}");
    }
    let keys = upstream
        .requests()
        .iter()
        .map(|request| {
            let body: serde_json::Value = serde_json::from_str(captured_body(request)).unwrap();
            body["prompt_cache_key"].as_str().unwrap().to_string()
        })
        .collect::<Vec<_>>();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], keys[1]);
}

#[test]
fn headerless_cache_identity_is_stable_per_bridge_but_not_shared_between_launches() {
    let upstream = FakeResponses::start();
    let first = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let second = BridgeHandle::start(bridged_config(&upstream)).unwrap();

    for bridge in [&first, &first, &second, &second] {
        let response = request(
            bridge.socket_addr(),
            &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
        );
        assert_eq!(status(&response), 200, "{response}");
    }

    let identities = upstream
        .requests()
        .iter()
        .map(|request| {
            let body: serde_json::Value = serde_json::from_str(captured_body(request)).unwrap();
            let identity = captured_header(request, "session-id");
            assert_eq!(captured_header(request, "thread-id"), identity);
            assert_eq!(captured_header(request, "x-client-request-id"), identity);
            assert_eq!(body["prompt_cache_key"].as_str(), Some(identity));
            identity.to_string()
        })
        .collect::<Vec<_>>();
    assert_eq!(identities.len(), 4);
    assert_eq!(identities[0], identities[1]);
    assert_eq!(identities[2], identities[3]);
    assert_ne!(identities[0], identities[2]);
    assert!(identities
        .iter()
        .all(|identity| identity.starts_with("bridge-")));
    assert!(identities
        .iter()
        .all(|identity| identity != "bridge-session"));
}

/// What a user typing `/model luna@high` actually produces on the wire.
///
/// The premise this rests on is that the harness forwards the model
/// string unvalidated behind a custom `ANTHROPIC_BASE_URL`; this test
/// pins our half of that contract — a catalog-known id (anything else is
/// refused up front since #1005) is parsed, expanded, and sent, with the
/// suffix landing in `reasoning.effort` rather than in the model id.
#[test]
fn a_request_selecting_a_model_and_effort_reaches_upstream_expanded() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            r#"{"model":"luna@high","messages":[{"role":"user","content":"hi"}],"stream":false}"#,
        ),
    );
    assert_eq!(status(&response), 200);

    let sent = upstream.requests().remove(0);
    let body = sent.split("\r\n\r\n").nth(1).expect("upstream body");
    let json: serde_json::Value = serde_json::from_str(body).expect("JSON body");
    assert_eq!(json["model"], "gpt-6-luna");
    assert_eq!(json["reasoning"]["effort"], "high");
    assert!(
        !body.contains("luna@high"),
        "the suffix must not travel as part of the model id: {body}"
    );
}

/// `/effort minimal` must fail at the bridge boundary rather than run at
/// a different effort (#821).
///
/// `minimal` is a real Responses value that gpt-5.6 does not accept, so
/// it is the one spelling a user can plausibly type and have silently
/// downgraded. Nothing may reach upstream, and the client must be told
/// what is accepted.
#[test]
fn an_unsupported_output_config_effort_is_rejected_before_upstream() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            r#"{"model":"gpt-5.6-terra","messages":[{"role":"user","content":"hi"}],"output_config":{"effort":"minimal"},"stream":false}"#,
        ),
    );

    assert_eq!(status(&response), 400);
    assert!(response.contains("minimal"), "{response}");
    assert!(response.contains("xhigh"), "{response}");
    assert!(
        upstream.requests().is_empty(),
        "a rejected effort must not be billed upstream"
    );
}

#[test]
fn six_one_rejects_unsupported_effort_before_upstream() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    for model in ["clud-claude-codex-sol-6-1", "clud-claude-codex-terra-6-1"] {
        let body = serde_json::json!({
            "model": model,
            "messages": [{"role": "user", "content": "hi"}],
            "output_config": {"effort": "none"},
            "stream": false,
        })
        .to_string();
        let response = request(
            bridge.socket_addr(),
            &authorized("POST", "/v1/messages", bridge.bearer_token(), &body),
        );
        assert_eq!(status(&response), 400, "{model}: {response}");
    }
    assert!(upstream.requests().is_empty());
}

/// A launch-time `--model` selection is the default for requests that do
/// not name one — which is every request the harness sends, since it
/// sends its own `claude-*` id.
#[test]
fn the_launch_time_selection_becomes_the_default_for_claude_ids() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(
        bridged_config(&upstream).with_default_model(Some(ModelSpec::parse("sol@xhigh").unwrap())),
    )
    .unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    assert_eq!(status(&response), 200);

    let sent = upstream.requests().remove(0);
    let body = sent.split("\r\n\r\n").nth(1).expect("upstream body");
    let json: serde_json::Value = serde_json::from_str(body).expect("JSON body");
    assert_eq!(json["model"], "gpt-6-sol");
    assert_eq!(json["reasoning"]["effort"], "xhigh");
}

#[test]
fn discovery_id_preserves_launch_pin_instead_of_reresolving_remote_default() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(
        bridged_config(&upstream)
            .with_default_model(Some(ModelSpec::parse("gpt-5.6-sol@low").unwrap()))
            .with_selected_model_cli_id(Some("codex-sol".to_string())),
    )
    .unwrap();
    let catalog = request(
        bridge.socket_addr(),
        &authorized("GET", "/v1/models", bridge.bearer_token(), ""),
    );
    assert!(catalog.contains("Codex · gpt-5.6-sol"), "{catalog}");
    let body = PROBE_BODY.replace("claude-x", "clud-claude-codex-sol");
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), &body),
    );
    assert_eq!(status(&response), 200, "{response}");
    let sent = upstream.requests().remove(0);
    let body: serde_json::Value =
        serde_json::from_str(sent.split("\r\n\r\n").nth(1).expect("request body")).unwrap();
    assert_eq!(body["model"], "gpt-5.6-sol");
}

#[test]
fn pre_output_context_failure_compacts_canonical_history_and_retries_once() {
    let upstream = FakeResponses::start_with_responses(vec![
        None,
        Some(context_length_failure_response()),
        Some(compact_success_response()),
        Some(recovery_success_response()),
    ]);
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let session = [("X-Claude-Code-Session-Id", "identity-through-compact")];
    let first = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_STREAM_BODY,
            &session,
        ),
    );
    assert_eq!(status(&first), 200, "{first}");

    let second = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            r#"{"model":"claude-x","messages":[{"role":"user","content":"first"},{"role":"assistant","content":"bridged reply"},{"role":"user","content":"pending"}],"stream":true}"#,
            &session,
        ),
    );
    assert_eq!(status(&second), 200, "{second}");
    let body = decode_chunked_body(&second);
    assert_eq!(body.matches("event: message_start").count(), 1, "{body}");
    assert_eq!(body.matches("recovered").count(), 1, "{body}");
    assert!(!body.contains("context is too long"), "{body}");
    assert!(!body.contains("event: error"), "{body}");

    let requests = upstream.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.starts_with("POST /v1/responses HTTP/1.1"))
            .count(),
        3,
        "one initial turn plus exactly two ordinary attempts: {requests:#?}"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.starts_with("POST /v1/responses/compact HTTP/1.1"))
            .count(),
        1,
        "exactly one compact request: {requests:#?}"
    );
    let compact = requests
        .iter()
        .find(|request| request.starts_with("POST /v1/responses/compact HTTP/1.1"))
        .expect("compact request");
    let compact_body: serde_json::Value =
        serde_json::from_str(compact.split("\r\n\r\n").nth(1).expect("compact body"))
            .expect("compact JSON");
    let compact_text: Vec<_> = compact_body["input"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|item| {
            item.pointer("/content")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|part| part.get("text").and_then(serde_json::Value::as_str))
        })
        .collect();
    assert!(compact_text.contains(&"hi"));
    assert!(!compact_text.contains(&"pending"));
    let retry = requests
        .iter()
        .rfind(|request| request.starts_with("POST /v1/responses HTTP/1.1"))
        .expect("retry request");
    let retry_body: serde_json::Value =
        serde_json::from_str(retry.split("\r\n\r\n").nth(1).expect("retry body"))
            .expect("retry JSON");
    assert_eq!(retry_body["input"][0]["type"], "compaction");
    assert_eq!(
        retry_body["input"][0]["encrypted_content"],
        "opaque-summary"
    );
    assert_eq!(retry_body["input"][1]["content"][0]["text"], "pending");

    // The request, the internal compaction request, and its retry all
    // represent one Claude conversation. None may get a fresh UUID just
    // because it crosses a lifecycle boundary.
    let expected_identity =
        ConversationKey::from_headers(Some("identity-through-compact"), None).id;
    for request in &requests {
        assert_eq!(captured_header(request, "session-id"), expected_identity);
        assert_eq!(captured_header(request, "thread-id"), expected_identity);
        assert_eq!(
            captured_header(request, "x-client-request-id"),
            expected_identity
        );
    }
}

#[test]
fn workflow_child_does_not_replay_parent_function_call() {
    let upstream = FakeResponses::start_with_responses(vec![Some(function_call_response()), None]);
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let session = [("X-Claude-Code-Session-Id", "session-parent-child")];
    let parent = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_BODY,
            &session,
        ),
    );
    assert_eq!(status(&parent), 200, "{parent}");

    let mut child_headers = session.to_vec();
    child_headers.push(("x-claude-code-agent-id", "agent-child"));
    let child = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            r#"{"model":"claude-x","messages":[{"role":"user","content":"child"}],"stream":false}"#,
            &child_headers,
        ),
    );
    assert_eq!(status(&child), 200, "{child}");

    let requests = upstream.requests();
    let child_body: serde_json::Value = serde_json::from_str(
        requests
            .iter()
            .filter(|request| request.starts_with("POST /v1/responses HTTP/1.1"))
            .nth(1)
            .expect("child upstream request")
            .split("\r\n\r\n")
            .nth(1)
            .expect("child request body"),
    )
    .expect("child JSON body");
    assert!(
        !child_body["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "function_call"),
        "child replayed the parent function call: {child_body}"
    );
}

#[test]
fn agent_continuation_preserves_eight_split_parallel_tool_results() {
    let upstream =
        FakeResponses::start_with_responses(vec![Some(parallel_function_call_response(8)), None]);
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let headers = [
        ("X-Claude-Code-Session-Id", "session-parallel"),
        ("x-claude-code-agent-id", "agent-parallel"),
    ];
    let first = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_BODY,
            &headers,
        ),
    );
    assert_eq!(status(&first), 200, "{first}");

    let continuation = split_parallel_result_body(8, true);
    let second = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            &continuation,
            &headers,
        ),
    );
    assert_eq!(status(&second), 200, "{second}");

    let requests = upstream.requests();
    let body: serde_json::Value = serde_json::from_str(
        requests
            .iter()
            .filter(|request| request.starts_with("POST /v1/responses HTTP/1.1"))
            .nth(1)
            .expect("continuation upstream request")
            .split("\r\n\r\n")
            .nth(1)
            .expect("continuation request body"),
    )
    .expect("continuation JSON");
    let input = body["input"].as_array().unwrap();
    let calls = input
        .iter()
        .filter(|item| item["type"] == "function_call")
        .collect::<Vec<_>>();
    let outputs = input
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 8, "all calls must remain canonical: {body}");
    assert_eq!(outputs.len(), 8, "all results must reach upstream: {body}");
    for index in 0..8 {
        assert_eq!(calls[index]["call_id"], format!("call_{index}"));
        assert_eq!(outputs[index]["call_id"], format!("call_{index}"));
    }
}

/// Regression for #960: a failed turn does not commit its pending tool
/// result, and Claude records a later assistant error before replaying the
/// conversation. The bridge must recover the real result from that full
/// replay rather than wedging on the final-assistant suffix boundary.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "complexity ratchet baseline (zackees/ci.yml#229); split this function"
)]
fn failed_stream_recovers_pending_output_from_full_replay() {
    let failed_assistants = [
        (
            "synthetic-error",
            serde_json::json!({
                "role": "assistant",
                "content": "API Error: Server error mid-response.",
            }),
        ),
        (
            "partial-tool-use",
            serde_json::json!({
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "call_partial",
                    "name": "SendMessage",
                    "input": {},
                }],
            }),
        ),
    ];

    for (case, failed_assistant) in failed_assistants {
        let upstream = FakeResponses::start_with_responses(vec![
            Some(function_call_response()),
            Some(visible_transport_failure_response()),
            None,
            None,
        ]);
        let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let log_path = tmp.path().join("bridge.jsonl");
        let mut bridge =
            BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();
        let headers = [("X-Claude-Code-Session-Id", "secret-session-960")];

        let first = request(
            bridge.socket_addr(),
            &authorized_with_headers(
                "POST",
                "/v1/messages",
                bridge.bearer_token(),
                PROBE_STREAM_BODY,
                &headers,
            ),
        );
        assert_eq!(status(&first), 200, "{case}: {first}");

        let failed = request(
            bridge.socket_addr(),
            &authorized_with_headers(
                "POST",
                "/v1/messages",
                bridge.bearer_token(),
                &failed_turn_replay_body(Vec::new()),
                &headers,
            ),
        );
        assert_eq!(status(&failed), 200, "{case}: {failed}");
        assert!(failed.contains("partial"), "{case}: {failed}");
        assert!(failed.contains("event: error"), "{case}: {failed}");
        assert_eq!(
            upstream
                .requests()
                .iter()
                .filter(|request| request.starts_with("POST /v1/responses HTTP/1.1"))
                .count(),
            2,
            "{case}: a visible failed turn must not be retried"
        );

        let recovered = request(
            bridge.socket_addr(),
            &authorized_with_headers(
                "POST",
                "/v1/messages",
                bridge.bearer_token(),
                &failed_turn_replay_body(vec![
                    failed_assistant.clone(),
                    serde_json::json!({"role": "user", "content": "continue"}),
                ]),
                &headers,
            ),
        );
        assert_eq!(status(&recovered), 200, "{case}: {recovered}");

        let later = request(
            bridge.socket_addr(),
            &authorized_with_headers(
                "POST",
                "/v1/messages",
                bridge.bearer_token(),
                &failed_turn_replay_body(vec![
                    failed_assistant,
                    serde_json::json!({"role": "user", "content": "continue"}),
                    serde_json::json!({"role": "assistant", "content": "bridged reply"}),
                    serde_json::json!({"role": "user", "content": "still usable"}),
                ]),
                &headers,
            ),
        );
        assert_eq!(status(&later), 200, "{case}: {later}");

        let requests = upstream
            .requests()
            .into_iter()
            .filter(|request| request.starts_with("POST /v1/responses HTTP/1.1"))
            .collect::<Vec<_>>();
        assert_eq!(requests.len(), 4, "{case}: recovery did not reach upstream");
        for request in &requests[2..] {
            let body: serde_json::Value =
                serde_json::from_str(request.split_once("\r\n\r\n").expect("upstream body").1)
                    .expect("upstream JSON");
            let outputs = body["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| {
                    item["type"] == "function_call_output" && item["call_id"] == "call_parent"
                })
                .count();
            assert_eq!(outputs, 1, "{case}: recovered output duplicated: {body}");
        }

        bridge.shutdown().unwrap();
        let log = std::fs::read_to_string(log_path).unwrap();
        assert!(
            log.contains(r#""event":"pending_outputs_recovered""#),
            "{case}: {log}"
        );
        assert!(log.contains(r#""recovered_count":1"#), "{case}: {log}");
        assert!(
            log.contains(r#""conversation_scope":"main""#),
            "{case}: {log}"
        );
        for forbidden in ["call_parent", "result-parent", "secret-session-960"] {
            assert!(
                !log.contains(forbidden),
                "{case}: leaked {forbidden}: {log}"
            );
        }
    }
}

/// A harness transcript whose compaction dropped the assistant `tool_use`
/// but kept the user `tool_result` — the shape that wedged production.
fn orphaned_tool_result_body() -> String {
    serde_json::json!({
        "model": "claude-x",
        "messages": [
            {"role": "user", "content": "carry on"},
            {"role": "user", "content": [{
                "type": "tool_result",
                "tool_use_id": "call_0",
                "content": "result-0",
            }]},
        ],
        "stream": false,
    })
    .to_string()
}

/// End-to-end reproduction of the `/loop` wedge, through the real bridge.
///
/// Sequence, exactly as the fastled session ran it:
///   1. a turn that leaves a tool batch outstanding (canonical history now
///      holds a `function_call` with no result);
///   2. `POST /_clud/context/compact` — `validate_canonical_history` fails
///      on that outstanding call, so the bridge takes the documented
///      fallback and `clear_items()` the history;
///   3. the harness sends its own compacted transcript, in which the
///      assistant `tool_use` is gone but the user `tool_result` remains.
///
/// Before the fix, step 3 reached upstream verbatim and earned a permanent
/// `invalid_request_error: No tool call found for function call output`,
/// which then repeated on every scheduled firing.
#[test]
fn compaction_fallback_then_orphaned_result_still_reaches_upstream_valid() {
    let upstream =
        FakeResponses::start_with_responses(vec![Some(parallel_function_call_response(2)), None]);
    let mut bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();

    // 1. Upstream answers with a parallel tool batch, so canonical
    //    history now holds `function_call`s whose results have not
    //    arrived — the "tool batch outstanding" state the bridge's own
    //    comment calls out.
    let first = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    assert_eq!(status(&first), 200, "{first}");

    // 2. Compaction with the batch outstanding -> documented fallback,
    //    which clears the canonical history.
    let compacted = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/_clud/context/compact",
            bridge.bearer_token(),
            r#"{"hook_event_name":"PreCompact","trigger":"auto"}"#,
        ),
    );
    assert_eq!(
        status(&compacted),
        204,
        "the fallback must not block the harness's compaction lifecycle: {compacted}"
    );

    // 3. The harness's own compacted transcript, orphaned.
    let after = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            &orphaned_tool_result_body(),
        ),
    );
    assert_ne!(
        status(&after),
        400,
        "an orphaned tool result must not wedge the session: {after}"
    );

    // The decisive assertion: whatever we sent upstream carried no
    // function_call_output without a matching function_call.
    let sent = upstream.requests();
    let last = sent.last().expect("a request must have reached upstream");
    let body: serde_json::Value =
        serde_json::from_str(last.split("\r\n\r\n").nth(1).expect("request body"))
            .expect("upstream body is json");
    let input = body["input"].as_array().cloned().unwrap_or_default();
    let calls: std::collections::HashSet<&str> = input
        .iter()
        .filter(|item| item["type"] == "function_call")
        .filter_map(|item| item["call_id"].as_str())
        .collect();
    let orphans = input
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .filter(|item| {
            item["call_id"]
                .as_str()
                .is_none_or(|id| !calls.contains(id))
        })
        .count();
    assert_eq!(orphans, 0, "orphaned tool result reached upstream: {body}");
    // And the result itself was preserved rather than dropped.
    assert!(
        last.contains("result-0"),
        "the tool output must survive the repair: {last}"
    );
    let _ = bridge.shutdown();
}

#[test]
fn unmatched_parallel_call_is_rejected_locally_with_safe_diagnostics() {
    let upstream =
        FakeResponses::start_with_responses(vec![Some(parallel_function_call_response(2)), None]);
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();
    let headers = [
        ("X-Claude-Code-Session-Id", "secret-session-id"),
        ("x-claude-code-agent-id", "secret-agent-id"),
    ];
    let first = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_BODY,
            &headers,
        ),
    );
    assert_eq!(status(&first), 200, "{first}");

    let malformed = split_parallel_result_body(2, false);
    let second = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            &malformed,
            &headers,
        ),
    );
    assert_eq!(status(&second), 400, "{second}");
    bridge.shutdown().unwrap();

    let upstream_requests = upstream
        .requests()
        .into_iter()
        .filter(|request| request.starts_with("POST /v1/responses HTTP/1.1"))
        .count();
    assert_eq!(
        upstream_requests, 1,
        "invalid continuation reached upstream"
    );
    let log = std::fs::read_to_string(log_path).unwrap();
    assert!(
        log.contains(r#""event":"continuation_invariant_failure""#),
        "{log}"
    );
    assert!(log.contains(r#""unmatched_call_count":2"#), "{log}");
    assert!(log.contains(r#""conversation_scope":"agent""#), "{log}");
    for forbidden in [
        "call_0",
        "call_1",
        "secret-session-id",
        "secret-agent-id",
        "missing results",
    ] {
        assert!(!log.contains(forbidden), "leaked {forbidden:?}: {log}");
    }
}

#[test]
fn second_context_failure_is_terminal_and_a_later_turn_still_works() {
    let upstream = FakeResponses::start_with_responses(vec![
        None,
        Some(context_length_failure_response()),
        Some(compact_success_response()),
        Some(context_length_failure_response()),
        Some(recovery_success_response()),
    ]);
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let first = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_STREAM_BODY,
        ),
    );
    assert_eq!(status(&first), 200, "{first}");
    let failed = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            r#"{"model":"claude-x","messages":[{"role":"user","content":"first"},{"role":"assistant","content":"bridged reply"},{"role":"user","content":"pending"}],"stream":true}"#,
        ),
    );
    assert_eq!(status(&failed), 400, "{failed}");
    assert!(failed.contains("context is too long"), "{failed}");
    assert!(!failed.contains("recovered"), "{failed}");

    let later = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            r#"{"model":"claude-x","messages":[{"role":"user","content":"independent"}],"stream":true}"#,
        ),
    );
    assert_eq!(status(&later), 200, "{later}");
    assert!(decode_chunked_body(&later).contains("recovered"), "{later}");
    let requests = upstream.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.starts_with("POST /v1/responses/compact HTTP/1.1"))
            .count(),
        1,
        "the second context failure must not compact again: {requests:#?}"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.starts_with("POST /v1/responses HTTP/1.1"))
            .count(),
        4,
        "one first turn, two bounded attempts, then one independent turn: {requests:#?}"
    );
}

#[test]
fn visible_context_failure_never_compacts_or_retries() {
    let visible_then_failed = response_with_events(
        "event: response.created\ndata: {\"type\":\"response.created\"}\n\n\
         event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"partial\"}\n\n\
         event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"type\":\"invalid_request\",\"code\":\"context_length_exceeded\"}}}\n\n",
    );
    let upstream = FakeResponses::start_with_responses(vec![
        None,
        Some(visible_then_failed),
        Some(recovery_success_response()),
    ]);
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let first = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_STREAM_BODY,
        ),
    );
    assert_eq!(status(&first), 200, "{first}");
    let second = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            r#"{"model":"claude-x","messages":[{"role":"user","content":"first"},{"role":"assistant","content":"bridged reply"},{"role":"user","content":"pending"}],"stream":true}"#,
        ),
    );
    assert_eq!(status(&second), 200, "{second}");
    let body = decode_chunked_body(&second);
    assert!(body.contains("partial"), "{body}");
    assert!(body.contains("context is too long"), "{body}");
    assert!(!body.contains("recovered"), "{body}");
    let requests = upstream.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.starts_with("POST /v1/responses HTTP/1.1"))
            .count(),
        2,
        "the visible turn must not retry: {requests:#?}"
    );
    assert!(
        !requests
            .iter()
            .any(|request| request.starts_with("POST /v1/responses/compact HTTP/1.1")),
        "the visible turn must not compact: {requests:#?}"
    );
}

/// The reported incident, reproduced at the HTTP layer.
///
/// A drained account previously reached the user as
/// `upstream provider returned status 429` with no `Retry-After`, so the
/// only reset time on screen came from the client's own separate
/// accounting -- about a different limit than the one that broke the turn.
#[test]
fn an_in_band_400_after_a_successful_turn_is_redacted_and_classified() {
    let secret = "second-turn prompt SECRET_PROMPT";
    let tool_output = "tool-output SECRET_TOOL_OUTPUT";
    let upstream_secret = "upstream-message SECRET_UPSTREAM_DETAIL";
    let failed_event = format!(
        "event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"type\":\"invalid_request\",\"code\":\"context_length_exceeded\",\"message\":\"{upstream_secret}\"}},\"request_id\":\"req_second_turn\"}}}}\n\n"
    );
    let failed_reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{failed_event}",
        failed_event.len()
    )
    .into_bytes();
    let upstream = FakeResponses::start_with_responses(vec![
        None,
        Some(failed_reply.clone()),
        Some(compact_success_response()),
        Some(failed_reply),
    ]);
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();

    let first = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_STREAM_BODY,
        ),
    );
    assert_eq!(status(&first), 200, "{first}");
    let continuation = format!(
        r#"{{"model":"claude-x","messages":[{{"role":"user","content":"{secret}"}},{{"role":"assistant","content":"done"}},{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"call_1","content":"{tool_output}"}}]}}],"stream":true}}"#
    );
    let second = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), &continuation),
    );
    bridge.shutdown().unwrap();

    assert_eq!(status(&second), 400, "{second}");
    assert!(second.contains("context is too long"), "{second}");
    let text = std::fs::read_to_string(log_path).unwrap();
    assert!(
        text.contains(r#""event":"in_band_upstream_failure""#),
        "{text}"
    );
    assert!(text.contains(r#""category":"context_length""#), "{text}");
    assert!(
        text.contains(r#""code":"context_length_exceeded""#),
        "{text}"
    );
    assert!(text.contains(r#""request_id":"req_second_turn""#), "{text}");
    assert!(text.contains(r#""phase":"continuation""#), "{text}");
    use crate::codex_pipeline::InputKind;
    let (shape, status) = text
        .lines()
        .find_map(|line| match serde_json::from_str::<Event>(line).unwrap() {
            Event::InBandUpstreamFailure {
                request_shape,
                upstream_status,
                ..
            } => Some((request_shape, upstream_status)),
            _ => None,
        })
        .expect("in-band failure event");
    assert_eq!(status, 200);
    // #3596: the failing post-compaction retry sent 1 compaction item + 1
    // repaired user message (not the stale pre-compaction replay).
    assert_eq!(shape.input_count, 2);
    assert_eq!(
        shape.input_kinds,
        std::collections::BTreeMap::from([(InputKind::Compaction, 1), (InputKind::Message, 1),])
    );
    assert!(shape.has_reasoning);
    for forbidden in [secret, tool_output, upstream_secret, "Authorization"] {
        assert!(
            !second.contains(forbidden),
            "client leaked {forbidden:?}: {second}"
        );
        assert!(
            !text.contains(forbidden),
            "log leaked {forbidden:?}: {text}"
        );
    }
}

#[test]
fn a_non_streaming_in_band_400_is_logged_and_sanitized() {
    let upstream_secret = "non-streaming SECRET_UPSTREAM_DETAIL";
    let failed_event = format!(
        "event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"type\":\"invalid_request\",\"code\":\"cyber_policy\",\"message\":\"{upstream_secret}\"}},\"request_id\":\"req_non_streaming\"}}}}\n\n"
    );
    let failed_reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{failed_event}",
        failed_event.len()
    )
    .into_bytes();
    let upstream = FakeResponses::start_with_response(Some(failed_reply));
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    bridge.shutdown().unwrap();

    assert_eq!(status(&response), 400, "{response}");
    assert!(response.contains("provider policy"), "{response}");
    assert!(!response.contains(upstream_secret), "{response}");
    let text = std::fs::read_to_string(log_path).unwrap();
    assert!(text.lines().any(|line| matches!(serde_json::from_str::<Event>(line).unwrap(), Event::InBandUpstreamFailure {category: crate::codex_sse::Category::Policy, code: Some(crate::codex_sse::ErrorCode::CyberPolicy), request_id: Some(id), upstream_status: 200, ..} if id == "req_non_streaming")));
    assert!(!text.contains(upstream_secret), "{text}");
}

#[test]
fn an_exhausted_account_answers_429_billing_error_with_a_retry_after() {
    let body = r#"{"error":{"code":"usage_limit_reached","message":"quota exhausted for acct_42","resets_in_seconds":442242}}"#;
    let reply = format!(
        "HTTP/1.1 429 Too Many Requests
Content-Type: application/json
Content-Length: {}
Connection: close

{body}",
        body.len()
    )
    .into_bytes();
    let upstream = FakeResponses::start_with_response(Some(reply));
    let mut bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );
    bridge.shutdown().unwrap();

    assert_eq!(status(&response), 429);
    assert!(
        response.starts_with("HTTP/1.1 429 Too Many Requests"),
        "the status line had no reason phrase: {response}"
    );
    assert!(
        response.contains("Retry-After: 442242"),
        "no Retry-After header: {response}"
    );
    assert!(response.contains("billing_error"), "{response}");
    assert!(response.contains("quota exhausted"), "{response}");
    // Human-readable, not a raw second count to do arithmetic on.
    assert!(response.contains("5d 2h"), "{response}");
    // The upstream body never crosses over.
    assert!(!response.contains("acct_42"), "{response}");
    // Attempted exactly once: a multi-day exhaustion is not transient.
    assert_eq!(
        upstream.requests().len(),
        1,
        "an exhausted plan was retried"
    );
}

#[test]
fn first_replayed_request_seeds_full_history_for_later_continuations() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let first_body = r#"{"model":"claude-x","messages":[{"role":"user","content":"old user"},{"role":"assistant","content":"old assistant"},{"role":"user","content":"first pending"}],"stream":false}"#;
    let first = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), first_body),
    );
    assert_eq!(status(&first), 200, "{first}");

    let second_body = r#"{"model":"claude-x","messages":[{"role":"user","content":"old user"},{"role":"assistant","content":"old assistant"},{"role":"user","content":"first pending"},{"role":"assistant","content":"bridged reply"},{"role":"user","content":"later pending"}],"stream":false}"#;
    let second = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), second_body),
    );
    assert_eq!(status(&second), 200, "{second}");

    let requests = upstream.requests();
    let body: serde_json::Value = serde_json::from_str(
        requests[1]
            .split("\r\n\r\n")
            .nth(1)
            .expect("second upstream body"),
    )
    .expect("second upstream JSON");
    let texts: Vec<_> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|item| item["content"].as_array().into_iter().flatten())
        .filter_map(|part| part["text"].as_str())
        .collect();
    assert_eq!(
        texts,
        vec![
            "old user",
            "old assistant",
            "first pending",
            "later pending"
        ],
        "the first request must seed its complete translated replay exactly once"
    );
}

#[test]
fn continuation_merges_new_developer_instruction_without_replaying_history() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let first_body = r#"{"model":"claude-x","system":"first instruction","messages":[{"role":"user","content":"old user"}],"stream":false}"#;
    assert_eq!(
        status(&request(
            bridge.socket_addr(),
            &authorized("POST", "/v1/messages", bridge.bearer_token(), first_body),
        )),
        200
    );

    let second_body = r#"{"model":"claude-x","system":"updated instruction","messages":[{"role":"user","content":"old user"},{"role":"assistant","content":"bridged reply"},{"role":"user","content":"new pending"}],"stream":false}"#;
    assert_eq!(
        status(&request(
            bridge.socket_addr(),
            &authorized("POST", "/v1/messages", bridge.bearer_token(), second_body),
        )),
        200
    );

    let requests = upstream.requests();
    let body: serde_json::Value = serde_json::from_str(
        requests[1]
            .split("\r\n\r\n")
            .nth(1)
            .expect("second upstream body"),
    )
    .expect("second upstream JSON");
    let input = body["input"].as_array().unwrap();
    assert_eq!(
        input.len(),
        2,
        "replayed display turns must not be duplicated"
    );
    assert_eq!(body["instructions"], "updated instruction");
    assert_eq!(input[0]["content"][0]["text"], "old user");
    assert_eq!(input[1]["content"][0]["text"], "new pending");
}

#[test]
fn in_band_failure_followed_by_eof_preserves_provider_classification() {
    let failed = response_with_events(
        "event: response.created\ndata: {\"type\":\"response.created\"}\n\n\
         event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"usage_limit_reached\",\"message\":\"secret account detail\"}}}\n\n",
    );
    let upstream = FakeResponses::start_with_response(Some(failed));
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );

    assert_eq!(status(&response), 429, "{response}");
    assert!(response.contains("billing_error"), "{response}");
    assert!(response.contains("quota exhausted"), "{response}");
    assert!(!response.contains("secret account detail"), "{response}");
}

#[test]
fn visible_in_band_auth_failure_marks_the_next_turn_without_replay() {
    let failed = response_with_events(
        "event: response.created\ndata: {\"type\":\"response.created\"}\n\n\
         event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"hello\"}\n\n\
         event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"invalid_token\",\"message\":\"Bearer secret-token\"}}}\n\n",
    );
    let upstream = FakeResponses::start_with_response(Some(failed));
    let config = bridged_config(&upstream);
    let marker = Arc::clone(&config.auth_recheck);
    let bridge = BridgeHandle::start(config).unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_STREAM_BODY,
        ),
    );

    assert_eq!(status(&response), 200, "{response}");
    assert!(response.contains("authentication_error"), "{response}");
    assert!(!response.contains("secret-token"), "{response}");
    assert!(lock_state(&marker).unwrap().is_some());
    assert_eq!(
        upstream.requests().len(),
        1,
        "visible output must not replay"
    );
}

#[test]
fn non_streaming_in_band_auth_failure_also_marks_the_next_turn() {
    let failed = response_with_events(
        "event: response.created\ndata: {\"type\":\"response.created\"}\n\n\
         event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"invalid_token\",\"message\":\"Bearer secret-token\"}}}\n\n",
    );
    let upstream = FakeResponses::start_with_response(Some(failed));
    let config = bridged_config(&upstream);
    let marker = Arc::clone(&config.auth_recheck);
    let bridge = BridgeHandle::start(config).unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );

    assert_eq!(status(&response), 502, "{response}");
    assert!(!response.contains("secret-token"), "{response}");
    assert!(lock_state(&marker).unwrap().is_some());
    assert_eq!(upstream.requests().len(), 1);
}

#[test]
fn marked_next_turn_forces_one_credential_recheck() {
    struct RecoveringCredentials(AtomicUsize);
    impl CredentialSource for RecoveringCredentials {
        fn resolve(&self) -> Result<crate::codex_upstream::UpstreamTarget, UpstreamError> {
            Ok(crate::codex_upstream::UpstreamTarget::new(
                "https://example.test",
                "Bearer rejected",
            ))
        }

        fn recover_after_unauthorized(
            &self,
            _rejected: &crate::codex_upstream::UpstreamTarget,
        ) -> Result<Option<crate::codex_upstream::UpstreamTarget>, UpstreamError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(Some(crate::codex_upstream::UpstreamTarget::new(
                "https://example.test",
                "Bearer recovered",
            )))
        }
    }

    let credentials = RecoveringCredentials(AtomicUsize::new(0));
    let marker = Mutex::new(Some(crate::codex_upstream::UpstreamTarget::new(
        "https://example.test",
        "Bearer rejected",
    )));
    assert!(recover_marked_credentials(&credentials, &marker).unwrap());
    assert!(lock_state(&marker).unwrap().is_none());
    assert!(!recover_marked_credentials(&credentials, &marker).unwrap());
    assert_eq!(credentials.0.load(Ordering::SeqCst), 1);
}

#[test]
fn response_incomplete_is_a_successful_max_tokens_completion() {
    let upstream = FakeResponses::start_with_response(Some(incomplete_response()));
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages", bridge.bearer_token(), PROBE_BODY),
    );

    assert_eq!(status(&response), 200, "{response}");
    let message: serde_json::Value =
        serde_json::from_str(response.split("\r\n\r\n").nth(1).expect("response body"))
            .expect("Anthropic message JSON");
    assert_eq!(message["stop_reason"], "max_tokens");
    assert_eq!(message["content"][0]["text"], "truncated");
    assert_eq!(message["usage"]["output_tokens"], 1);
}

#[test]
fn non_streaming_capacity_rejection_evicts_stale_history_after_reply() {
    let upstream = FakeResponses::start();
    let limits = HistoryLimits {
        max_conversations: 1,
        max_items_per_conversation: 1,
        max_bytes_per_conversation: 1024,
    };
    let bridge =
        BridgeHandle::start(bridged_config(&upstream).with_history_limits(limits)).unwrap();
    let first = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            r#"{"model":"claude-x","messages":[{"role":"user","content":"stale first"}],"stream":false}"#,
        ),
    );
    assert_eq!(status(&first), 200, "{first}");
    let capacity_rejected = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            r#"{"model":"claude-x","messages":[{"role":"user","content":"stale first"},{"role":"assistant","content":"bridged reply"},{"role":"user","content":"capacity turn"}],"stream":false}"#,
        ),
    );
    assert_eq!(status(&capacity_rejected), 200, "{capacity_rejected}");
    let fresh = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            r#"{"model":"claude-x","messages":[{"role":"user","content":"fresh seed"},{"role":"assistant","content":"bridged reply"},{"role":"user","content":"later pending"}],"stream":false}"#,
        ),
    );
    assert_eq!(status(&fresh), 200, "{fresh}");

    let requests = upstream.requests();
    let body: serde_json::Value = serde_json::from_str(
        requests[2]
            .split("\r\n\r\n")
            .nth(1)
            .expect("fresh upstream body"),
    )
    .expect("fresh upstream JSON");
    let texts: Vec<_> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|item| item["content"].as_array().into_iter().flatten())
        .filter_map(|part| part["text"].as_str())
        .collect();
    assert_eq!(texts, vec!["fresh seed", "bridged reply", "later pending"]);
}

#[test]
fn streaming_capacity_rejection_evicts_stale_history_after_reply() {
    let upstream = FakeResponses::start();
    let limits = HistoryLimits {
        max_conversations: 1,
        max_items_per_conversation: 1,
        max_bytes_per_conversation: 1024,
    };
    let bridge =
        BridgeHandle::start(bridged_config(&upstream).with_history_limits(limits)).unwrap();
    let first = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            r#"{"model":"claude-x","messages":[{"role":"user","content":"stale first"}],"stream":true}"#,
        ),
    );
    assert_eq!(status(&first), 200, "{first}");
    let capacity_rejected = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            r#"{"model":"claude-x","messages":[{"role":"user","content":"stale first"},{"role":"assistant","content":"bridged reply"},{"role":"user","content":"capacity turn"}],"stream":true}"#,
        ),
    );
    assert_eq!(status(&capacity_rejected), 200, "{capacity_rejected}");
    let fresh = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            r#"{"model":"claude-x","messages":[{"role":"user","content":"fresh seed"},{"role":"assistant","content":"bridged reply"},{"role":"user","content":"later pending"}],"stream":true}"#,
        ),
    );
    assert_eq!(status(&fresh), 200, "{fresh}");

    let requests = upstream.requests();
    let body: serde_json::Value = serde_json::from_str(
        requests[2]
            .split("\r\n\r\n")
            .nth(1)
            .expect("fresh upstream body"),
    )
    .expect("fresh upstream JSON");
    let texts: Vec<_> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|item| item["content"].as_array().into_iter().flatten())
        .filter_map(|part| part["text"].as_str())
        .collect();
    assert_eq!(texts, vec!["fresh seed", "bridged reply", "later pending"]);
}

#[test]
fn eof_before_response_completed_is_an_upstream_failure_and_does_not_record_history() {
    let incomplete = response_with_events(
        "event: response.created\ndata: {\"type\":\"response.created\"}\n\n\
         event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"partial\"}\n\n",
    );
    let upstream = FakeResponses::start_with_responses(vec![Some(incomplete), None]);
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let failed = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            r#"{"model":"claude-x","messages":[{"role":"user","content":"discard me"}],"stream":false}"#,
        ),
    );
    assert_eq!(status(&failed), 502, "{failed}");
    assert!(failed.contains("upstream unreachable"), "{failed}");

    let later = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            r#"{"model":"claude-x","messages":[{"role":"user","content":"keep me"}],"stream":false}"#,
        ),
    );
    assert_eq!(status(&later), 200, "{later}");
    let requests = upstream.requests();
    let body: serde_json::Value = serde_json::from_str(
        requests[1]
            .split("\r\n\r\n")
            .nth(1)
            .expect("later upstream body"),
    )
    .expect("later upstream JSON");
    assert_eq!(body["input"].as_array().unwrap().len(), 1);
    assert_eq!(body["input"][0]["content"][0]["text"], "keep me");
}

/// A typo must not be silently billed as the default model.
///
/// Since #1005 the bridge refuses `tera` itself, so the translator's
/// `SelectionError::UnknownAlias` text is no longer reachable from this
/// route -- `codex_model::tests::an_unknown_alias_names_the_valid_ones`
/// keeps that assertion. What this test pins is the bridge's own case-1
/// wording: the typo is named, and the servable IDs are listed.
#[test]
fn a_typo_of_a_model_alias_is_a_400_naming_the_servable_ids() {
    let upstream = FakeResponses::start();
    let bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            r#"{"model":"tera","messages":[{"role":"user","content":"hi"}],"stream":false}"#,
        ),
    );
    assert_eq!(status(&response), 400);
    assert!(
        response.contains("unknown clud Codex model 'tera'"),
        "{response}"
    );
    assert!(response.contains("clud-claude-codex-terra"), "{response}");
    assert!(!response.contains("clud knows the model"), "{response}");
    assert!(
        upstream.requests().is_empty(),
        "a rejected selection must not reach upstream"
    );
}

/// #1529: the advisor capability is paired (tools[] entry + anthropic-beta
/// value). On a compat route both halves must leave together, and nothing
/// else in the request may change.
#[test]
fn advisor_capability_halves_are_stripped_together() {
    let body = serde_json::json!({
        "model": "deepseek/deepseek-v4.1-flash",
        "tools": [
            {"name": "Read", "input_schema": {"type": "object"}},
            {"type": "advisor_20260301", "name": "advisor", "model": "claude-opus-4-8"}
        ],
        "messages": [{"role": "user", "content": "hi"}]
    });
    let headers = vec![
        ("x-api-key".to_string(), "k".to_string()),
        (
            "anthropic-beta".to_string(),
            "oauth-2025-04-20, advisor-tool-2026-03-01,fixture-capability".to_string(),
        ),
    ];
    let (out_body, out_headers) =
        super::strip_advisor_capability(&serde_json::to_vec(&body).unwrap(), &headers);
    let out: serde_json::Value = serde_json::from_slice(&out_body).unwrap();
    let tools = out["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "Read");
    assert_eq!(out["messages"], body["messages"]);
    assert_eq!(
        out_headers,
        vec![
            ("x-api-key".to_string(), "k".to_string()),
            (
                "anthropic-beta".to_string(),
                "oauth-2025-04-20,fixture-capability".to_string()
            ),
        ]
    );

    // Advisor-only tools and beta: both vanish entirely, never half.
    let body = serde_json::json!({
        "tools": [{"type": "advisor_20260301", "name": "advisor"}],
        "tool_choice": {"type": "auto"}
    });
    let headers = vec![(
        "anthropic-beta".to_string(),
        "advisor-tool-2026-03-01".to_string(),
    )];
    let (out_body, out_headers) =
        super::strip_advisor_capability(&serde_json::to_vec(&body).unwrap(), &headers);
    let out: serde_json::Value = serde_json::from_slice(&out_body).unwrap();
    assert!(out.get("tools").is_none());
    assert!(out.get("tool_choice").is_none());
    assert!(out_headers.is_empty());

    // A request without the advisor is forwarded byte-identical.
    let raw = br#"{"model":"m","tools":[{"name":"Read"}]}"#;
    let (out_body, _) = super::strip_advisor_capability(raw, &[]);
    assert_eq!(out_body, raw.to_vec());
}

/// Gemini names its verb in the path, so the path is the route: these pin the
/// grammar a Gemini-native client actually sends, and the ways a near-miss must
/// NOT be mistaken for a call.
#[test]
fn generate_content_route_reads_the_verb_out_of_the_path() {
    assert_eq!(
        parse_generate_content_route("/v1beta/models/claude-test:generateContent"),
        Some(GeminiCall {
            model: "claude-test",
            stream: false
        })
    );
    assert_eq!(
        parse_generate_content_route("/v1beta/models/claude-test:streamGenerateContent"),
        Some(GeminiCall {
            model: "claude-test",
            stream: true
        })
    );
    // A clud model carries its own suffix grammar, and `rsplit_once` keeps the
    // model intact even when the caller names one with a colon-free suffix.
    assert_eq!(
        parse_generate_content_route("/v1beta/models/clud-claude-sonnet@high:generateContent"),
        Some(GeminiCall {
            model: "clud-claude-sonnet@high",
            stream: false
        })
    );
}

/// Discovery hands a client `models/<id>`; generation must accept exactly that
/// spelling, or the listing advertises a name the route cannot serve.
#[test]
fn generate_content_route_accepts_the_name_discovery_advertises() {
    let entry = provider_catalog::model_by_discovery_id("clud-claude-codex-sol").expect("row");
    let name = crate::gemini_models::model_name(&entry).expect("advertised name");
    let path = format!("/v1beta/models/{name}:generateContent");
    assert_eq!(
        parse_generate_content_route(&path),
        Some(GeminiCall {
            model: "clud-claude-codex-sol",
            stream: false
        })
    );
}

#[test]
fn generate_content_route_refuses_everything_that_is_not_a_generate_call() {
    for path in [
        "/v1beta/models/",
        "/v1beta/models/:generateContent",
        "/v1beta/models/claude-test",
        "/v1beta/models/claude-test:countTokens",
        "/v1beta/models/claude-test:generateContent/extra",
        "/v1/messages",
    ] {
        assert_eq!(
            parse_generate_content_route(path),
            None,
            "{path} must not parse as a generateContent call"
        );
    }
}

/// A refusal on this route has to be readable by a Gemini client: the HTTP
/// status is preserved (retry logic keys on it) and the envelope names it.
#[test]
fn a_gemini_refusal_keeps_the_status_and_speaks_the_gemini_envelope() {
    let envelope = crate::gemini_client_ingress::render_generate_content_error(
        400,
        "candidateCount above 1 is not supported",
    );
    let parsed: serde_json::Value = serde_json::from_slice(&envelope).unwrap();
    assert_eq!(parsed["error"]["code"], 400);
    assert_eq!(parsed["error"]["status"], "INVALID_ARGUMENT");
    assert!(
        parsed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("candidateCount"),
        "{parsed}"
    );
    let throttled: serde_json::Value = serde_json::from_slice(
        &crate::gemini_client_ingress::render_generate_content_error(429, "slow down"),
    )
    .unwrap();
    assert_eq!(throttled["error"]["status"], "RESOURCE_EXHAUSTED");
    assert_eq!(throttled["error"]["code"], 429);
}

#[test]
fn codex_pre_commit_failover_verdict_classifies_route_failures_for_failover() {
    use crate::codex_pipeline::{PipelineError, ProviderFailure};
    use crate::codex_upstream::{UpstreamError, UpstreamFailure};
    use crate::route_health::RouteVerdict;

    let rate_limited = PipelineError::Upstream(UpstreamError::Status(UpstreamFailure::from_parts(
        429,
        |_| None,
        r#"{"error":{"message":"too many requests"}}"#,
        crate::route_health::MAX_COOLDOWN,
    )));
    assert_eq!(
        codex_pre_commit_failover_verdict(&rate_limited),
        Some(RouteVerdict::ProviderFault)
    );

    let gateway_outage =
        PipelineError::Upstream(UpstreamError::Status(UpstreamFailure::from_parts(
            502,
            |_| None,
            "bad gateway",
            crate::route_health::MAX_COOLDOWN,
        )));
    assert_eq!(
        codex_pre_commit_failover_verdict(&gateway_outage),
        Some(RouteVerdict::ProviderFault)
    );

    let timeout = PipelineError::Upstream(UpstreamError::Timeout);
    assert_eq!(
        codex_pre_commit_failover_verdict(&timeout),
        Some(RouteVerdict::ProviderFault)
    );

    let drained = PipelineError::Provider(ProviderFailure {
        kind: ProviderKind::BillingError,
        message: "quota".into(),
        diagnostic: None,
    });
    assert_eq!(
        codex_pre_commit_failover_verdict(&drained),
        Some(RouteVerdict::Drained)
    );

    let unauth = PipelineError::Provider(ProviderFailure {
        kind: ProviderKind::AuthenticationError,
        message: "expired".into(),
        diagnostic: None,
    });
    assert_eq!(
        codex_pre_commit_failover_verdict(&unauth),
        Some(RouteVerdict::Unauthenticated)
    );

    let malformed = PipelineError::Provider(ProviderFailure {
        kind: ProviderKind::InvalidRequestError,
        message: "bad".into(),
        diagnostic: None,
    });
    assert_eq!(codex_pre_commit_failover_verdict(&malformed), None);

    // Structured credentials classification: temporary refresh fails over as
    // ProviderFault, while arbitrary prose mentioning "temporary" stays
    // Unauthenticated.
    let temp_refresh = PipelineError::Upstream(UpstreamError::Credentials(
        CredentialFailure::RefreshTemporary,
    ));
    assert_eq!(
        codex_pre_commit_failover_verdict(&temp_refresh),
        Some(RouteVerdict::ProviderFault)
    );
    let prose_mentioning_temporary = PipelineError::Upstream(UpstreamError::Credentials(
        CredentialFailure::Other("unrelated temporary prose"),
    ));
    assert_eq!(
        codex_pre_commit_failover_verdict(&prose_mentioning_temporary),
        Some(RouteVerdict::Unauthenticated)
    );
}

#[derive(serde::Deserialize)]
struct RejectionLogLine {
    event: String,
    downstream_status: u16,
    reason: String,
    method: Option<String>,
    route: Option<String>,
}

fn parse_rejection_lines(text: &str) -> Vec<RejectionLogLine> {
    text.lines()
        .map(|line| serde_json::from_str::<RejectionLogLine>(line).unwrap())
        .collect()
}

fn unified_test_bridge_config(log_path: std::path::PathBuf) -> BridgeConfig {
    BridgeConfig::default()
        .with_unified_gateway(UnifiedGatewayConfig::new(
            Some("deepseek-test-secret".to_string()),
            true,
        ))
        .with_log_path(log_path)
}

#[test]
fn head_api_hello_probe_succeeds_without_auth_or_notable_log_in_codex_and_unified_modes() {
    let probes = [
        "HEAD /api/hello HTTP/1.1\r\nConnection: keep-alive\r\nUser-Agent: Bun/1.5.0\r\nAccept: */*\r\nHost: 127.0.0.1\r\n\r\n",
        "HEAD /api/hello?probe=1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    ];

    for (mode_name, unified) in [("codex", false), ("unified", true)] {
        let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let log_path = tmp.path().join("bridge.jsonl");
        let config = if unified {
            unified_test_bridge_config(log_path.clone())
        } else {
            BridgeConfig::default().with_log_path(log_path.clone())
        };
        let mut bridge = BridgeHandle::start(config).unwrap();

        for probe in probes {
            let response = request(bridge.socket_addr(), probe);
            assert_eq!(status(&response), 200, "{mode_name}: {response}");
            assert!(
                response.ends_with("\r\n\r\n"),
                "{mode_name}: HEAD /api/hello must return an empty body: {response}"
            );
        }

        // An authenticated HEAD /api/hello should also succeed cleanly.
        let token = bridge.bearer_token().to_string();
        let authed_probe = if unified {
            authorized_with_headers(
                "HEAD",
                "/api/hello",
                "native-claude-credential",
                "",
                &[(UNIFIED_GATEWAY_TOKEN_HEADER, &token)],
            )
        } else {
            authorized("HEAD", "/api/hello", &token, "")
        };
        let authed_response = request(bridge.socket_addr(), &authed_probe);
        assert_eq!(
            status(&authed_response),
            200,
            "{mode_name}: {authed_response}"
        );
        assert!(
            authed_response.ends_with("\r\n\r\n"),
            "{mode_name}: authenticated HEAD /api/hello must return an empty body"
        );

        let log = bridge.log.as_ref().expect("configured log");
        assert!(
            !lock_log(log).unwrap().has_notable_records(),
            "{mode_name}: HEAD /api/hello must not mark log notable"
        );
        assert!(
            !lock_log(log).unwrap().has_records(),
            "{mode_name}: HEAD /api/hello must not emit any log record"
        );
        bridge.shutdown().unwrap();
        assert!(
            !log_path.exists(),
            "{mode_name}: HEAD /api/hello must not create bridge.jsonl on disk"
        );
    }
}

#[test]
fn head_api_hello_followed_by_catalog_discovery_stays_ambient_retention() {
    let fake = FakeResponses::start();
    for (mode_name, unified) in [("codex", false), ("unified", true)] {
        let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let log_path = tmp.path().join("bridge.jsonl");
        let config = if unified {
            BridgeConfig::default()
                .with_unified_gateway(
                    UnifiedGatewayConfig::new(Some("deepseek-test-secret".to_string()), true)
                        .with_upstreams(fake.base_url.clone(), fake.base_url.clone()),
                )
                .with_log_path(log_path.clone())
        } else {
            bridged_config(&fake).with_log_path(log_path.clone())
        };
        let mut bridge = BridgeHandle::start(config).unwrap();
        let token = bridge.bearer_token().to_string();

        let hello = request(
            bridge.socket_addr(),
            "HEAD /api/hello HTTP/1.1\r\nConnection: keep-alive\r\nUser-Agent: Bun/1.5.0\r\nHost: 127.0.0.1\r\n\r\n",
        );
        assert_eq!(status(&hello), 200, "{mode_name}: {hello}");

        let models_req = if unified {
            authorized_with_headers(
                "GET",
                "/v1/models?limit=1000",
                "native-claude-credential",
                "",
                &[(UNIFIED_GATEWAY_TOKEN_HEADER, &token)],
            )
        } else {
            authorized("GET", "/v1/models?limit=1000", &token, "")
        };
        let models = request(bridge.socket_addr(), &models_req);
        assert_eq!(status(&models), 200, "{mode_name}: {models}");

        let log = bridge.log.as_ref().expect("configured log");
        assert!(
            !lock_log(log).unwrap().has_notable_records(),
            "{mode_name}: startup handshake must leave has_notable_records == false"
        );
        bridge.shutdown().unwrap();

        let text = std::fs::read_to_string(&log_path).unwrap();
        assert!(text.contains(r#""event":"catalog_advertised""#), "{text}");
        assert!(!text.contains(r#""event":"request_rejected""#), "{text}");
        assert_eq!(
            crate::gc::session_state::classify(tmp.path()),
            crate::gc::session_state::Retention::Ambient,
            "{mode_name}: startup handshake must classify as Retention::Ambient"
        );
    }
}

#[test]
fn head_api_hello_auth_boundary_rejects_wrong_credentials_methods_bodies_and_other_routes() {
    let cases: &[(&str, &str, &str, &str)] = &[
        (
            "wrong Authorization on HEAD /api/hello",
            "HEAD /api/hello HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer wrong-token\r\n\r\n",
            "HEAD",
            "hello",
        ),
        (
            "wrong X-Clud-Gateway-Token on HEAD /api/hello",
            "HEAD /api/hello HTTP/1.1\r\nHost: localhost\r\nX-Clud-Gateway-Token: wrong-token\r\n\r\n",
            "HEAD",
            "hello",
        ),
        (
            "wrong x-api-key on HEAD /api/hello",
            "HEAD /api/hello HTTP/1.1\r\nHost: localhost\r\nx-api-key: wrong-token\r\n\r\n",
            "HEAD",
            "hello",
        ),
        (
            "non-zero body on unauthenticated HEAD /api/hello",
            "HEAD /api/hello HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n\r\nbody",
            "HEAD",
            "hello",
        ),
        (
            "unauthenticated GET /api/hello",
            "GET /api/hello HTTP/1.1\r\nHost: localhost\r\n\r\n",
            "GET",
            "hello",
        ),
        (
            "unauthenticated POST /api/hello",
            "POST /api/hello HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
            "POST",
            "hello",
        ),
        (
            "unauthenticated HEAD /v1/messages",
            "HEAD /v1/messages HTTP/1.1\r\nHost: localhost\r\n\r\n",
            "HEAD",
            "messages",
        ),
        (
            "unauthenticated HEAD /healthz",
            "HEAD /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n",
            "HEAD",
            "healthz",
        ),
    ];

    for (mode_name, unified, expected_reason) in [
        ("codex", false, "bearer_mismatch"),
        ("unified", true, "gateway_token_mismatch"),
    ] {
        for (label, wire, expected_method, expected_route) in cases {
            let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
            let log_path = tmp.path().join("bridge.jsonl");
            let config = if unified {
                unified_test_bridge_config(log_path.clone())
            } else {
                BridgeConfig::default().with_log_path(log_path.clone())
            };
            let mut bridge = BridgeHandle::start(config).unwrap();
            let response = request(bridge.socket_addr(), wire);
            assert_eq!(status(&response), 401, "{mode_name} / {label}: {response}");

            let log = bridge.log.as_ref().expect("configured log");
            assert!(
                lock_log(log).unwrap().has_notable_records(),
                "{mode_name} / {label}: 401 rejection must mark log notable"
            );
            bridge.shutdown().unwrap();

            let text = std::fs::read_to_string(&log_path).unwrap();
            let lines = parse_rejection_lines(&text);
            assert_eq!(lines.len(), 1, "{mode_name} / {label}: {text}");
            assert_eq!(lines[0].event, "request_rejected");
            assert_eq!(lines[0].downstream_status, 401);
            assert_eq!(lines[0].reason, expected_reason);
            assert_eq!(lines[0].method.as_deref(), Some(*expected_method));
            assert_eq!(lines[0].route.as_deref(), Some(*expected_route));
        }
    }
}

#[test]
fn genuine_request_rejections_log_static_route_classification_without_leaking_paths_or_tokens() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(BridgeConfig::default().with_log_path(log_path.clone())).unwrap();
    let bearer = bridge.bearer_token().to_string();

    let wrong_bearer_canary = "secret-bearer-canary-3586";
    let secret_path_canary = "secret-path-canary-3586";
    let secret_query_canary = "sk-query-canary-3586";
    let custom_verb_canary = "CUSTOM_SECRET_VERB";
    let unrouted_path_canary = "unrouted-secret-path-3586";

    let requests = [
        (
            format!(
                "POST /v1/messages?beta=true HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {wrong_bearer_canary}\r\nContent-Length: 0\r\n\r\n"
            ),
            401_u16,
            "bearer_mismatch",
            "POST",
            "messages",
        ),
        (
            "POST /_clud/context/compact HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n"
                .to_string(),
            401_u16,
            "bearer_mismatch",
            "POST",
            "context_control",
        ),
        (
            "POST /v1/messages/count_tokens HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n"
                .to_string(),
            401_u16,
            "bearer_mismatch",
            "POST",
            "count_tokens",
        ),
        (
            "GET /v1/models?limit=1000 HTTP/1.1\r\nHost: localhost\r\n\r\n".to_string(),
            401_u16,
            "bearer_mismatch",
            "GET",
            "models",
        ),
        (
            format!(
                "{custom_verb_canary} /{secret_path_canary}?api_key={secret_query_canary} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {wrong_bearer_canary}\r\n\r\n"
            ),
            401_u16,
            "bearer_mismatch",
            "OTHER",
            "other",
        ),
        (
            authorized(
                "GET",
                &format!("/{unrouted_path_canary}?token={secret_query_canary}"),
                &bearer,
                "",
            ),
            404_u16,
            "unrouted_request",
            "GET",
            "other",
        ),
    ];

    for (wire, expected_status, _, _, _) in &requests {
        let response = request(bridge.socket_addr(), wire);
        assert_eq!(status(&response), *expected_status, "{response}");
    }
    bridge.shutdown().unwrap();

    let text = std::fs::read_to_string(&log_path).unwrap();
    for secret in [
        bearer.as_str(),
        wrong_bearer_canary,
        secret_path_canary,
        secret_query_canary,
        custom_verb_canary,
        unrouted_path_canary,
    ] {
        assert!(
            !text.contains(secret),
            "bridge.jsonl must never persist `{secret}`: {text}"
        );
    }

    let lines = parse_rejection_lines(&text);
    assert_eq!(lines.len(), requests.len(), "{text}");
    for (line, (_, expected_status, expected_reason, expected_method, expected_route)) in
        lines.iter().zip(requests.iter())
    {
        assert_eq!(line.event, "request_rejected");
        assert_eq!(line.downstream_status, *expected_status);
        assert_eq!(line.reason, *expected_reason);
        assert_eq!(line.method.as_deref(), Some(*expected_method));
        assert_eq!(line.route.as_deref(), Some(*expected_route));
    }
}

fn render_pipeline_error_response(error: &PipelineError) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    let mut socket = BridgeSocket::new(server, DEFAULT_HEADER_TIMEOUT);
    let trace = RequestTrace::new(None, Operation::MessagesComplete);
    write_pipeline_error(&mut socket, error, &trace, None).unwrap();
    drop(socket);
    let mut raw = Vec::new();
    client.read_to_end(&mut raw).unwrap();
    String::from_utf8(raw).unwrap()
}

#[test]
fn lock_contention_on_expired_credentials_is_503_non_terminal_refresh_temporary() {
    use crate::codex_auth::{self, SubscriptionCredentials};
    use crate::codex_upstream::subscription_upstream_error;
    use crate::file_lock::FileExt;

    let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    codex_auth::save_at(
        home.path(),
        &SubscriptionCredentials {
            access_token: "expired-access-secret".to_string(),
            refresh_token: "expired-refresh-secret".to_string(),
            account_id: Some("acct-secret".to_string()),
            email: Some("person@example.test".to_string()),
            expires_at_unix: Some(1),
        },
    )
    .unwrap();
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(home.path().join(".clud").join("codex-auth.lock"))
        .unwrap();
    lock.lock_exclusive_until(crate::sync::Deadline::after(Duration::from_secs(1)))
        .unwrap();

    let load_err =
        codex_auth::load_fresh_typed_at_with_lock_timeout(home.path(), Duration::from_millis(50))
            .unwrap_err();
    let upstream = subscription_upstream_error(&load_err);
    assert_eq!(
        upstream,
        UpstreamError::Credentials(CredentialFailure::RefreshTemporary)
    );
    assert_eq!(
        diagnostics::reason(&upstream),
        Some(Reason::RefreshTemporary)
    );

    let pipeline_err = PipelineError::Upstream(upstream);
    assert_eq!(pipeline_err.http_status(), 503);
    assert!(!pipeline_err.is_terminal_account_failure());
    let response = render_pipeline_error_response(&pipeline_err);
    assert_eq!(status(&response), 503, "{response}");
    assert!(
        !response.to_ascii_lowercase().contains("x-should-retry"),
        "transient lock contention 503 must remain retryable: {response}"
    );
    for secret in [
        "expired-access-secret",
        "expired-refresh-secret",
        "acct-secret",
    ] {
        assert!(!response.contains(secret), "{response}");
    }
}

#[test]
fn terminal_credential_502_sets_x_should_retry_false_while_refresh_temporary_stays_retryable() {
    for terminal in [
        CredentialFailure::RefreshRejected,
        CredentialFailure::CludLoginExpired,
        CredentialFailure::CodexLoginExpired,
        CredentialFailure::NoSubscriptionLogin,
        CredentialFailure::MeteredApiKeyRefused,
        CredentialFailure::Other("anything else"),
    ] {
        let error = PipelineError::Upstream(UpstreamError::Credentials(terminal));
        assert_eq!(error.http_status(), 502, "{terminal}");
        assert!(error.is_terminal_account_failure(), "{terminal}");
        assert!(
            pipeline_error_headers(&error)
                .iter()
                .any(|(k, v)| k == "x-should-retry" && v == "false"),
            "missing x-should-retry: false for {terminal}"
        );
        let response = render_pipeline_error_response(&error);
        assert_eq!(status(&response), 502, "{terminal}: {response}");
        assert!(
            response.contains("x-should-retry: false"),
            "wire response missing x-should-retry: false for {terminal}: {response}"
        );
    }

    let temporary = PipelineError::Upstream(UpstreamError::Credentials(
        CredentialFailure::RefreshTemporary,
    ));
    assert_eq!(temporary.http_status(), 503);
    assert!(!temporary.is_terminal_account_failure());
    assert!(
        !pipeline_error_headers(&temporary)
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-should-retry")),
        "REFRESH_TEMPORARY must not suppress retries"
    );
    let temp_response = render_pipeline_error_response(&temporary);
    assert_eq!(status(&temp_response), 503, "{temp_response}");
    assert!(
        !temp_response
            .to_ascii_lowercase()
            .contains("x-should-retry"),
        "wire 503 must remain retryable: {temp_response}"
    );

    let malformed = PipelineError::Upstream(UpstreamError::Credentials(
        CredentialFailure::RefreshMalformed,
    ));
    assert_eq!(malformed.http_status(), 502);
    assert!(!malformed.is_terminal_account_failure());
    assert!(
        !pipeline_error_headers(&malformed)
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-should-retry")),
        "non-terminal REFRESH_MALFORMED must not set x-should-retry: false"
    );
}

#[derive(serde::Deserialize)]
struct AnthropicErrorEnvelope {
    #[serde(rename = "type")]
    kind: String,
    error: AnthropicErrorBody,
}

#[derive(serde::Deserialize)]
struct AnthropicErrorBody {
    #[serde(rename = "type")]
    kind: String,
    message: String,
}

fn parse_error_envelope(response: &str) -> AnthropicErrorEnvelope {
    let (_, body) = response.split_once("\r\n\r\n").expect("HTTP body");
    serde_json::from_str(body).expect("JSON error envelope")
}

#[test]
fn pre_output_in_band_overloaded_error_returns_529_and_logs_overloaded_code() {
    let upstream_secret = "SECRET_OVERLOAD_UPSTREAM_PROSE";
    let failed = response_with_events(&format!(
        "event: response.created\ndata: {{\"type\":\"response.created\"}}\n\n\
         event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"code\":\"overloaded_error\",\"message\":\"{upstream_secret}\"}},\"request_id\":\"req_overload\"}}}}\n\n"
    ));
    let upstream = FakeResponses::start_with_response(Some(failed));
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_STREAM_BODY,
        ),
    );
    bridge.shutdown().unwrap();

    assert_eq!(status(&response), 529, "{response}");
    let envelope = parse_error_envelope(&response);
    assert_eq!(envelope.kind, "error");
    assert_eq!(envelope.error.kind, "overloaded_error");
    assert!(
        envelope.error.message.contains("overloaded"),
        "expected safe overload message: {}",
        envelope.error.message
    );
    assert!(!response.contains(upstream_secret), "{response}");

    let text = std::fs::read_to_string(log_path).unwrap();
    assert!(!text.contains(upstream_secret), "{text}");
    assert!(
        text.contains(r#""event":"in_band_upstream_failure""#),
        "{text}"
    );
    assert!(text.contains(r#""code":"overloaded""#), "{text}");
    assert!(text.lines().any(|line| matches!(
        serde_json::from_str::<Event>(line).unwrap(),
        Event::InBandUpstreamFailure {
            category: crate::codex_sse::Category::Throttle,
            code: Some(crate::codex_sse::ErrorCode::Overloaded),
            request_id: Some(ref id),
            upstream_status: 200,
            ..
        } if id == "req_overload"
    )));
    let failures: Vec<_> = terminal_failures(&text).collect();
    assert_eq!(failures.len(), 1, "{text}");
    assert_eq!(failures[0].downstream_status, 529);
    assert_eq!(failures[0].upstream_status, Some(200));
    assert!(!failures[0].committed);
    assert_eq!(
        failures[0].provider_kind,
        Some(ProviderKind::OverloadedError)
    );
}

#[test]
fn pre_output_in_band_server_error_returns_502_and_logs_server_error_code() {
    let upstream_secret = "SECRET_SERVER_ERROR_UPSTREAM_PROSE";
    let failed = response_with_events(&format!(
        "event: response.created\ndata: {{\"type\":\"response.created\"}}\n\n\
         event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"code\":\"server_error\",\"message\":\"{upstream_secret}\"}},\"request_id\":\"req_server_err\"}}}}\n\n"
    ));
    let upstream = FakeResponses::start_with_response(Some(failed));
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_STREAM_BODY,
        ),
    );
    bridge.shutdown().unwrap();

    assert_eq!(status(&response), 502, "{response}");
    let envelope = parse_error_envelope(&response);
    assert_eq!(envelope.kind, "error");
    assert_eq!(envelope.error.kind, "api_error");
    assert!(!response.contains(upstream_secret), "{response}");

    let text = std::fs::read_to_string(log_path).unwrap();
    assert!(!text.contains(upstream_secret), "{text}");
    assert!(
        text.contains(r#""event":"in_band_upstream_failure""#),
        "{text}"
    );
    assert!(text.contains(r#""code":"server_error""#), "{text}");
    assert!(text.lines().any(|line| matches!(
        serde_json::from_str::<Event>(line).unwrap(),
        Event::InBandUpstreamFailure {
            category: crate::codex_sse::Category::Provider,
            code: Some(crate::codex_sse::ErrorCode::ServerError),
            request_id: Some(ref id),
            upstream_status: 200,
            ..
        } if id == "req_server_err"
    )));
    let failures: Vec<_> = terminal_failures(&text).collect();
    assert_eq!(failures.len(), 1, "{text}");
    assert_eq!(failures[0].downstream_status, 502);
    assert_eq!(failures[0].upstream_status, Some(200));
    assert!(!failures[0].committed);
    assert_eq!(failures[0].provider_kind, Some(ProviderKind::Generic));
}

#[test]
fn error_type_for_and_http_status_preserve_provider_kind_distinctions() {
    let cases = [
        (ProviderKind::BillingError, 429, "billing_error"),
        (ProviderKind::RateLimitError, 429, "rate_limit_error"),
        (
            ProviderKind::InvalidRequestError,
            400,
            "invalid_request_error",
        ),
        (ProviderKind::OverloadedError, 529, "overloaded_error"),
        // Upstream auth failures stay HTTP 502 / api_error so the local
        // bridge bearer is not blamed for dead upstream credentials.
        (ProviderKind::AuthenticationError, 502, "api_error"),
        (ProviderKind::Generic, 502, "api_error"),
    ];
    for (kind, expected_status, expected_type) in cases {
        let error = PipelineError::Provider(ProviderFailure {
            kind,
            message: "safe".into(),
            diagnostic: None,
        });
        assert_eq!(error.http_status(), expected_status, "{kind}");
        assert_eq!(error_type_for(&error), expected_type, "{kind}");
    }
    let overloaded = PipelineError::Provider(ProviderFailure {
        kind: ProviderKind::OverloadedError,
        message: "overloaded".into(),
        diagnostic: None,
    });
    assert_eq!(
        codex_pre_commit_failover_verdict(&overloaded),
        Some(RouteVerdict::ProviderFault)
    );
}

#[derive(serde::Deserialize)]
struct CountTokensErrorResponse {
    error: AnthropicErrorBody,
}

#[derive(serde::Deserialize)]
struct AmbientBridgeLogLine {
    ts_ms: u64,
    event: String,
    downstream_status: Option<u16>,
}

fn parse_ambient_bridge_lines(text: &str) -> Vec<AmbientBridgeLogLine> {
    text.lines()
        .map(|line| serde_json::from_str::<AmbientBridgeLogLine>(line).unwrap())
        .collect()
}

#[test]
fn codex_count_tokens_404_is_ambient_and_keeps_log_non_notable() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(BridgeConfig::default().with_log_path(log_path.clone())).unwrap();
    let token = bridge.bearer_token().to_string();

    let response = request(
        bridge.socket_addr(),
        &authorized("POST", "/v1/messages/count_tokens", &token, "{}"),
    );
    assert_eq!(status(&response), 404, "{response}");
    let (_, body) = response.split_once("\r\n\r\n").expect("HTTP body");
    let parsed: CountTokensErrorResponse =
        serde_json::from_str(body).expect("documented DD-043 JSON error body");
    assert_eq!(parsed.error.kind, "not_found_error");
    assert_eq!(
        parsed.error.message,
        "token counting is not supported by the Codex bridge"
    );

    let log = bridge.log.as_ref().expect("configured log");
    assert!(
        !lock_log(log).unwrap().has_notable_records(),
        "DD-043 count_tokens 404 in Codex mode must not mark BridgeLog notable"
    );
    bridge.shutdown().unwrap();

    let text = std::fs::read_to_string(&log_path).unwrap();
    assert!(!text.contains(r#""event":"request_rejected""#), "{text}");
    let lines = parse_ambient_bridge_lines(&text);
    assert_eq!(lines.len(), 1, "{text}");
    assert!(lines[0].ts_ms > 0, "{text}");
    assert_eq!(lines[0].event, "token_counting_unsupported");
    assert_eq!(lines[0].downstream_status, Some(404));
    assert_eq!(
        crate::gc::session_state::classify(tmp.path()),
        crate::gc::session_state::Retention::Ambient,
        "Codex count_tokens 404 alone must retain as Retention::Ambient"
    );
}

#[test]
fn unified_synthetic_count_tokens_404_is_ambient_and_keeps_log_non_notable() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge = BridgeHandle::start(unified_test_bridge_config(log_path.clone())).unwrap();
    let token = bridge.bearer_token().to_string();

    let models = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "GET",
            "/v1/models?limit=1000",
            "native-claude-credential",
            "",
            &[(UNIFIED_GATEWAY_TOKEN_HEADER, &token)],
        ),
    );
    assert_eq!(status(&models), 200, "{models}");

    let response = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages/count_tokens",
            "native-claude-credential",
            r#"{"model":"clud-claude-kimi-k3","messages":[{"role":"user","content":"hi"}]}"#,
            &[(UNIFIED_GATEWAY_TOKEN_HEADER, &token)],
        ),
    );
    assert_eq!(status(&response), 404, "{response}");
    let (_, body) = response.split_once("\r\n\r\n").expect("HTTP body");
    let parsed: CountTokensErrorResponse =
        serde_json::from_str(body).expect("documented DD-043 JSON error body");
    assert_eq!(parsed.error.kind, "not_found_error");
    assert_eq!(
        parsed.error.message,
        "token counting is not supported for this unified provider route"
    );

    let log = bridge.log.as_ref().expect("configured log");
    assert!(
        !lock_log(log).unwrap().has_notable_records(),
        "DD-043 count_tokens 404 in Unified mode must not mark BridgeLog notable"
    );
    bridge.shutdown().unwrap();

    let text = std::fs::read_to_string(&log_path).unwrap();
    assert!(!text.contains(r#""event":"request_rejected""#), "{text}");
    let lines = parse_ambient_bridge_lines(&text);
    let count_tokens_lines: Vec<_> = lines
        .iter()
        .filter(|line| line.event == "token_counting_unsupported")
        .collect();
    assert_eq!(count_tokens_lines.len(), 1, "{text}");
    assert!(count_tokens_lines[0].ts_ms > 0, "{text}");
    assert_eq!(count_tokens_lines[0].downstream_status, Some(404));
    assert_eq!(
        crate::gc::session_state::classify(tmp.path()),
        crate::gc::session_state::Retention::Ambient,
        "catalog_advertised + token_counting_unsupported must retain as Retention::Ambient"
    );
}

/// #3585 RED -> GREEN: a 5,000-item turn failing with `context_length_exceeded`
/// must produce a bounded `in_band_upstream_failure` line (<= 2,048 bytes), and
/// 20 repeated failures must stay well below BridgeLog's 1 MiB cap without
/// emitting `truncated`.
#[test]
fn in_band_context_length_failures_with_5000_inputs_stay_bounded_and_never_truncate() {
    let failed_event = "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"type\":\"invalid_request\",\"code\":\"context_length_exceeded\",\"message\":\"too many tokens\"},\"request_id\":\"req_huge_5000\"}}\n\n";
    let failed_reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{failed_event}",
        failed_event.len()
    )
    .into_bytes();
    let upstream = FakeResponses::start_with_response(Some(failed_reply));
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();

    // 1,000 cycles x 5 items = 5,000 Responses input items:
    // 3,000 Message + 1,000 FunctionCall + 1,000 FunctionCallOutput.
    let mut messages = Vec::with_capacity(5_000);
    for idx in 0..1_000 {
        messages.push(serde_json::json!({"role": "user", "content": "u"}));
        messages.push(serde_json::json!({
            "role": "assistant",
            "content": [{"type": "tool_use", "id": format!("call_{idx}"), "name": "t", "input": {}}]
        }));
        messages.push(serde_json::json!({
            "role": "user",
            "content": [{"type": "tool_result", "tool_use_id": format!("call_{idx}"), "content": "ok"}]
        }));
        messages.push(serde_json::json!({"role": "assistant", "content": "a"}));
        messages.push(serde_json::json!({"role": "user", "content": "u"}));
    }
    let body = serde_json::json!({
        "model": "claude-x",
        "messages": messages,
        "stream": true,
    })
    .to_string();

    for attempt in 0..20 {
        let response = request(
            bridge.socket_addr(),
            &authorized("POST", "/v1/messages", bridge.bearer_token(), &body),
        );
        assert_eq!(status(&response), 400, "attempt {attempt}: {response}");
    }
    bridge.shutdown().unwrap();

    let text = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        !text.contains(r#""event":"truncated""#),
        "20 repeated 5,000-item failures must not truncate BridgeLog (size={} bytes)",
        text.len()
    );
    assert!(
        text.len() < crate::bridge_log::DEFAULT_MAX_BYTES / 4,
        "20 repeated failures must stay well below 1 MiB, got {} bytes",
        text.len()
    );

    let in_band_lines: Vec<&str> = text
        .lines()
        .filter(|line| line.contains(r#""event":"in_band_upstream_failure""#))
        .collect();
    assert_eq!(in_band_lines.len(), 20, "expected 20 in-band failure lines");
    use crate::codex_pipeline::InputKind;
    let expected_kinds = std::collections::BTreeMap::from([
        (InputKind::Message, 3_000),
        (InputKind::FunctionCall, 1_000),
        (InputKind::FunctionCallOutput, 1_000),
    ]);
    for (idx, line) in in_band_lines.iter().enumerate() {
        assert!(
            line.len() <= 2_048,
            "in_band_upstream_failure line #{idx} exceeded 2,048 bytes: {} bytes",
            line.len()
        );
        match serde_json::from_str::<Event>(line).unwrap() {
            Event::InBandUpstreamFailure {
                request_shape,
                code,
                ..
            } => {
                assert_eq!(
                    code,
                    Some(crate::codex_sse::ErrorCode::ContextLengthExceeded)
                );
                assert_eq!(request_shape.input_count, 5_000);
                assert_eq!(request_shape.input_kinds, expected_kinds);
            }
            other => panic!("unexpected parsed event for line #{idx}: {other:?}"),
        }
    }
}

#[test]
fn pre_output_permanent_in_band_400s_emit_x_should_retry_false_streaming_and_non_streaming() {
    let secret = "SECRET_PERMANENT_400_UPSTREAM_PROSE";
    let cases = [
        (
            "cyber_policy",
            format!(r#"{{"code":"cyber_policy","message":"{secret}"}}"#),
        ),
        (
            "model_not_found",
            format!(r#"{{"code":"model_not_found","message":"{secret}"}}"#),
        ),
        (
            "invalid_request",
            format!(r#"{{"type":"invalid_request","message":"{secret}"}}"#),
        ),
    ];

    for (label, error_json) in cases {
        for (mode, request_body) in [
            ("streaming", PROBE_STREAM_BODY),
            ("non_streaming", PROBE_BODY),
        ] {
            let failed = response_with_events(&format!(
                "event: response.created\ndata: {{\"type\":\"response.created\"}}\n\n\
                 event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"error\":{error_json},\"request_id\":\"req_{label}\"}}}}\n\n"
            ));
            let upstream = FakeResponses::start_with_response(Some(failed));
            let mut bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
            let response = request(
                bridge.socket_addr(),
                &authorized("POST", "/v1/messages", bridge.bearer_token(), request_body),
            );
            bridge.shutdown().unwrap();

            assert_eq!(status(&response), 400, "{label}/{mode}: {response}");
            let (headers, _) = response.split_once("\r\n\r\n").expect("HTTP headers");
            assert!(
                headers
                    .to_ascii_lowercase()
                    .contains("x-should-retry: false"),
                "{label}/{mode}: missing x-should-retry: false header: {headers}"
            );
            let envelope = parse_error_envelope(&response);
            assert_eq!(envelope.kind, "error", "{label}/{mode}");
            assert_eq!(
                envelope.error.kind, "invalid_request_error",
                "{label}/{mode}"
            );
            assert!(
                !response.contains(secret),
                "{label}/{mode}: leaked upstream prose: {response}"
            );
            if label == "cyber_policy" {
                assert!(
                    envelope.error.message.contains("provider policy")
                        && envelope.error.message.contains("not retryable")
                        && envelope.error.message.contains("cyber_policy")
                        && envelope.error.message.contains("--claude"),
                    "{label}/{mode}: unexpected policy message: {}",
                    envelope.error.message
                );
            }
        }
    }
}

/// #3585 RED -> GREEN: repeated requests with the same Anthropic model emit
/// exactly one `model_substituted` line per `(requested, served)` pair per
/// bridge instance, while a different requested model emits a new line.
#[test]
fn model_substituted_is_deduplicated_per_pair_per_bridge() {
    #[derive(serde::Deserialize)]
    struct LoggedModelSub {
        event: String,
        requested: Option<String>,
        served: Option<String>,
    }

    let upstream = FakeResponses::start();
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let config = bridged_config(&upstream)
        .with_default_model(Some(ModelSpec::parse("sol@xhigh").unwrap()))
        .with_log_path(log_path.clone());
    let mut bridge = BridgeHandle::start(config.clone()).unwrap();

    let opus_body = PROBE_BODY.replace("claude-x", "claude-opus-5-5");
    for i in 0..10 {
        let response = request(
            bridge.socket_addr(),
            &authorized("POST", "/v1/messages", bridge.bearer_token(), &opus_body),
        );
        assert_eq!(status(&response), 200, "opus request #{i}: {response}");
    }
    let sonnet_body = PROBE_BODY.replace("claude-x", "claude-sonnet-4-5");
    for i in 0..2 {
        let response = request(
            bridge.socket_addr(),
            &authorized("POST", "/v1/messages", bridge.bearer_token(), &sonnet_body),
        );
        assert_eq!(status(&response), 200, "sonnet request #{i}: {response}");
    }
    bridge.shutdown().unwrap();

    let text = std::fs::read_to_string(&log_path).unwrap();
    let subs: Vec<LoggedModelSub> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<LoggedModelSub>(line).ok())
        .filter(|rec| rec.event == "model_substituted")
        .collect();
    assert_eq!(
        subs.len(),
        2,
        "expected 2 unique model_substituted lines:\n{text}"
    );
    assert_eq!(
        subs.iter()
            .filter(|rec| {
                rec.requested.as_deref() == Some("claude-opus-5-5")
                    && rec.served.as_deref() == Some("gpt-6-sol@xhigh")
            })
            .count(),
        1,
        "{text}"
    );
    assert_eq!(
        subs.iter()
            .filter(|rec| {
                rec.requested.as_deref() == Some("claude-sonnet-4-5")
                    && rec.served.as_deref() == Some("gpt-6-sol@xhigh")
            })
            .count(),
        1,
        "{text}"
    );
    let log = bridge.log.as_ref().expect("configured log");
    assert!(!lock_log(log).unwrap().has_notable_records(), "{text}");

    // A second bridge instance started from a cloned config gets its own dedup set.
    let second_log_path = tmp.path().join("bridge-2.jsonl");
    let mut second_bridge =
        BridgeHandle::start(config.with_log_path(second_log_path.clone())).unwrap();
    let response = request(
        second_bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            second_bridge.bearer_token(),
            &opus_body,
        ),
    );
    assert_eq!(status(&response), 200, "{response}");
    second_bridge.shutdown().unwrap();
    let second_text = std::fs::read_to_string(&second_log_path).unwrap();
    assert_eq!(
        second_text
            .lines()
            .filter(|line| line.contains(r#""event":"model_substituted""#))
            .count(),
        1,
        "cloned config must not share dedup state across bridge instances:\n{second_text}"
    );
}

/// #3585 RED -> GREEN: repeated queued accepts emit `admission_acquired` with
/// `wait_ms` without emitting a duplicate back-to-back `admission_queued` line.
#[test]
fn repeated_queued_accepts_omit_redundant_admission_queued_lines() {
    #[derive(serde::Deserialize)]
    struct AdmissionRecord {
        event: String,
        wait_ms: Option<u64>,
    }

    let (admitted_tx, admitted_rx) = std::sync::mpsc::sync_channel(4);
    let upstream = FakeResponses::start();
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge = BridgeHandle::start(
        BridgeConfig {
            max_concurrency: 1,
            header_timeout: Duration::from_secs(5),
            ..bridged_config(&upstream)
        }
        .with_request_hold(Duration::from_millis(120))
        .with_admission_notifier(admitted_tx)
        .with_log_path(log_path.clone()),
    )
    .unwrap();
    let addr = bridge.socket_addr();
    let token = bridge.bearer_token().to_owned();

    let first_token = token.clone();
    let first = thread::spawn(move || {
        request(
            addr,
            &authorized("POST", "/v1/messages", &first_token, PROBE_BODY),
        )
    });
    admitted_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("first request admitted");

    let mut queued = Vec::new();
    for _ in 0..3 {
        let tok = token.clone();
        queued.push(thread::spawn(move || {
            request(addr, &authorized("POST", "/v1/messages", &tok, PROBE_BODY))
        }));
    }

    assert_eq!(status(&first.join().unwrap()), 200);
    for worker in queued {
        assert_eq!(status(&worker.join().unwrap()), 200);
    }
    bridge.shutdown().unwrap();

    let text = std::fs::read_to_string(&log_path).unwrap_or_default();
    let records: Vec<AdmissionRecord> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<AdmissionRecord>(line).ok())
        .collect();
    let queued_count = records
        .iter()
        .filter(|rec| rec.event == "admission_queued")
        .count();
    let acquired: Vec<&AdmissionRecord> = records
        .iter()
        .filter(|rec| rec.event == "admission_acquired")
        .collect();
    assert_eq!(
        queued_count, 0,
        "must not emit redundant back-to-back admission_queued lines:\n{text}"
    );
    assert!(
        acquired.len() >= 2,
        "expected repeated admission_acquired records, got {}:\n{text}",
        acquired.len()
    );
    assert!(
        acquired.iter().all(|rec| rec.wait_ms.is_some()),
        "every admission_acquired must carry wait_ms:\n{text}"
    );
    let log = bridge.log.as_ref().expect("configured log");
    assert!(!lock_log(log).unwrap().has_notable_records(), "{text}");
}

/// #3585: the per-bridge `model_substituted` deduplication set is bounded so
/// even a caller cycling through unbounded distinct model IDs cannot flood
/// memory or `bridge.jsonl`.
#[test]
fn model_substituted_dedup_set_caps_distinct_pairs() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let log: SharedBridgeLog = Arc::new(Mutex::new(BridgeLog::new(log_path.clone())));
    let seen = Mutex::new(HashSet::new());

    for idx in 0..(MAX_RECORDED_MODEL_SUBSTITUTIONS + 10) {
        let requested = format!("claude-opus-{idx}");
        record_model_substitution(Some(&log), &seen, &requested, "gpt-6-sol@xhigh");
        // Repeating the same pair must never log a second time.
        record_model_substitution(Some(&log), &seen, &requested, "gpt-6-sol@xhigh");
    }
    lock_log(&log).unwrap().flush();

    let text = std::fs::read_to_string(&log_path).unwrap();
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| line.contains(r#""event":"model_substituted""#))
        .collect();
    assert_eq!(lines.len(), MAX_RECORDED_MODEL_SUBSTITUTIONS, "{text}");
    assert_eq!(
        lock_state(&seen).unwrap().len(),
        MAX_RECORDED_MODEL_SUBSTITUTIONS
    );
}

#[test]
fn pipeline_error_headers_sets_x_should_retry_false_on_permanent_400s_not_transients() {
    use crate::codex_pipeline::ContinuationInvariantFailure;
    use crate::codex_translate::TranslateError;
    use std::collections::BTreeMap;

    let has_no_retry = |error: &PipelineError| {
        pipeline_error_headers(error)
            .iter()
            .any(|(k, v)| k == "x-should-retry" && v == "false")
    };
    let has_any_retry_header = |error: &PipelineError| {
        pipeline_error_headers(error)
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-should-retry"))
    };

    // Permanent client-request pipeline errors must emit x-should-retry: false.
    let permanent_cases = vec![
        PipelineError::Provider(ProviderFailure {
            kind: ProviderKind::InvalidRequestError,
            message: "policy".into(),
            diagnostic: None,
        }),
        PipelineError::Translate(TranslateError::Invalid("bad request".into())),
        PipelineError::ContinuationInvariant(Box::new(ContinuationInvariantFailure {
            input_count: 2,
            input_kinds: BTreeMap::new(),
            function_call_count: 1,
            function_call_output_count: 0,
            unmatched_call_count: 1,
            orphaned_output_count: 0,
            source: "test",
        })),
    ];
    for error in &permanent_cases {
        assert_eq!(error.http_status(), 400, "{error:?}");
        assert!(
            has_no_retry(error),
            "missing x-should-retry: false: {error:?}"
        );
    }

    // Non-transient upstream HTTP 400/403/404/413/422 statuses must emit x-should-retry: false.
    for (code, body) in [
        (400, r#"{"error":{"code":"invalid_request"}}"#),
        (403, r#"{"error":{"code":"forbidden"}}"#),
        (404, r#"{"error":{"code":"model_not_found"}}"#),
        (404, r#"{"detail":"Not Found"}"#),
        (413, r#"{"error":{"code":"payload_too_large"}}"#),
        (422, r#"{"error":{"code":"unprocessable"}}"#),
    ] {
        let failure = UpstreamFailure::from_parts(code, |_| None, body, Duration::from_secs(8));
        let error = PipelineError::Upstream(UpstreamError::Status(failure));
        assert!(
            has_no_retry(&error),
            "expected x-should-retry: false for upstream HTTP {code} ({body})"
        );
    }

    // Retryable transient failures must NOT emit x-should-retry: false.
    for kind in [
        ProviderKind::RateLimitError,
        ProviderKind::OverloadedError,
        ProviderKind::Generic,
    ] {
        let error = PipelineError::Provider(ProviderFailure {
            kind,
            message: "transient".into(),
            diagnostic: None,
        });
        assert!(
            !has_any_retry_header(&error),
            "transient provider failure {kind} must stay retryable"
        );
    }

    let rate_limited = UpstreamFailure::from_parts(
        429,
        |name| (name == "retry-after").then(|| "5".to_string()),
        r#"{"error":{"code":"rate_limit_exceeded"}}"#,
        Duration::from_secs(8),
    );
    let rate_limit_err = PipelineError::Upstream(UpstreamError::Status(rate_limited));
    assert!(!has_any_retry_header(&rate_limit_err));
    assert!(
        pipeline_error_headers(&rate_limit_err)
            .iter()
            .any(|(k, v)| k == "Retry-After" && v == "5"),
        "Retry-After must be preserved on transient 429"
    );

    let generic_502 =
        UpstreamFailure::from_parts(502, |_| None, "Bad Gateway", Duration::from_secs(8));
    let generic_502_err = PipelineError::Upstream(UpstreamError::Status(generic_502));
    assert!(!has_any_retry_header(&generic_502_err));

    // Exhausted 429 keeps both x-should-retry: false and Retry-After.
    let exhausted = UpstreamFailure::from_parts(
        429,
        |name| (name == "retry-after").then(|| "7".to_string()),
        r#"{"error":{"code":"usage_limit_reached","resets_in_seconds":7}}"#,
        Duration::from_secs(8),
    );
    let exhausted_err = PipelineError::Upstream(UpstreamError::Status(exhausted));
    assert!(has_no_retry(&exhausted_err));
    assert!(
        pipeline_error_headers(&exhausted_err)
            .iter()
            .any(|(k, v)| k == "Retry-After" && v == "7"),
        "Retry-After must be preserved on exhausted 429"
    );
}

#[test]
fn pre_output_transient_in_band_failures_do_not_emit_x_should_retry_false() {
    for (code, expected_status) in [("rate_limit_exceeded", 429), ("server_error", 502)] {
        let failed = response_with_events(&format!(
            "event: response.created\ndata: {{\"type\":\"response.created\"}}\n\n\
             event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"code\":\"{code}\",\"message\":\"transient\"}}}}}}\n\n"
        ));
        let upstream = FakeResponses::start_with_response(Some(failed));
        let mut bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
        let response = request(
            bridge.socket_addr(),
            &authorized(
                "POST",
                "/v1/messages",
                bridge.bearer_token(),
                PROBE_STREAM_BODY,
            ),
        );
        bridge.shutdown().unwrap();

        assert_eq!(status(&response), expected_status, "{code}: {response}");
        let (headers, _) = response.split_once("\r\n\r\n").expect("HTTP headers");
        assert!(
            !headers.to_ascii_lowercase().contains("x-should-retry"),
            "{code}: transient failure must not set x-should-retry: {headers}"
        );
    }
}

#[test]
fn pre_commit_retry_resets_parser_and_translator_state_3593() {
    let partial = concat!(
        "event: response.created\ndata: {\"type\":\"response.created\"}\n\n",
        "data: {\"type\":\"truncated_partial_line",
    );
    let attempt_1 = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{partial}\r\n",
        partial.len()
    )
    .into_bytes();
    let attempt_2 = response_with_events(concat!(
        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"recovered \"}\n\n",
        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"cleanly\"}\n\n",
        "event: response.output_text.done\ndata: {\"type\":\"response.output_text.done\",\"output_index\":0,\"content_index\":0}\n\n",
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n",
    ));
    let upstream = FakeResponses::start_with_responses(vec![Some(attempt_1), Some(attempt_2)]);
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_STREAM_BODY,
        ),
    );
    bridge.shutdown().unwrap();

    assert_eq!(status(&response), 200, "{response}");
    assert_eq!(upstream.requests().len(), 2);
    let body = decode_chunked_body(&response);
    assert_eq!(
        body.matches("event: message_start\n").count(),
        1,
        "must emit exactly one message_start: {body}"
    );
    assert!(
        body.contains("recovered "),
        "first delta must not be corrupted by attempt 1 partial line: {body}"
    );
    assert!(body.contains("cleanly"), "{body}");
    assert!(!body.contains("truncated_partial_line"), "{body}");
}

#[test]
fn pre_commit_premature_eof_retries_within_budget_and_logs_premature_eof_3593() {
    let attempt_1 =
        response_with_events("event: response.created\ndata: {\"type\":\"response.created\"}\n\n");
    let attempt_2 = recovery_success_response();
    let upstream = FakeResponses::start_with_responses(vec![Some(attempt_1), Some(attempt_2)]);
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_STREAM_BODY,
        ),
    );
    bridge.shutdown().unwrap();

    assert_eq!(status(&response), 200, "{response}");
    assert_eq!(upstream.requests().len(), 2);
    let body = decode_chunked_body(&response);
    assert_eq!(body.matches("event: message_start\n").count(), 1, "{body}");
    assert!(body.contains("recovered"), "{body}");

    let text = std::fs::read_to_string(log_path).unwrap();
    assert!(
        text.contains(r#""event":"upstream_attempt""#)
            && text.contains(r#""reason":"premature_eof""#)
            && text.contains(r#""decision":"retry""#),
        "expected upstream_attempt retry with reason=premature_eof: {text}"
    );
    assert!(
        text.lines().any(|line| matches!(
            serde_json::from_str::<Event>(line).unwrap(),
            Event::UpstreamAttempt {
                reason: Some(Reason::PrematureEof),
                decision: diagnostics::Decision::Retry,
                ..
            }
        )),
        "expected typed UpstreamAttempt with Reason::PrematureEof and Decision::Retry: {text}"
    );
    assert_eq!(terminal_failures(&text).count(), 0, "{text}");
}

#[test]
fn post_commit_premature_eof_stops_without_retrying_and_logs_premature_eof_3593() {
    let attempt_1 = response_with_events(concat!(
        "event: response.created\ndata: {\"type\":\"response.created\"}\n\n",
        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"partial visible output\"}\n\n",
    ));
    let upstream = FakeResponses::start_with_responses(vec![
        Some(attempt_1),
        Some(recovery_success_response()),
    ]);
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();
    let response = request(
        bridge.socket_addr(),
        &authorized(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_STREAM_BODY,
        ),
    );
    bridge.shutdown().unwrap();

    assert_eq!(status(&response), 200, "{response}");
    assert_eq!(
        upstream.requests().len(),
        1,
        "post-commit premature EOF must not retry"
    );
    let body = decode_chunked_body(&response);
    assert!(body.contains("partial visible output"), "{body}");
    assert!(
        body.contains("event: error\n"),
        "post-commit premature EOF must emit opaque SSE error frame: {body}"
    );

    let text = std::fs::read_to_string(log_path).unwrap();
    assert!(
        text.contains(r#""event":"pipeline_failure""#)
            && text.contains(r#""committed":true"#)
            && text.contains(r#""reason":"premature_eof""#),
        "expected committed pipeline_failure with reason=premature_eof: {text}"
    );
    let failures: Vec<_> = terminal_failures(&text).collect();
    assert_eq!(failures.len(), 1, "{text}");
    assert!(failures[0].committed);
    assert_eq!(failures[0].downstream_status, 200);
    assert_eq!(failures[0].trace.attempt, 1);
    assert_eq!(failures[0].reason, Some(Reason::PrematureEof));
    assert!(
        text.lines().any(|line| matches!(
            serde_json::from_str::<Event>(line).unwrap(),
            Event::UpstreamAttempt {
                reason: Some(Reason::PrematureEof),
                decision: diagnostics::Decision::Stop,
                ..
            }
        )),
        "expected typed UpstreamAttempt with Reason::PrematureEof and Decision::Stop: {text}"
    );
}

fn assert_in_band_compact_404_log(text: &str, secrets: &[&str]) {
    for secret in secrets {
        assert!(!text.contains(secret), "bridge log leaked {secret}: {text}");
    }
    let failures: Vec<_> = terminal_failures(text).collect();
    assert_eq!(failures.len(), 1, "{text}");
    let failure = &failures[0];
    assert_eq!(failure.downstream_status, 400);
    assert_eq!(failure.upstream_status, Some(200));
    assert_eq!(
        failure.provider_kind,
        Some(ProviderKind::InvalidRequestError)
    );
    assert!(!failure.committed);
    let request_id = failure.trace.bridge_request_id.as_str();

    assert!(
        text.lines().any(|line| matches!(
            serde_json::from_str::<Event>(line).unwrap(),
            Event::UpstreamAttempt {
                ref trace,
                upstream_endpoint: crate::codex_upstream::UpstreamEndpoint::ResponsesCompact,
                budget: 1,
                decision: diagnostics::Decision::Stop,
                ..
            } if trace.bridge_request_id == request_id
                && trace.attempt == 1
                && line.contains(r#""upstream_status":404"#)
                && line.contains(r#""cf_ray":"ray_compact_404-SJC""#)
                && line.contains(r#""x_request_id":null"#)
                && line.contains(r#""detail":"upstream_not_found""#)
        )),
        "expected responses_compact upstream_attempt sharing bridge_request_id={request_id}: {text}"
    );
    assert!(
        text.lines().any(|line| matches!(
            serde_json::from_str::<Event>(line).unwrap(),
            Event::CompactRecoveryFailed {
                ref trace,
                ref conversation_scope,
                ..
            } if trace.bridge_request_id == request_id
                && conversation_scope == "main"
                && line.contains(r#""upstream_status":404"#)
                && line.contains(r#""cf_ray":"ray_compact_404-SJC""#)
                && line.contains(r#""detail":"upstream_not_found""#)
        )),
        "expected compact_recovery_failed sharing bridge_request_id={request_id}: {text}"
    );
    assert!(
        text.lines().any(|line| matches!(
            serde_json::from_str::<Event>(line).unwrap(),
            Event::InBandUpstreamFailure {
                ref bridge_request_id,
                code: Some(crate::codex_sse::ErrorCode::ContextLengthExceeded),
                category: crate::codex_sse::Category::ContextLength,
                request_id: Some(ref upstream_req_id),
                upstream_status: 200,
                ..
            } if bridge_request_id == request_id && upstream_req_id == "req_ctx_sse_3590"
        )),
        "expected triggering in_band_upstream_failure sharing bridge_request_id={request_id}: {text}"
    );
    assert!(
        text.lines().any(|line| matches!(
            serde_json::from_str::<Event>(line).unwrap(),
            Event::ContextRecovery {
                ref trace,
                ref conversation_scope,
                report,
            } if trace.bridge_request_id == request_id
                && conversation_scope == "main"
                && report.outcome == crate::codex_pipeline::ContextRecoveryOutcome::CompactFailed
                && report.history_items_before > 0
                && report.compact_items_after == 0
                && report.retry_input_count == 0
        )),
        "expected context_recovery(compact_failed) sharing bridge_request_id={request_id}: {text}"
    );
}

#[test]
fn in_band_context_length_exceeded_with_compact_404_returns_400_and_traces_compact_attempt() {
    let prompt_secret = "SECRET_PROMPT_3590";
    let sse_secret = "SECRET_UPSTREAM_SSE_PROSE_3590";
    let compact_secret = "SECRET_COMPACT_BODY_3590";
    let sse_ctx_exceeded = response_with_events(&format!(
        "event: response.created\ndata: {{\"type\":\"response.created\"}}\n\n\
         event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"type\":\"invalid_request\",\"code\":\"context_length_exceeded\",\"message\":\"{sse_secret}\"}},\"request_id\":\"req_ctx_sse_3590\"}}}}\n\n"
    ));
    let compact_404_body = format!(r#"{{"detail":"Not Found {compact_secret}"}}"#);
    let compact_404 = format!(
        "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\ncf-ray: ray_compact_404-SJC\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{compact_404_body}",
        compact_404_body.len()
    )
    .into_bytes();
    let upstream = FakeResponses::start_with_responses(vec![
        Some(canonical_compaction_reply()),
        Some(sse_ctx_exceeded),
        Some(compact_404),
        Some(recovery_success_response()),
    ]);
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();
    let headers = [("X-Claude-Code-Session-Id", "session-compact-404-3590")];

    let first = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_STREAM_BODY,
            &headers,
        ),
    );
    assert_eq!(status(&first), 200, "{first}");

    let continuation = format!(
        r#"{{"model":"claude-x","messages":[{{"role":"user","content":"{prompt_secret}"}},{{"role":"assistant","content":"bridged reply"}},{{"role":"user","content":"pending"}}],"stream":true}}"#
    );
    let second = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            &continuation,
            &headers,
        ),
    );
    assert_eq!(status(&second), 400, "{second}");
    assert!(second.contains("invalid_request_error"), "{second}");
    assert!(second.contains("context is too long"), "{second}");
    for secret in [prompt_secret, sse_secret, compact_secret] {
        assert!(!second.contains(secret), "leaked {secret}: {second}");
    }

    let third = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            r#"{"model":"claude-x","messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"bridged reply"},{"role":"user","content":"after compact 404"}],"stream":true}"#,
            &headers,
        ),
    );
    assert_eq!(status(&third), 200, "{third}");
    assert!(decode_chunked_body(&third).contains("recovered"), "{third}");
    bridge.shutdown().unwrap();

    let requests = upstream.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.starts_with("POST /v1/responses/compact HTTP/1.1"))
            .count(),
        1,
        "{requests:#?}"
    );
    let last_request = requests.last().expect("third turn request");
    assert!(
        last_request.contains("rs_canonical"),
        "canonical history must survive failed compact recovery: {last_request}"
    );
    let text = std::fs::read_to_string(log_path).unwrap();
    assert_in_band_compact_404_log(&text, &[prompt_secret, sse_secret, compact_secret]);
}

fn assert_http_400_compact_failure_case(
    label: &str,
    compact_replies: Vec<Vec<u8>>,
    expected_compact_attempts: u32,
    expected_compact_marker: &str,
) {
    let ctx_400_body = r#"{"error":{"type":"invalid_request","code":"context_length_exceeded","message":"SECRET_HTTP_400_PROSE"}}"#;
    let ctx_400 = format!(
        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nx-request-id: req_ctx_http_400\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ctx_400_body}",
        ctx_400_body.len()
    )
    .into_bytes();
    let mut responses = vec![Some(canonical_compaction_reply()), Some(ctx_400)];
    responses.extend(compact_replies.into_iter().map(Some));
    let upstream = FakeResponses::start_with_responses(responses);
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();
    let session = format!("session-http400-{label}");
    let headers = [("X-Claude-Code-Session-Id", session.as_str())];

    let first = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            PROBE_BODY,
            &headers,
        ),
    );
    assert_eq!(status(&first), 200, "{label}: {first}");

    let continuation = r#"{"model":"claude-x","messages":[{"role":"user","content":"first"},{"role":"assistant","content":"bridged reply"},{"role":"user","content":"pending"}],"stream":false}"#;
    let second = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            continuation,
            &headers,
        ),
    );
    bridge.shutdown().unwrap();

    assert_eq!(status(&second), 400, "{label}: {second}");
    assert!(
        second.contains("invalid_request_error"),
        "{label}: {second}"
    );
    assert!(second.contains("context is too long"), "{label}: {second}");
    assert!(second.contains("req_ctx_http_400"), "{label}: {second}");
    assert!(
        !second.contains("SECRET_HTTP_400_PROSE"),
        "{label}: {second}"
    );

    let text = std::fs::read_to_string(log_path).unwrap();
    assert_http_400_compact_failure_log(
        label,
        &text,
        expected_compact_attempts,
        expected_compact_marker,
    );
}

fn assert_http_400_compact_failure_log(
    label: &str,
    text: &str,
    expected_compact_attempts: u32,
    expected_compact_marker: &str,
) {
    assert!(!text.contains("SECRET_HTTP_400_PROSE"), "{label}: {text}");
    let failures: Vec<_> = terminal_failures(text).collect();
    assert_eq!(failures.len(), 1, "{label}: {text}");
    assert_eq!(failures[0].downstream_status, 400, "{label}: {text}");
    assert_eq!(failures[0].upstream_status, Some(400), "{label}: {text}");
    let request_id = failures[0].trace.bridge_request_id.as_str();

    let compact_attempts: Vec<_> = text
        .lines()
        .filter_map(|line| match serde_json::from_str::<Event>(line).unwrap() {
            Event::UpstreamAttempt {
                trace,
                upstream_endpoint: crate::codex_upstream::UpstreamEndpoint::ResponsesCompact,
                ..
            } if trace.bridge_request_id == request_id => {
                assert!(line.contains(expected_compact_marker), "{label}: {line}");
                Some(trace.attempt)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        compact_attempts,
        (1..=expected_compact_attempts).collect::<Vec<_>>(),
        "{label}: {text}"
    );
    assert!(
        text.lines().any(|line| matches!(
            serde_json::from_str::<Event>(line).unwrap(),
            Event::CompactRecoveryFailed { ref trace, .. }
                if trace.bridge_request_id == request_id
                    && line.contains(expected_compact_marker)
        )),
        "{label}: expected compact_recovery_failed: {text}"
    );
    assert!(
        text.lines().any(|line| matches!(
            serde_json::from_str::<Event>(line).unwrap(),
            Event::UpstreamAttempt {
                ref trace,
                upstream_endpoint: crate::codex_upstream::UpstreamEndpoint::Responses,
                ..
            } if trace.bridge_request_id == request_id
                && line.contains(r#""upstream_status":400"#)
        )),
        "{label}: expected triggering responses 400 attempt: {text}"
    );
}

#[test]
fn http_400_context_length_exceeded_with_compact_404_503_and_malformed_returns_400() {
    let compact_404_body = r#"{"detail":"Not Found"}"#;
    let compact_404 = format!(
        "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\ncf-ray: ray_http400_c404-SJC\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{compact_404_body}",
        compact_404_body.len()
    )
    .into_bytes();
    let compact_503 = || {
        b"HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nRetry-After: 0\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_vec()
    };
    let compact_malformed = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 14\r\nConnection: close\r\n\r\nnot valid json".to_vec();

    assert_http_400_compact_failure_case(
        "compact-404",
        vec![compact_404],
        1,
        r#""upstream_status":404"#,
    );
    // #3591 classifies 503 as Transient, so `compact()` retries up to its
    // clamped 3-attempt cap before surfacing the triggering 400.
    assert_http_400_compact_failure_case(
        "compact-503",
        vec![compact_503(), compact_503(), compact_503()],
        3,
        r#""upstream_status":503"#,
    );
    assert_http_400_compact_failure_case(
        "compact-malformed",
        vec![compact_malformed],
        1,
        r#""kind":"compact_malformed""#,
    );
}

#[derive(serde::Deserialize)]
struct AnthropicErrorEnvelope3596 {
    #[serde(rename = "type")]
    envelope_type: String,
    error: AnthropicErrorDetail3596,
}

#[derive(serde::Deserialize)]
struct AnthropicErrorDetail3596 {
    #[serde(rename = "type")]
    error_type: String,
    message: String,
}

fn assert_context_length_400_contract(response: &str, label: &str, secret: &str) {
    assert_eq!(status(response), 400, "{label}: {response}");
    let (headers, body) = response.split_once("\r\n\r\n").expect("HTTP response");
    assert!(
        headers
            .lines()
            .any(|line| line.eq_ignore_ascii_case("x-should-retry: false")),
        "{label}: missing x-should-retry: false in headers:\n{headers}"
    );
    let parsed: AnthropicErrorEnvelope3596 = serde_json::from_str(body)
        .unwrap_or_else(|err| panic!("{label}: bad JSON ({err}): {body}"));
    assert_eq!(parsed.envelope_type, "error", "{label}: {body}");
    assert_eq!(
        parsed.error.error_type, "invalid_request_error",
        "{label}: {body}"
    );
    assert!(
        parsed.error.message.contains("prompt is too long"),
        "{label}: missing 'prompt is too long': {}",
        parsed.error.message
    );
    assert!(
        parsed.error.message.contains("context is too long"),
        "{label}: missing 'context is too long': {}",
        parsed.error.message
    );
    assert!(
        !parsed.error.message.contains(secret),
        "{label}: leaked secret in message: {}",
        parsed.error.message
    );
}

#[test]
fn context_length_exceeded_client_contract_for_in_band_and_http_400_streaming_and_non_streaming() {
    let secret = "SECRET_CONTEXT_OVERFLOW_PROSE_3596";
    let in_band_reply = response_with_events(&format!(
        "event: response.created\ndata: {{\"type\":\"response.created\"}}\n\n\
         event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"type\":\"invalid_request\",\"code\":\"context_length_exceeded\",\"message\":\"{secret}\"}},\"request_id\":\"req_inband_3596\"}}}}\n\n"
    ));
    let http_400_body = format!(
        r#"{{"error":{{"type":"invalid_request","code":"context_length_exceeded","message":"{secret}"}}}}"#
    );
    let http_400_reply = format!(
        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nx-request-id: req_http400_3596\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{http_400_body}",
        http_400_body.len()
    )
    .into_bytes();

    for (label, reply, stream) in [
        ("in-band-streaming", in_band_reply.clone(), true),
        ("in-band-non-streaming", in_band_reply, false),
        ("http400-streaming", http_400_reply.clone(), true),
        ("http400-non-streaming", http_400_reply, false),
    ] {
        let upstream = FakeResponses::start_with_response(Some(reply));
        let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let log_path = tmp.path().join("bridge.jsonl");
        let mut bridge =
            BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();
        let body = format!(
            r#"{{"model":"claude-x","messages":[{{"role":"user","content":"single oversized turn"}}],"stream":{stream}}}"#
        );
        let response = request(
            bridge.socket_addr(),
            &authorized("POST", "/v1/messages", bridge.bearer_token(), &body),
        );
        bridge.shutdown().unwrap();

        assert_context_length_400_contract(&response, label, secret);
        assert_eq!(
            upstream
                .requests()
                .iter()
                .filter(|r| r.starts_with("POST /v1/responses/compact HTTP/1.1"))
                .count(),
            0,
            "{label}: single-turn empty history has no compactable prior prefix"
        );
        let text = std::fs::read_to_string(&log_path).unwrap();
        assert!(!text.contains(secret), "{label}: log leaked secret: {text}");
        let failures: Vec<_> = terminal_failures(&text).collect();
        assert_eq!(failures.len(), 1, "{label}: {text}");
        let req_id = failures[0].trace.bridge_request_id.as_str();
        assert!(
            text.lines().any(|line| matches!(
                serde_json::from_str::<Event>(line).unwrap(),
                Event::ContextRecovery {
                    ref trace,
                    report,
                    ..
                } if trace.bridge_request_id == req_id
                    && report.outcome
                        == crate::codex_pipeline::ContextRecoveryOutcome::SkippedEmptyPrefix
                    && report.history_items_before == 0
                    && report.compact_items_after == 0
                    && report.retry_input_count == 0
            )),
            "{label}: expected skipped_empty_prefix context_recovery correlated by {req_id}: {text}"
        );
    }
}

#[test]
fn empty_history_pre_output_context_failure_compacts_prior_prefix_and_retries_once() {
    let upstream = FakeResponses::start_with_responses(vec![
        Some(context_length_failure_response()),
        Some(compact_success_response()),
        Some(recovery_success_response()),
        Some(recovery_success_response()),
    ]);
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();
    let session = [("X-Claude-Code-Session-Id", "session-empty-history-3596")];

    let replay = r#"{"model":"claude-x","messages":[{"role":"user","content":"turn-one"},{"role":"assistant","content":"reply-one"},{"role":"user","content":"turn-two"},{"role":"assistant","content":"reply-two"},{"role":"user","content":"pending-turn"}],"stream":true}"#;
    let first = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            replay,
            &session,
        ),
    );
    assert_eq!(status(&first), 200, "{first}");
    let body = decode_chunked_body(&first);
    assert!(body.contains("recovered"), "{body}");
    assert!(!body.contains("context is too long"), "{body}");

    let follow_up = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            r#"{"model":"claude-x","messages":[{"role":"user","content":"turn-one"},{"role":"assistant","content":"reply-one"},{"role":"user","content":"turn-two"},{"role":"assistant","content":"reply-two"},{"role":"user","content":"pending-turn"},{"role":"assistant","content":"recovered"},{"role":"user","content":"after-recovery"}],"stream":true}"#,
            &session,
        ),
    );
    assert_eq!(status(&follow_up), 200, "{follow_up}");
    bridge.shutdown().unwrap();

    let requests = upstream.requests();
    let compact_reqs: Vec<_> = requests
        .iter()
        .filter(|r| r.starts_with("POST /v1/responses/compact HTTP/1.1"))
        .collect();
    assert_eq!(compact_reqs.len(), 1, "{requests:#?}");
    assert!(compact_reqs[0].contains("turn-one"), "{}", compact_reqs[0]);
    assert!(compact_reqs[0].contains("reply-two"), "{}", compact_reqs[0]);
    assert!(
        !compact_reqs[0].contains("pending-turn"),
        "pending suffix must not be compacted into prior prefix: {}",
        compact_reqs[0]
    );

    let response_reqs: Vec<_> = requests
        .iter()
        .filter(|r| r.starts_with("POST /v1/responses HTTP/1.1"))
        .collect();
    assert_eq!(response_reqs.len(), 3, "{requests:#?}");
    assert!(
        response_reqs[1].contains("cmp_recovered"),
        "retry must use installed compacted history: {}",
        response_reqs[1]
    );
    assert!(
        response_reqs[1].contains("pending-turn"),
        "retry must preserve pending suffix: {}",
        response_reqs[1]
    );
    assert!(
        !response_reqs[1].contains("turn-one"),
        "retry must not replay pre-compaction turns: {}",
        response_reqs[1]
    );
    assert!(
        response_reqs[2].contains("cmp_recovered"),
        "subsequent turn must reuse installed compacted history: {}",
        response_reqs[2]
    );

    let text = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        !text.contains("turn-one") && !text.contains("pending-turn"),
        "telemetry must contain counts and enums only, zero content: {text}"
    );
    assert!(
        text.lines().any(|line| matches!(
            serde_json::from_str::<Event>(line).unwrap(),
            Event::ContextRecovery {
                ref trace,
                ref conversation_scope,
                report,
            } if !trace.bridge_request_id.is_empty()
                && conversation_scope == "main"
                && report.outcome
                    == crate::codex_pipeline::ContextRecoveryOutcome::CompactedSucceeded
                && report.history_items_before == 4
                && report.compact_items_after == 1
                && report.retry_input_count == 2
        )),
        "expected compacted_succeeded context_recovery event: {text}"
    );
}

#[test]
fn empty_history_pre_output_context_failure_with_trailing_tool_pair_backs_up_split_and_recovers() {
    let upstream = FakeResponses::start_with_responses(vec![
        Some(context_length_failure_response()),
        Some(compact_success_response()),
        Some(recovery_success_response()),
    ]);
    let mut bridge = BridgeHandle::start(bridged_config(&upstream)).unwrap();
    let session = [("X-Claude-Code-Session-Id", "session-empty-tool-pair-3596")];
    let replay = r#"{"model":"claude-x","messages":[{"role":"user","content":"old-user"},{"role":"assistant","content":"old-assistant"},{"role":"assistant","content":[{"type":"tool_use","id":"call_tail","name":"lookup","input":{}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_tail","content":"tail-output"}]}],"stream":true}"#;

    let response = request(
        bridge.socket_addr(),
        &authorized_with_headers(
            "POST",
            "/v1/messages",
            bridge.bearer_token(),
            replay,
            &session,
        ),
    );
    bridge.shutdown().unwrap();

    assert_eq!(status(&response), 200, "{response}");
    assert!(decode_chunked_body(&response).contains("recovered"));
    let requests = upstream.requests();
    let compact = requests
        .iter()
        .find(|r| r.starts_with("POST /v1/responses/compact HTTP/1.1"))
        .expect("compact request");
    assert!(compact.contains("old-user"), "{compact}");
    assert!(!compact.contains("call_tail"), "{compact}");
    let retry = requests
        .iter()
        .rfind(|r| r.starts_with("POST /v1/responses HTTP/1.1"))
        .expect("retry request");
    assert!(retry.contains("cmp_recovered"), "{retry}");
    assert!(retry.contains("call_tail"), "{retry}");
    assert!(retry.contains("tail-output"), "{retry}");
}

#[test]
fn post_compaction_retry_failure_logs_actual_shape_and_blocks_recompaction_loop() {
    let secret = "SECRET_RECOMPACT_PROSE_3596";
    let failed_reply = response_with_events(&format!(
        "event: response.created\ndata: {{\"type\":\"response.created\"}}\n\n\
         event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"type\":\"invalid_request\",\"code\":\"context_length_exceeded\",\"message\":\"{secret}\"}},\"request_id\":\"req_retry_fail_3596\"}}}}\n\n"
    ));
    let upstream = FakeResponses::start_with_responses(vec![
        Some(canonical_compaction_reply()),
        Some(failed_reply.clone()),
        Some(compact_success_response()),
        Some(failed_reply.clone()),
        Some(failed_reply.clone()),
        // Turn 3 succeeds, adding new uncompacted turns; Turn 4 overflows and compacts again.
        Some(canonical_compaction_reply()),
        Some(failed_reply),
        Some(compact_success_response()),
        Some(recovery_success_response()),
    ]);
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log_path = tmp.path().join("bridge.jsonl");
    let mut bridge =
        BridgeHandle::start(bridged_config(&upstream).with_log_path(log_path.clone())).unwrap();
    let session = [("X-Claude-Code-Session-Id", "session-recompact-3596")];
    let send = |body: &str| {
        request(
            bridge.socket_addr(),
            &authorized_with_headers(
                "POST",
                "/v1/messages",
                bridge.bearer_token(),
                body,
                &session,
            ),
        )
    };

    let turn1 = send(PROBE_STREAM_BODY);
    assert_eq!(status(&turn1), 200, "{turn1}");

    let oversized = r#"{"model":"claude-x","messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"bridged reply"},{"role":"user","content":"oversized-pending"}],"stream":true}"#;
    let turn2 = send(oversized);
    assert_context_length_400_contract(&turn2, "turn2-after-compact", secret);

    let turn2_retry = send(oversized);
    assert_context_length_400_contract(&turn2_retry, "turn2-identical-retry", secret);

    // Subsequent successful turn clears the anti-recompaction guard.
    let turn3 = send(
        r#"{"model":"claude-x","messages":[{"role":"user","content":"smaller-turn"}],"stream":true}"#,
    );
    assert_eq!(status(&turn3), 200, "{turn3}");

    let turn4 = send(
        r#"{"model":"claude-x","messages":[{"role":"user","content":"smaller-turn"},{"role":"assistant","content":"bridged reply"},{"role":"user","content":"overflow-after-success"}],"stream":true}"#,
    );
    assert_eq!(status(&turn4), 200, "{turn4}");
    assert!(decode_chunked_body(&turn4).contains("recovered"));
    bridge.shutdown().unwrap();

    let requests = upstream.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.starts_with("POST /v1/responses/compact HTTP/1.1"))
            .count(),
        2,
        "one compact on turn2, zero on turn2_retry, then one on turn4 after turn3 succeeded: {requests:#?}"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.starts_with("POST /v1/responses HTTP/1.1"))
            .count(),
        7,
        "turn1 + turn2(2) + turn2_retry(1) + turn3(1) + turn4(2): {requests:#?}"
    );

    let text = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        !text.contains(secret) && !text.contains("oversized-pending"),
        "telemetry must not leak secrets or user prompt text: {text}"
    );
    assert_recompaction_telemetry(&text);
}

fn assert_recompaction_telemetry(text: &str) {
    use crate::codex_pipeline::{ContextRecoveryOutcome, InputKind};

    let in_band: Vec<_> = text
        .lines()
        .filter_map(|line| match serde_json::from_str::<Event>(line).unwrap() {
            Event::InBandUpstreamFailure {
                bridge_request_id,
                request_shape,
                ..
            } => Some((bridge_request_id, request_shape)),
            _ => None,
        })
        .collect();
    assert_eq!(in_band.len(), 2, "{text}");

    let expected_compacted_kinds =
        std::collections::BTreeMap::from([(InputKind::Compaction, 1), (InputKind::Message, 1)]);
    assert_eq!(in_band[0].1.input_count, 2, "{:?}", in_band[0].1);
    assert_eq!(in_band[0].1.input_kinds, expected_compacted_kinds);
    assert_eq!(in_band[1].1.input_count, 2, "{:?}", in_band[1].1);
    assert_eq!(in_band[1].1.input_kinds, expected_compacted_kinds);

    let recoveries: Vec<_> = text
        .lines()
        .filter_map(|line| match serde_json::from_str::<Event>(line).unwrap() {
            Event::ContextRecovery { trace, report, .. } => Some((trace.bridge_request_id, report)),
            _ => None,
        })
        .collect();
    assert_eq!(recoveries.len(), 3, "{text}");

    // Turn 2: compacted 3 items -> 1 item, retried with 2 items, retry failed.
    assert_eq!(recoveries[0].0, in_band[0].0);
    assert_eq!(
        recoveries[0].1.outcome,
        ContextRecoveryOutcome::CompactedRetryFailed
    );
    assert_eq!(recoveries[0].1.history_items_before, 3);
    assert_eq!(recoveries[0].1.compact_items_after, 1);
    assert_eq!(recoveries[0].1.retry_input_count, 2);

    // Turn 2 identical retry: skipped already-compacted history without calling /compact.
    assert_eq!(recoveries[1].0, in_band[1].0);
    assert_eq!(
        recoveries[1].1.outcome,
        ContextRecoveryOutcome::SkippedAlreadyCompacted
    );
    assert_eq!(recoveries[1].1.history_items_before, 1);
    assert_eq!(recoveries[1].1.compact_items_after, 0);
    assert_eq!(recoveries[1].1.retry_input_count, 0);

    // Turn 4: after turn 3 succeeded (history grew to 4 items), compaction succeeded.
    assert_eq!(
        recoveries[2].1.outcome,
        ContextRecoveryOutcome::CompactedSucceeded
    );
    assert_eq!(recoveries[2].1.history_items_before, 4);
    assert_eq!(recoveries[2].1.compact_items_after, 1);
    assert_eq!(recoveries[2].1.retry_input_count, 2);
}
