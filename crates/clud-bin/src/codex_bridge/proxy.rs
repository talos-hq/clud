//! Unified Anthropic proxy forwarding, streaming relay, and stall reporting.

use super::*;

pub(super) fn proxy_request_model(body: &[u8]) -> String {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|request| {
            request
                .get("model")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "unknown".to_string())
}

pub(super) struct UnifiedAnthropicProxyRequest<'a> {
    pub(super) config: &'a BridgeConfig,
    pub(super) conversations: &'a ConversationStore,
    pub(super) conversation_key: &'a ConversationKey,
    pub(super) route: ConversationRoute,
    pub(super) selected_route: ConversationRoute,
    pub(super) base_url: &'a str,
    pub(super) path: &'a str,
    pub(super) body: &'a [u8],
    pub(super) headers: &'a [(String, String)],
    pub(super) injected_api_key: Option<&'a str>,
    pub(super) idle_timeout: Duration,
    pub(super) shutdown: &'a AtomicBool,
    pub(super) probe: bool,
    pub(super) cache_health: &'a SharedCacheHealth,
    pub(super) status_usage: &'a SharedStatusUsage,
    pub(super) redaction: Option<&'a SharedSession>,
    pub(super) chat: Option<ChatTranslation<'a>>,
}

fn anthropic_usage_provider(route: ConversationRoute) -> AnthropicUsageProvider {
    match route {
        ConversationRoute::Claude => AnthropicUsageProvider::Claude,
        ConversationRoute::DeepSeek => AnthropicUsageProvider::DeepSeek,
        ConversationRoute::Kimi => AnthropicUsageProvider::Kimi,
        ConversationRoute::OpenRouter => AnthropicUsageProvider::OpenRouter,
        ConversationRoute::Codex => unreachable!("Codex does not use the Anthropic proxy"),
    }
}

fn finish_proxy_heartbeat(
    heartbeat: Option<crate::cache_heartbeat::Flight<'_>>,
    outcome: &ProxyOutcome,
    req: &UnifiedAnthropicProxyRequest<'_>,
    body: &[u8],
    headers: &[(String, String)],
) {
    let Some(flight) = heartbeat else {
        return;
    };
    let succeeded = matches!(outcome, ProxyOutcome::Committed { status } if *status < 400);
    let target = succeeded
        .then(|| {
            heartbeat_replay(
                req.base_url,
                req.path,
                body,
                headers,
                req.injected_api_key,
                req.redaction,
            )
        })
        .flatten();
    let _ = flight.finish(target, Instant::now());
}

pub(super) fn serve_unified_anthropic_proxy(
    stream: &mut BridgeSocket,
    req: UnifiedAnthropicProxyRequest<'_>,
) -> ProxyOutcome {
    let managed_headers = match standalone_claude_headers(req.config, req.route, req.headers) {
        Ok(headers) => headers,
        Err(()) => {
            return write_missing_upstream_credential_error(stream, req.chat, req.idle_timeout)
        }
    };
    let headers = managed_headers.as_deref().unwrap_or(req.headers);
    let provider = anthropic_usage_provider(req.route);
    let cached_body = ingress_cached_body(req.body, req.route, req.chat);
    let body = cached_body.as_deref().unwrap_or(req.body);
    let model = proxy_request_model(body);
    // #1529: the advisor is an Anthropic server tool that no compat upstream
    // runs. Its two halves travel together or not at all.
    let stripped;
    let (body, headers) = if req.route == ConversationRoute::Claude {
        (body, headers)
    } else {
        stripped = strip_advisor_capability(body, headers);
        (stripped.0.as_slice(), stripped.1.as_slice())
    };
    let mut outcome = ProxyOutcome::local(500);
    // #2046: compat routes get an out-of-band cache heartbeat while idle.
    let heartbeat = (req.route != ConversationRoute::Claude && req.path == "/v1/messages")
        .then(crate::cache_heartbeat::shared)
        .flatten()
        .and_then(|beats| beats.begin(&req.conversation_key.id, Instant::now()).ok());
    let routed = with_conversation_history(
        req.conversations,
        req.cache_health,
        req.status_usage,
        None,
        &req.conversation_key.id,
        |history| {
            // Automatic descent and recovery retain the caller's route epoch.
            let route_changed = history.enter_route(req.selected_route);
            sync_cache_boundary(
                req.cache_health,
                req.status_usage,
                &req.conversation_key.id,
                history.boundary_epoch(),
            );
            if route_changed {
                clear_terminal_failure_notice(req.status_usage);
            }
            let mut usage = StreamingUsage::new(provider);
            outcome = serve_anthropic_proxy(
                stream,
                AnthropicProxyTarget {
                    base_url: req.base_url,
                    path: req.path,
                    injected_api_key: req.injected_api_key,
                    redaction: req.redaction,
                    chat: req.chat,
                    sanitize_errors: req.config.standalone_client_auth,
                    sockets: req
                        .config
                        .standalone_client_auth
                        .then_some(&req.config.standalone_upstreams),
                    status_usage: req.status_usage,
                },
                body,
                headers,
                req.idle_timeout,
                req.shutdown,
                req.probe,
                &mut usage,
            );
            if req.path == "/v1/messages"
                && matches!(outcome, ProxyOutcome::Committed { status } if status < 400)
            {
                record_proxy_commit_and_usage(
                    history,
                    req.status_usage,
                    provider,
                    &model,
                    body,
                    usage,
                );
            }
            Ok(())
        },
    );
    finish_proxy_heartbeat(heartbeat, &outcome, &req, body, headers);
    if let Err(error) = routed {
        return ProxyOutcome::local(write_history_error(stream, error, None));
    }
    outcome
}

pub(super) fn write_missing_upstream_credential_error(
    stream: &mut BridgeSocket,
    chat: Option<ChatTranslation<'_>>,
    idle_timeout: Duration,
) -> ProxyOutcome {
    // A served caller's credential problem is reported in the shape its
    // client speaks; an OpenAI chat caller cannot parse the Anthropic
    // envelope.
    if let Some(chat) = chat {
        return write_client_error(
            stream,
            chat.dialect,
            503,
            "the served backend has no usable upstream credential",
            idle_timeout,
        );
    }
    let _ = write_bridge_error(stream, 503);
    ProxyOutcome::local(503)
}

pub(super) fn record_proxy_commit_and_usage(
    history: &mut crate::codex_history::ConversationHistory,
    status_usage: &SharedStatusUsage,
    provider: AnthropicUsageProvider,
    model: &str,
    body: &[u8],
    usage: StreamingUsage,
) {
    retain_proxy_replay(history, body);
    if let Some(usage) = usage.finish() {
        publish_status_usage(status_usage, provider, model, usage, "unavailable");
    }
}

/// Remember visible proxy turns that are absent from the canonical Codex log.
pub(super) fn retain_proxy_replay(
    history: &mut crate::codex_history::ConversationHistory,
    body: &[u8],
) {
    if history.is_empty() {
        return;
    }
    if let Ok(replay) = crate::codex_translate::history_replay(
        body,
        history.failed_turn(),
        history.proxy_replay_start(),
    ) {
        history.record_proxy_turn(replay.anchor, replay.replay_end);
    }
}

/// #2046: what the cache heartbeat replays: the request exactly as this hop
/// sent it upstream (forwarded headers, injected credential, same body).
/// #2552: the heartbeat replays the bytes the upstream actually received.
/// Redaction tokens are stable for the session, so this matches the real
/// prefix; replaying the raw body would warm the wrong prefix and send the
/// secrets upstream. A body that cannot be redacted gets no heartbeat.
pub(super) fn heartbeat_replay(
    base_url: &str,
    path: &str,
    body: &[u8],
    headers: &[(String, String)],
    injected_api_key: Option<&str>,
    redaction: Option<&SharedSession>,
) -> Option<crate::cache_heartbeat::Target> {
    let sent = redact_request(body, redaction).ok()?;
    Some(heartbeat_target(
        base_url,
        path,
        &sent,
        headers,
        injected_api_key,
    ))
}

pub(super) fn heartbeat_target(
    base_url: &str,
    path: &str,
    body: &[u8],
    headers: &[(String, String)],
    injected_api_key: Option<&str>,
) -> crate::cache_heartbeat::Target {
    let mut sent: Vec<(String, String)> = headers
        .iter()
        .filter(|(name, _)| proxy_forwards_header(name, injected_api_key.is_some()))
        .cloned()
        .collect();
    if let Some(api_key) = injected_api_key {
        sent.push(("Authorization".to_string(), format!("Bearer {api_key}")));
    }
    crate::cache_heartbeat::Target {
        url: format!("{}{path}", base_url.trim_end_matches('/')),
        headers: sent,
        body: body.to_vec(),
    }
}

/// Tool type of Anthropic's server-side advisor (#1529).
pub(super) const ADVISOR_TOOL_TYPE_PREFIX: &str = "advisor_";
/// `anthropic-beta` token that pairs with the advisor tool entry (#1529).
pub(super) const ADVISOR_BETA_PREFIX: &str = "advisor-tool-";

/// Remove the advisor capability from a request bound for an
/// Anthropic-compatible, non-Claude upstream (#1529).
///
/// The capability is paired: an `advisor_*` entry in `tools[]` plus an
/// `advisor-tool-*` value in `anthropic-beta`. Claude Code's gateway contract
/// says the feature only turns off quietly when both halves are absent
/// together; forwarding either half alone to OpenRouter/DeepSeek/Kimi yields a
/// hard 400 and disables `/advisor` for the session. No compat upstream runs
/// the advisor loop, so both halves are always stripped together. A body that
/// does not parse is forwarded untouched (the upstream owns that error), and
/// the header half is still dropped because it can never be honoured here.
pub(super) fn strip_advisor_capability(
    body: &[u8],
    headers: &[(String, String)],
) -> (Vec<u8>, Vec<(String, String)>) {
    let mut body_out = body.to_vec();
    if let Ok(mut request) = serde_json::from_slice::<serde_json::Value>(body) {
        if let Some(tools) = request
            .get_mut("tools")
            .and_then(serde_json::Value::as_array_mut)
        {
            let before = tools.len();
            tools.retain(|tool| {
                !tool
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|kind| kind.starts_with(ADVISOR_TOOL_TYPE_PREFIX))
            });
            if tools.len() != before {
                if tools.is_empty() {
                    if let Some(object) = request.as_object_mut() {
                        object.remove("tools");
                        object.remove("tool_choice");
                    }
                }
                body_out = serde_json::to_vec(&request).unwrap_or(body_out);
            }
        }
    }
    let headers_out = headers
        .iter()
        .filter_map(|(name, value)| {
            if !name.eq_ignore_ascii_case("anthropic-beta") {
                return Some((name.clone(), value.clone()));
            }
            let kept: Vec<&str> = value
                .split(',')
                .map(str::trim)
                .filter(|token| !token.is_empty() && !token.starts_with(ADVISOR_BETA_PREFIX))
                .collect();
            (!kept.is_empty()).then(|| (name.clone(), kept.join(",")))
        })
        .collect();
    (body_out, headers_out)
}

/// Unified token counting has one Anthropic-compatible contract: ordinary
/// Claude model IDs proxy upstream, while synthetic provider routes return an
/// explicit 404 so Claude Code falls back to its documented local estimation.
pub(super) fn serve_unified_count_tokens(
    stream: &mut BridgeSocket,
    connection: &ConnectionContext<'_>,
    body: &[u8],
    conversation_key: &ConversationKey,
    headers: &[(String, String)],
) {
    let GatewayMode::Unified(unified) = &connection.config.gateway_mode else {
        unreachable!("unified token-count dispatch is guarded by the caller");
    };
    let request: serde_json::Value = match serde_json::from_slice(body) {
        Ok(request) => request,
        Err(_) => {
            let _ = write_bridge_error(stream, 400);
            return;
        }
    };
    let Some(model) = request.get("model").and_then(serde_json::Value::as_str) else {
        let _ = write_bridge_error(stream, 400);
        return;
    };
    let catalog = provider_catalog::model_by_discovery_id(model)
        .or_else(|| provider_catalog::non_claude_model_by_any_id(model));
    if model.starts_with("clud-claude-") && catalog.is_none() {
        let _ = write_bridge_error(stream, 400);
        return;
    }
    if catalog.is_some() {
        record_token_counting_unsupported(connection.log);
        let response = br#"{"error":{"type":"not_found_error","message":"token counting is not supported for this unified provider route"}}"#;
        let _ = write_response(stream, 404, "application/json", response, false);
        return;
    }
    // Token counting is never failed over: it is a cheap advisory call whose
    // answer is provider-specific, so a count from a fallback route would be
    // wrong rather than merely late.
    serve_unified_anthropic_proxy(
        stream,
        UnifiedAnthropicProxyRequest {
            config: connection.config,
            conversations: connection.conversations,
            conversation_key,
            route: ConversationRoute::Claude,
            selected_route: ConversationRoute::Claude,
            base_url: &unified.anthropic_base_url,
            path: "/v1/messages/count_tokens",
            body,
            headers,
            injected_api_key: None,
            idle_timeout: connection.config.stream_idle_timeout,
            shutdown: connection.shutdown,
            probe: false,
            cache_health: connection.cache_health,
            status_usage: &connection.config.status_usage,
            redaction: unified.redactor_for(ModelProvider::Claude, Some(model)),
            chat: None,
        },
    );
}

/// Add a freshly resolved native credential only to standalone Claude requests.
pub(super) fn standalone_claude_headers(
    config: &BridgeConfig,
    route: ConversationRoute,
    headers: &[(String, String)],
) -> Result<Option<Vec<(String, String)>>, ()> {
    if !config.standalone_client_auth || route != ConversationRoute::Claude {
        return Ok(None);
    }
    let credential = config
        .standalone_claude_credential
        .as_ref()
        .and_then(|source| source.credential())
        .ok_or(())?;
    let (name, secret, bearer) = match credential {
        StandaloneClaudeCredential::ApiKey(key) => ("x-api-key", key, false),
        StandaloneClaudeCredential::Bearer(token) => ("Authorization", token, true),
    };
    if secret.is_empty() || !secret.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
        return Err(());
    }
    let value = if bearer {
        format!("Bearer {secret}")
    } else {
        secret
    };
    let mut managed: Vec<_> = headers
        .iter()
        .filter(|(name, _)| {
            !name.eq_ignore_ascii_case("authorization") && !name.eq_ignore_ascii_case("x-api-key")
        })
        .cloned()
        .collect();
    managed.push((name.to_string(), value));
    Ok(Some(managed))
}

/// Proxy an Anthropic-compatible Messages response without buffering its body.
/// The caller's Claude credential is retained only for native Claude requests;
/// DeepSeek injects its vault credential and never receives caller credentials.
pub(super) struct AnthropicProxyTarget<'a> {
    pub(super) base_url: &'a str,
    pub(super) path: &'a str,
    pub(super) injected_api_key: Option<&'a str>,
    pub(super) redaction: Option<&'a SharedSession>,
    /// `Some` when the caller asked for an OpenAI `chat.completion`; the
    /// upstream body is then buffered and translated before it is written.
    pub(super) chat: Option<ChatTranslation<'a>>,
    pub(super) sanitize_errors: bool,
    pub(super) sockets: Option<&'a Arc<crate::serve_transport::SocketRegistry>>,
    pub(super) status_usage: &'a SharedStatusUsage,
}

pub(super) fn redact_request<'a>(
    body: &'a [u8],
    session: Option<&SharedSession>,
) -> io::Result<std::borrow::Cow<'a, [u8]>> {
    let Some(session) = session else {
        return Ok(std::borrow::Cow::Borrowed(body));
    };
    lock_session(session)?
        .redact_body(body)
        .map_err(|_| io::Error::other("invalid request for secret redaction"))
}

/// What one proxy attempt did to the client connection.
///
/// The distinction is the whole basis of failover: until a byte has been
/// written the status is still ours to choose, so a route-terminal failure can
/// be replayed elsewhere and the client never learns a provider declined.
/// Afterwards the status is committed and the only honest move is to finish
/// the turn.
#[derive(Debug)]
pub(super) enum ProxyOutcome {
    /// Bytes reached the client. Nothing may be retried. Carries the status so
    /// the caller can tell a served turn from a committed failure: only the
    /// former is evidence that the route recovered.
    Committed { status: u16 },
    /// Nothing was written. The route declined with this verdict.
    Declined(RouteVerdict),
}

impl ProxyOutcome {
    /// A status the gateway produced itself, with no upstream verdict behind
    /// it. Treated as a committed failure so it never clears a cooldown.
    pub(super) const fn local(status: u16) -> Self {
        Self::Committed { status }
    }
}

/// Bounded prefix read from a failing upstream so it can be classified.
///
/// Large enough for any provider error envelope, small enough that a
/// misbehaving upstream cannot make the gateway buffer a response — the
/// success path still streams without buffering.
pub(super) const FAILURE_PREFIX_BYTES: usize = 8 * 1024;

/// Statuses worth reading a body for before committing. Everything else is
/// either a success or a failure whose meaning the status already fixes, and
/// buffering those would only delay the client.
///
/// `400` is probed despite that rule because a status alone no longer settles a
/// 400: a guardrail rejection and a malformed request share the status and
/// differ completely in whether another route can serve the bytes. Reading the
/// prefix is free when it does not decline — it is re-emitted verbatim — so the
/// only cost is the buffer on rejections that were going to be read anyway.
pub(super) fn may_be_route_terminal(status: u16) -> bool {
    matches!(status, 400 | 401 | 402 | 403 | 429)
}

/// Whether a `ureq` transport failure was a *timeout* rather than a dead peer.
///
/// `ureq` 2.x reports both as `ErrorKind::Io`, so the distinction has to be
/// recovered from the error chain: its timeout path builds an `io::Error` with
/// `ErrorKind::TimedOut`, normalizing the `WouldBlock` a POSIX socket timeout
/// actually produces. Without this the bridge answered a hung upstream with
/// the same 502 it uses for an unreachable one, and the harness could not tell
/// "retry me" from "this route is broken" (#1263).
pub(super) fn transport_timed_out(error: &ureq::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(error);
    while let Some(current) = source {
        if let Some(io) = current.downcast_ref::<std::io::Error>() {
            return io.kind() == std::io::ErrorKind::TimedOut;
        }
        source = std::error::Error::source(current);
    }
    false
}

#[allow(clippy::too_many_arguments)]
pub(super) fn serve_anthropic_proxy(
    stream: &mut BridgeSocket,
    target: AnthropicProxyTarget<'_>,
    body: &[u8],
    headers: &[(String, String)],
    idle_timeout: Duration,
    shutdown: &AtomicBool,
    probe: bool,
    usage: &mut StreamingUsage,
) -> ProxyOutcome {
    let redacted = match redact_request(body, target.redaction) {
        Ok(body) => body,
        Err(_) => {
            let _ = write_bridge_error(stream, 500);
            return ProxyOutcome::local(500);
        }
    };
    let request = build_proxy_request(&target, headers, idle_timeout);
    let response = match send_proxy_request(stream, request, &redacted) {
        Ok(response) => response,
        Err(outcome) => return outcome,
    };
    let status = response.status();
    if target.sanitize_errors && status >= 400 && !probe {
        let dialect = target.chat.map(|chat| chat.dialect);
        return write_sanitized_failure(stream, status, dialect, idle_timeout);
    }
    let content_type = response
        .header("content-type")
        .unwrap_or("application/json")
        .to_string();
    let retry_after = response.header("retry-after").map(str::to_string);
    let request_id = response.header("request-id").map(str::to_string);
    // Captured before `into_reader` consumes the response, so a probe can
    // classify without a second round trip.
    let probe_headers: Vec<(String, String)> = if probe && may_be_route_terminal(status) {
        ["retry-after", "x-request-id", "cf-ray"]
            .into_iter()
            .filter_map(|name| {
                response
                    .header(name)
                    .map(|value| (name.to_string(), value.to_string()))
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut reader = response.into_reader();

    // Pre-commit probe. Nothing has been written yet, so if this route is spent
    // the caller can replay the identical body elsewhere and the client never
    // sees that a provider declined. A prefix that does not read as
    // route-terminal falls through and is re-emitted below, so the probe costs
    // the client nothing.
    let mut prefix = if probe && may_be_route_terminal(status) {
        match probe_route_prefix(reader.as_mut(), status, &probe_headers) {
            Ok(prefix) => prefix,
            Err(verdict) => return ProxyOutcome::Declined(verdict),
        }
    } else {
        Vec::new()
    };
    if status == 200 && target.path == "/v1/messages" {
        match inspect_messages_response(reader.as_mut(), &content_type) {
            Ok(checked) => prefix.extend_from_slice(&checked),
            Err(verdict) => return ProxyOutcome::Declined(verdict),
        }
    }

    let head = ProxyResponseHead {
        status,
        content_type: &content_type,
        retry_after,
        request_id,
    };
    if let Some(chat) = target.chat {
        return relay_translated_chat(
            stream,
            chat,
            &head,
            prefix,
            reader.as_mut(),
            target.redaction,
            idle_timeout,
            shutdown,
            usage,
        );
    }
    if let Some(session) = target.redaction {
        if content_type
            .to_ascii_lowercase()
            .contains("text/event-stream")
        {
            if !write_proxy_head(stream, &head, &[], idle_timeout) {
                return ProxyOutcome::Committed { status };
            }
            let source = io::Cursor::new(prefix).chain(reader);
            let mut restoring =
                crate::secret_redaction::stream::RestoringReader::new(source, Arc::clone(session));
            let relayed = relay_proxy_body(stream, &mut restoring, shutdown, usage);
            finish_proxy_body(stream, relayed, &content_type, Some(target.status_usage));
            return ProxyOutcome::Committed { status };
        }
        if status == 200 && target.path == "/v1/messages" {
            prefix = match restore_response(&prefix, session) {
                Ok(restored) => restored,
                Err(_) => return ProxyOutcome::Declined(RouteVerdict::ProviderFault),
            };
        }
    }
    if !write_proxy_head(stream, &head, &prefix, idle_timeout) {
        return ProxyOutcome::Committed { status };
    }
    usage.feed(&prefix);
    let relayed = relay_proxy_body(stream, reader.as_mut(), shutdown, usage);
    finish_proxy_body(stream, relayed, &content_type, Some(target.status_usage));
    ProxyOutcome::Committed { status }
}

pub(super) fn restore_response(body: &[u8], session: &SharedSession) -> io::Result<Vec<u8>> {
    lock_session(session)?
        .restore_body(body)
        .map(|body| body.into_owned())
        .map_err(|_| io::Error::other("invalid response for secret restoration"))
}

/// Largest upstream body a translated turn will buffer.
///
/// A translated response cannot stream through unchanged -- every chunk has to
/// be re-framed before the client sees it -- so this route buffers by
/// construction. The cap is what stops a runaway upstream from turning that
/// into unbounded memory: past it the client gets an OpenAI error it can retry
/// instead of a stalled turn.
pub(super) const TRANSLATED_BODY_LIMIT: u64 = 64 * 1024 * 1024;

/// Buffer one upstream Messages response, translate it into the OpenAI shape
/// the client asked for, and write it back.
///
/// Errors are translated too: a status the upstream chose (a guardrail
/// rejection, a rate limit) reaches the client as an OpenAI error envelope with
/// that same status, so the client's own retry logic still keys on it.
#[allow(clippy::too_many_arguments)]
pub(super) fn relay_translated_chat(
    stream: &mut BridgeSocket,
    chat: ChatTranslation<'_>,
    head: &ProxyResponseHead<'_>,
    prefix: Vec<u8>,
    reader: &mut dyn Read,
    redaction: Option<&SharedSession>,
    idle_timeout: Duration,
    shutdown: &AtomicBool,
    usage: &mut StreamingUsage,
) -> ProxyOutcome {
    let status = head.status;
    let chat_stream = head
        .content_type
        .to_ascii_lowercase()
        .contains("text/event-stream");
    let mut body = prefix;
    let overrun = read_translated_body(reader, &mut body, shutdown).is_err();
    usage.feed(&body);
    if overrun {
        let message = format!(
            "upstream response exceeded the {TRANSLATED_BODY_LIMIT}-byte translation buffer"
        );
        return write_client_error(stream, chat.dialect, 502, &message, idle_timeout);
    }
    let restored = match redaction {
        Some(session) => match restore_response(&body, session) {
            Ok(restored) => restored,
            Err(_) => {
                return write_client_error(
                    stream,
                    chat.dialect,
                    502,
                    "upstream response could not be restored for the client",
                    idle_timeout,
                );
            }
        },
        None => body,
    };
    if status >= 400 {
        // The upstream's own failure: keep its status, but in the client's
        // shape, with whatever the upstream said as the message.
        let message = upstream_error_message(&restored);
        return write_client_error(stream, chat.dialect, status, &message, idle_timeout);
    }
    let (out_status, out_type, payload) = match render_translated_body(chat, chat_stream, &restored)
    {
        Ok(rendered) => rendered,
        Err(message) => {
            return write_client_error(stream, chat.dialect, 502, &message, idle_timeout);
        }
    };
    let translated = ProxyResponseHead {
        status: out_status,
        content_type: out_type,
        retry_after: head.retry_after.clone(),
        request_id: head.request_id.clone(),
    };
    if !write_proxy_head(stream, &translated, &payload, idle_timeout) {
        return ProxyOutcome::Committed { status: out_status };
    }
    finish_proxy_body(
        stream,
        ProxyRelay {
            forwarded: payload.len(),
            stalled: None,
        },
        out_type,
        None,
    );
    ProxyOutcome::Committed { status: out_status }
}

/// An upstream body that will not render as the client's dialect.
pub(super) fn unrendered(error: impl std::fmt::Display) -> String {
    format!("upstream response was not a Messages body: {error}")
}

/// Render one restored Messages body in the dialect the client asked for.
///
/// Every dialect renders the same body; only the renderer differs, so the shape
/// choice lives here instead of in the relay, which is at the line cap.
pub(super) fn render_translated_body(
    chat: ChatTranslation<'_>,
    chat_stream: bool,
    restored: &[u8],
) -> Result<(u16, &'static str, Vec<u8>), String> {
    let (status, content_type, payload) = match (chat.dialect, chat_stream) {
        (ClientDialect::OpenAi, true) => (
            200,
            "text/event-stream",
            crate::openai_ingress::render_chat_stream(chat.model, restored),
        ),
        (ClientDialect::OpenAi, false) => (
            200,
            "application/json",
            crate::openai_ingress::render_chat_body(chat.model, restored).map_err(unrendered)?,
        ),
        (ClientDialect::Gemini, true) => (
            200,
            "text/event-stream",
            crate::gemini_client_ingress::render_generate_content_stream(chat.model, restored),
        ),
        (ClientDialect::Gemini, false) => (
            200,
            "application/json",
            serde_json::to_vec(
                &crate::gemini_client_ingress::translate_messages_response(chat.model, restored)
                    .map_err(unrendered)?,
            )
            .unwrap_or_default(),
        ),
        (ClientDialect::Responses, true) => (
            200,
            "text/event-stream",
            crate::responses_ingress::render_response_stream(chat.model, restored),
        ),
        (ClientDialect::Responses, false) => (
            200,
            "application/json",
            crate::responses_ingress::render_response_body(chat.model, restored)
                .map_err(unrendered)?,
        ),
        (ClientDialect::Completions, true) => (
            200,
            "text/event-stream",
            crate::completions_ingress::render_completions_stream(chat.model, restored),
        ),
        (ClientDialect::Completions, false) => (
            200,
            "application/json",
            crate::completions_ingress::render_completions_body(chat.model, restored)
                .map_err(unrendered)?,
        ),
    };
    Ok((status, content_type, payload))
}

/// Read the rest of a translated turn's upstream body into `body`, stopping at
/// the translation buffer's ceiling, or at shutdown.
pub(super) fn read_translated_body(
    reader: &mut dyn Read,
    body: &mut Vec<u8>,
    shutdown: &AtomicBool,
) -> Result<(), ()> {
    let mut chunk = [0_u8; 8192];
    while (body.len() as u64) <= TRANSLATED_BODY_LIMIT {
        if shutdown.load(Ordering::Relaxed) {
            return Ok(());
        }
        match reader.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(count) => body.extend_from_slice(&chunk[..count]),
            Err(_) => return Err(()),
        }
    }
    Err(())
}

/// The most useful one-line message an upstream failure body carries.
pub(super) fn upstream_error_message(body: &[u8]) -> String {
    let parsed: Option<serde_json::Value> = serde_json::from_slice(body).ok();
    let message = parsed.as_ref().and_then(|error| {
        error
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(serde_json::Value::as_str)
            .or_else(|| error.get("message").and_then(serde_json::Value::as_str))
    });
    match message {
        Some(message) => message.to_string(),
        None if body.is_empty() => "the upstream route returned an empty failure body".to_string(),
        None => "the upstream route refused this turn".to_string(),
    }
}

/// Answer a suppressed upstream failure in the shape the caller speaks.
///
/// The standalone surface hides upstream error detail. `write_error` emits the
/// Anthropic envelope, so a chat caller has to be answered here instead: it
/// cannot parse the Anthropic shape, and translating the status but not the
/// body would hand it a payload it cannot read.
pub(super) fn write_sanitized_failure(
    stream: &mut BridgeSocket,
    status: u16,
    dialect: Option<ClientDialect>,
    idle_timeout: Duration,
) -> ProxyOutcome {
    if let Some(dialect) = dialect {
        return write_client_error(
            stream,
            dialect,
            status,
            "the upstream route refused this turn",
            idle_timeout,
        );
    }
    let _ = write_bridge_error(stream, status);
    ProxyOutcome::local(status)
}

/// Write one client-dialect error envelope and close the connection.
///
/// The status is preserved (the client's retry logic keys on it); only the
/// envelope shape follows the dialect the caller asked for.
pub(super) fn write_client_error(
    stream: &mut BridgeSocket,
    dialect: ClientDialect,
    status: u16,
    message: &str,
    idle_timeout: Duration,
) -> ProxyOutcome {
    let payload = match dialect {
        ClientDialect::OpenAi => crate::openai_ingress::render_chat_error(status, message),
        ClientDialect::Gemini => {
            crate::gemini_client_ingress::render_generate_content_error(status, message)
        }
        ClientDialect::Responses => {
            crate::responses_ingress::render_response_error(status, message)
        }
        ClientDialect::Completions => {
            crate::completions_ingress::render_completions_error(status, message)
        }
    };
    write_translated_error(stream, status, &payload, idle_timeout)
}

/// Commit a pre-rendered error body and close the connection.
pub(super) fn write_translated_error(
    stream: &mut BridgeSocket,
    status: u16,
    payload: &[u8],
    idle_timeout: Duration,
) -> ProxyOutcome {
    let head = ProxyResponseHead {
        status,
        content_type: "application/json",
        retry_after: None,
        request_id: None,
    };
    if !write_proxy_head(stream, &head, payload, idle_timeout) {
        return ProxyOutcome::Committed { status };
    }
    finish_proxy_body(
        stream,
        ProxyRelay {
            forwarded: payload.len(),
            stalled: None,
        },
        "application/json",
        None,
    );
    ProxyOutcome::Committed { status }
}

pub(super) fn finish_proxy_body(
    stream: &mut BridgeSocket,
    relayed: ProxyRelay,
    content_type: &str,
    status_usage: Option<&SharedStatusUsage>,
) {
    if let Some(error) = relayed.stalled {
        report_proxy_stall(
            stream,
            &error,
            relayed.forwarded,
            content_type,
            status_usage,
        );
    }
    stream.start_write();
    let _ = stream.write_all(b"0\r\n\r\n");
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
}

pub(super) const RESPONSE_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
pub(super) const RESPONSE_DRAIN_BYTES: usize = 1024 * 1024;
pub(super) const MESSAGE_JSON_LIMIT: u64 = 16 * 1024 * 1024;

/// Verify the response before committing HTTP 200 to Claude Code. Once that
/// status is sent, a malformed provider body can no longer use the ladder.
pub(super) fn inspect_messages_response(
    reader: &mut dyn Read,
    content_type: &str,
) -> Result<Vec<u8>, RouteVerdict> {
    if content_type
        .to_ascii_lowercase()
        .contains("text/event-stream")
    {
        return inspect_first_stream_event(reader);
    }
    if !content_type.to_ascii_lowercase().contains("json") {
        return Ok(Vec::new());
    }
    let mut body = Vec::new();
    reader
        .take(MESSAGE_JSON_LIMIT + 1)
        .read_to_end(&mut body)
        .map_err(|_| RouteVerdict::ProviderFault)?;
    if body.len() as u64 > MESSAGE_JSON_LIMIT {
        return Err(RouteVerdict::ProviderFault);
    }
    let message: serde_json::Value =
        serde_json::from_slice(&body).map_err(|_| RouteVerdict::ProviderFault)?;
    if message.get("type").and_then(serde_json::Value::as_str) != Some("message")
        || message.get("role").and_then(serde_json::Value::as_str) != Some("assistant")
        || !message
            .get("content")
            .is_some_and(serde_json::Value::is_array)
        || !message.get("id").is_some_and(serde_json::Value::is_string)
        || !message
            .get("model")
            .is_some_and(serde_json::Value::is_string)
        || !message
            .get("usage")
            .is_some_and(serde_json::Value::is_object)
    {
        return Err(RouteVerdict::ProviderFault);
    }
    Ok(body)
}

/// A stream with no SSE event has the same provider fault as a non-Message
/// JSON retry. Keep the first event's bytes so forwarding stays lossless.
pub(super) fn inspect_first_stream_event(reader: &mut dyn Read) -> Result<Vec<u8>, RouteVerdict> {
    let mut prefix = Vec::new();
    let mut chunk = [0_u8; 1024];
    while prefix.len() < FAILURE_PREFIX_BYTES {
        let count = reader
            .read(&mut chunk)
            .map_err(|_| RouteVerdict::ProviderFault)?;
        if count == 0 {
            break;
        }
        prefix.extend_from_slice(&chunk[..count]);
        if has_complete_sse_event(&prefix) {
            return Ok(prefix);
        }
    }
    Err(RouteVerdict::ProviderFault)
}

pub(super) fn has_complete_sse_event(bytes: &[u8]) -> bool {
    let mut start = 0;
    let mut has_data = false;
    for (end, byte) in bytes.iter().enumerate() {
        if *byte != b'\n' {
            continue;
        }
        let mut line = &bytes[start..end];
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        if line.is_empty() {
            if has_data {
                return true;
            }
            has_data = false;
        } else if line.starts_with(b"data:") {
            has_data = true;
        }
        start = end + 1;
    }
    false
}

/// The upstream request for one proxy hop: byte-idle timeouts, and only the
/// caller headers the upstream should see.
pub(super) fn build_proxy_request(
    target: &AnthropicProxyTarget<'_>,
    headers: &[(String, String)],
    idle_timeout: Duration,
) -> ureq::Request {
    // #1263: byte-idle, not a whole-request deadline. `Request::timeout()` is
    // documented as covering "reading the response body" and *takes precedence
    // over* `timeout_read()`, so the budget this hop is handed
    // (`stream_idle_timeout`, DD-028) was really a total one: a healthy stream
    // that simply ran longer than it -- which is ordinary for a model that
    // thinks for minutes and keeps emitting deltas -- was cut off mid-turn,
    // while a socket that had gone quiet was only noticed after the same
    // absolute wall-clock had elapsed. The sibling Codex upstream hop has
    // always read this way (`codex_upstream`); the proxy hop was the outlier,
    // and this is the shape the constant's own doc comment claims.
    let connect_timeout = if target.sockets.is_some() {
        idle_timeout.min(Duration::from_secs(10))
    } else {
        idle_timeout
    };
    let builder = ureq::AgentBuilder::new()
        .timeout_connect(connect_timeout)
        .timeout_read(idle_timeout)
        .timeout_write(idle_timeout);
    let agent = match target.sockets {
        Some(sockets) => crate::serve_transport::tracked_agent(builder, sockets),
        None => builder.build(),
    };
    let mut request = agent
        .post(&format!(
            "{}{}",
            target.base_url.trim_end_matches('/'),
            target.path
        ))
        .set("Content-Type", "application/json");
    for (name, value) in headers {
        if proxy_forwards_header(name, target.injected_api_key.is_some()) {
            request = request.set(name, value);
        }
    }
    if let Some(api_key) = target.injected_api_key {
        request = request.set("Authorization", &format!("Bearer {api_key}"));
    }
    request
}

/// Whether one caller header is forwarded upstream. A caller credential is
/// dropped when the gateway injects its own.
pub(super) fn proxy_forwards_header(name: &str, injects_api_key: bool) -> bool {
    let forwarded = name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("x-api-key")
        || name.eq_ignore_ascii_case("anthropic-version")
        || name.to_ascii_lowercase().starts_with("anthropic-")
        || name.eq_ignore_ascii_case("accept");
    let hop_by_hop = name.eq_ignore_ascii_case("host")
        || name.eq_ignore_ascii_case("connection")
        || name.eq_ignore_ascii_case("content-length")
        || name.eq_ignore_ascii_case(UNIFIED_GATEWAY_TOKEN_HEADER);
    let caller_credential =
        name.eq_ignore_ascii_case("authorization") || name.eq_ignore_ascii_case("x-api-key");
    forwarded && !hop_by_hop && (!injects_api_key || !caller_credential)
}

/// Send the request. A transport failure is answered here, while nothing has
/// been written, and returned as the outcome.
pub(super) fn send_proxy_request(
    stream: &mut BridgeSocket,
    request: ureq::Request,
    body: &[u8],
) -> Result<ureq::Response, ProxyOutcome> {
    match request.send_bytes(body) {
        Ok(response) => Ok(response),
        Err(ureq::Error::Status(_, response)) => Ok(response),
        Err(error) if transport_timed_out(&error) => {
            // #1263: a *timeout* is not a broken gateway hop. Answering it 502
            // told the harness "this route is dead" when the honest answer is
            // "retry me": 502 is not retried, 504 `timeout_error` is, and the
            // mapping already existed for every other timeout the bridge
            // raises. Nothing has been written yet, so the status is still
            // ours to choose (DD-029).
            let _ = write_response(
                stream,
                504,
                "application/json",
                br#"{"error":{"type":"timeout_error","message":"upstream request timed out"}}"#,
                false,
            );
            Err(ProxyOutcome::local(504))
        }
        Err(_) => {
            let _ = write_response(
                stream,
                502,
                "application/json",
                br#"{"error":{"type":"api_error","message":"gateway upstream unavailable"}}"#,
                false,
            );
            Err(ProxyOutcome::local(502))
        }
    }
}

/// Read a bounded prefix of a possibly route-terminal response and classify
/// it. `Err` carries the verdict when the route should fail over; `Ok` the
/// consumed prefix, which the caller must re-emit.
pub(super) fn probe_route_prefix(
    reader: &mut dyn Read,
    status: u16,
    probe_headers: &[(String, String)],
) -> Result<Vec<u8>, RouteVerdict> {
    let mut prefix = Vec::new();
    let mut window = [0_u8; 1024];
    while prefix.len() < FAILURE_PREFIX_BYTES {
        match reader.read(&mut window) {
            Ok(0) | Err(_) => break,
            Ok(count) => prefix.extend_from_slice(&window[..count]),
        }
    }
    let text = String::from_utf8_lossy(&prefix);
    let failure = UpstreamFailure::from_parts(
        status,
        |name| {
            probe_headers
                .iter()
                .find(|(header, _)| header.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.clone())
        },
        &text,
        crate::route_health::MAX_COOLDOWN,
    );
    let verdict = RouteVerdict::from_failure(&failure);
    if verdict.fails_over() {
        return Err(verdict);
    }
    Ok(prefix)
}

/// The upstream response metadata the proxy relays to the client.
pub(super) struct ProxyResponseHead<'a> {
    pub(super) status: u16,
    pub(super) content_type: &'a str,
    pub(super) retry_after: Option<String>,
    pub(super) request_id: Option<String>,
}

/// Commit the response: status line, headers, and any probed prefix as the
/// first chunk. `false` means the client went away.
pub(super) fn write_proxy_head(
    stream: &mut BridgeSocket,
    head: &ProxyResponseHead<'_>,
    prefix: &[u8],
    idle_timeout: Duration,
) -> bool {
    let (status, content_type) = (head.status, head.content_type);
    stream.set_write_budget(idle_timeout);
    let _ = write!(
        stream,
        "HTTP/1.1 {status} Upstream\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nCache-Control: no-store\r\nConnection: close\r\n"
    );
    if let Some(retry_after) = &head.retry_after {
        let _ = write!(stream, "Retry-After: {retry_after}\r\n");
    }
    if let Some(request_id) = &head.request_id {
        let _ = write!(stream, "request-id: {request_id}\r\n");
    }
    if stream.write_all(b"\r\n").is_err() || stream.flush().is_err() {
        return false;
    }
    // Anything the probe already consumed has to go out first, or the client
    // would receive a truncated error envelope.
    prefix.is_empty()
        || write!(stream, "{:x}\r\n", prefix.len())
            .and_then(|()| stream.write_all(prefix))
            .and_then(|()| stream.write_all(b"\r\n"))
            .and_then(|()| stream.flush())
            .is_ok()
}

/// How the upstream body relay ended.
pub(super) struct ProxyRelay {
    pub(super) forwarded: usize,
    pub(super) stalled: Option<io::Error>,
}

/// Relay the upstream body to the client as chunks until it ends, the client
/// goes away, or the bridge shuts down.
pub(super) fn relay_proxy_body(
    stream: &mut BridgeSocket,
    reader: &mut dyn Read,
    shutdown: &AtomicBool,
    usage: &mut StreamingUsage,
) -> ProxyRelay {
    let mut chunk = [0_u8; 8192];
    let mut forwarded = 0_usize;
    let mut stalled: Option<io::Error> = None;
    loop {
        if shutdown.load(Ordering::Relaxed) {
            break;
        }
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                usage.feed(&chunk[..count]);
                forwarded += count;
                stream.start_write();
                if write!(stream, "{count:x}\r\n")
                    .and_then(|()| stream.write_all(&chunk[..count]))
                    .and_then(|()| stream.write_all(b"\r\n"))
                    .and_then(|()| stream.flush())
                    .is_err()
                {
                    break;
                }
            }
            Err(error) => {
                stalled = Some(error);
                break;
            }
        }
    }
    ProxyRelay { forwarded, stalled }
}

/// Report an upstream read failure after the response was committed.
pub(super) fn report_proxy_stall(
    stream: &mut BridgeSocket,
    error: &io::Error,
    forwarded: usize,
    content_type: &str,
    status_usage: Option<&SharedStatusUsage>,
) {
    // #1263, DD-029: the status line went out with the first frame, so the
    // only channel left for a mid-stream failure is in-band. This arm used
    // to write the terminating chunk and close, which on the wire is
    // byte-identical to a stream that ended because the model finished --
    // a client still waiting on its `message_stop` saw a truncated turn
    // with no reason attached, and nothing anywhere said the upstream had
    // gone quiet. That is the silent stall DD-029 exists to prevent, and
    // it is what a byte-idle read (above) now reports instead of hiding.
    let timed_out = matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    );
    let verb = if timed_out { "stalled" } else { "failed" };
    emit_bridge_notice(
        status_usage,
        "codex_proxy_stall",
        &format!("codex bridge: upstream stream {verb} after {forwarded} bytes"),
        crate::toast::Severity::Warn,
        Some(Duration::from_secs(15)),
        &format!("[clud] codex bridge: upstream stream {verb} after {forwarded} bytes: {error}"),
    );
    if content_type.starts_with("text/event-stream") {
        let frame = crate::codex_sse::anthropic_frame(
            "error",
            serde_json::json!({
                "type": "error",
                "error": {
                    "type": if timed_out { "timeout_error" } else { "api_error" },
                    "message": if timed_out {
                        "model request stalled: no upstream bytes arrived before the idle timeout"
                    } else {
                        "upstream stream ended before the model finished"
                    },
                }
            }),
        );
        stream.start_write();
        let _ = write!(stream, "{:x}\r\n", frame.len())
            .and_then(|()| stream.write_all(frame.as_bytes()))
            .and_then(|()| stream.write_all(b"\r\n"))
            .and_then(|()| stream.flush());
    }
}
