//! `/_clud/context/{compact,compact-finished,clear}` control endpoints.

use super::*;

/// Answer one of the `/_clud/context/*` control doors.
///
/// The three doors share their read/authorise step and differ only in which
/// mutation they apply, so the dispatch stays one arm and the branch lives here
/// -- `route_request` is already at the line cap.
pub(super) fn route_context_control(
    stream: &mut BridgeSocket,
    connection: &ConnectionContext<'_>,
    parsed: &mut ParsedRequest,
    conversation_key: &ConversationKey,
    route: &str,
) {
    let (config, log) = (connection.config, connection.log);
    let control = match route {
        "/_clud/context/compact" => ContextControl::Compact,
        "/_clud/context/clear" => ContextControl::Clear,
        _ => ContextControl::CompactFinished,
    };
    let Some(key) = read_context_key(stream, connection, parsed, control, conversation_key) else {
        return;
    };
    match control {
        ContextControl::Compact => serve_context_compact(
            stream,
            config,
            connection.shutdown,
            connection.conversations,
            log,
            key,
            connection.cache_health,
        ),
        ContextControl::Clear => serve_context_clear(
            stream,
            connection.conversations,
            key,
            connection.cache_health,
            &config.status_usage,
        ),
        ContextControl::CompactFinished => {
            serve_context_compact_finished(
                stream,
                connection.conversations,
                log,
                key,
                connection.cache_health,
                &config.status_usage,
            );
        }
    }
}

/// Read a `/_clud/context/*` body and resolve the conversation it names,
/// falling back to the one the request headers name.
pub(super) fn read_context_key(
    stream: &mut BridgeSocket,
    connection: &ConnectionContext<'_>,
    parsed: &mut ParsedRequest,
    control: ContextControl,
    conversation_key: &ConversationKey,
) -> Option<ConversationKey> {
    let body_deadline = Instant::now() + connection.config.body_timeout;
    match read_context_control_body(
        stream,
        std::mem::take(&mut parsed.body_prefix),
        parsed.content_length,
        body_deadline,
        connection.shutdown,
        control,
        connection.fallback_root,
    ) {
        Ok(body_key) => Some(body_key.unwrap_or_else(|| conversation_key.clone())),
        Err(ABANDON) => None,
        Err(status) => {
            record_rejection(connection.log, status, "context_control_body");
            let _ = write_bridge_error(stream, status);
            None
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum ContextControl {
    Compact,
    CompactFinished,
    Clear,
}

pub(super) fn read_context_control_body(
    stream: &mut BridgeSocket,
    prefix: Vec<u8>,
    content_length: usize,
    deadline: Instant,
    shutdown: &AtomicBool,
    control: ContextControl,
    fallback_root: &str,
) -> Result<Option<ConversationKey>, u16> {
    let body = read_bridge_body(stream, prefix, content_length, deadline, shutdown)?;
    if body.is_empty() {
        return Ok(None);
    }
    let value: serde_json::Value = serde_json::from_slice(&body).map_err(|_| 400_u16)?;
    let matches_lifecycle_event = match control {
        ContextControl::Compact => {
            value
                .get("hook_event_name")
                .and_then(serde_json::Value::as_str)
                == Some("PreCompact")
                && matches!(
                    value.get("trigger").and_then(serde_json::Value::as_str),
                    Some("manual" | "auto")
                )
        }
        ContextControl::Clear => {
            value
                .get("hook_event_name")
                .and_then(serde_json::Value::as_str)
                == Some("SessionStart")
                && value.get("source").and_then(serde_json::Value::as_str) == Some("clear")
        }
        ContextControl::CompactFinished => {
            value
                .get("hook_event_name")
                .and_then(serde_json::Value::as_str)
                == Some("SessionStart")
                && value.get("source").and_then(serde_json::Value::as_str) == Some("compact")
        }
    };
    if !matches_lifecycle_event {
        return Err(400);
    }
    let session_id = value.get("session_id").and_then(serde_json::Value::as_str);
    let agent_id = value.get("agent_id").and_then(serde_json::Value::as_str);
    Ok((session_id.is_some() || agent_id.is_some())
        .then(|| conversation_key_from_headers(session_id, agent_id, fallback_root)))
}

pub(super) fn serve_context_compact(
    stream: &mut BridgeSocket,
    config: &BridgeConfig,
    shutdown: &AtomicBool,
    conversations: &ConversationStore,
    log: Option<&SharedBridgeLog>,
    conversation_key: ConversationKey,
    cache_health: &SharedCacheHealth,
) {
    let trace = RequestTrace::new(log, Operation::ContextCompact);
    let operation = with_conversation_history(
        conversations,
        cache_health,
        &config.status_usage,
        log,
        &conversation_key.id,
        |history| {
            let snapshot = history.snapshot();
            if snapshot.is_empty() {
                history.begin_harness_compaction_fallback(false);
                sync_cache_boundary(
                    cache_health,
                    &config.status_usage,
                    &conversation_key.id,
                    history.boundary_epoch(),
                );
                return Ok(Ok(()));
            }
            // Claude may start compaction while a tool batch is outstanding, and
            // some credential routes may not expose `/responses/compact`. Neither
            // condition may block Claude's own compaction lifecycle. Fall back to
            // a two-phase clear: retain valid history for the summary inference,
            // discard invalid history immediately, then clear the fallback when
            // `SessionStart(compact)` confirms Claude installed its summary.
            let validation = crate::codex_pipeline::validate_canonical_history(&snapshot);
            let invalid_history = validation.is_err();
            // The canonical log omits visible proxy turns until Codex resumes.
            // Let the harness summarize its complete transcript instead.
            if history.proxy_replay_start().is_some() {
                history.begin_harness_compaction_fallback(invalid_history);
                sync_cache_boundary(
                    cache_health,
                    &config.status_usage,
                    &conversation_key.id,
                    history.boundary_epoch(),
                );
                return Ok(Ok(()));
            }
            let result = validation
                .and_then(|()| {
                    build_pipeline(config, &trace, &conversation_key, codex_redactor(config))
                        .map_err(PipelineError::Upstream)
                })
                .and_then(|pipeline| pipeline.compact_canonical_history(snapshot, shutdown))
                .and_then(|replacement| {
                    history
                        .install_provider_compaction(&replacement)
                        .map_err(|error| {
                            PipelineError::Translate(
                                crate::codex_translate::TranslateError::Invalid(error.to_string()),
                            )
                        })
                });
            if let Err(error) = result {
                log_context_compact_fallback(&error, &conversation_key, log);
                history.begin_harness_compaction_fallback(invalid_history);
            }
            sync_cache_boundary(
                cache_health,
                &config.status_usage,
                &conversation_key.id,
                history.boundary_epoch(),
            );
            Ok(Ok(()))
        },
    );
    match operation {
        Ok(Ok(())) => {
            let _ = write_response(stream, 204, "application/json", b"", false);
        }
        Ok(Err(error)) => {
            let _ = write_pipeline_error(stream, &error, &trace, Some(&config.status_usage));
        }
        Err(error) => {
            write_history_error(stream, error, log);
        }
    }
}

pub(super) fn serve_context_compact_finished(
    stream: &mut BridgeSocket,
    conversations: &ConversationStore,
    log: Option<&SharedBridgeLog>,
    conversation_key: ConversationKey,
    cache_health: &SharedCacheHealth,
    status_usage: &SharedStatusUsage,
) {
    let operation = with_conversation_history(
        conversations,
        cache_health,
        status_usage,
        log,
        &conversation_key.id,
        |history| {
            let reset = history.finish_compaction();
            // Even when `PreCompact` did not precede `SessionStart(compact)`,
            // advance the epoch so the first post-compaction turn on the new
            // prefix starts Cold (#3384, #3396).
            if !reset {
                history.advance_boundary_epoch();
            }
            sync_cache_boundary(
                cache_health,
                status_usage,
                &conversation_key.id,
                history.boundary_epoch(),
            );
            Ok(reset)
        },
    );
    match operation {
        Ok(reset) => {
            if reset {
                if let Some(log) = log {
                    with_log(log, |log| {
                        log.record(serde_json::json!({
                            "ts_ms": unix_ms(),
                            "event": "context_compact_fallback_finished",
                            "conversation_scope": conversation_key.scope(),
                        }))
                    });
                }
            }
            let _ = write_response(stream, 204, "application/json", b"", false);
        }
        Err(error) => {
            write_history_error(stream, error, log);
        }
    }
}

pub(super) fn log_context_compact_fallback(
    error: &PipelineError,
    conversation_key: &ConversationKey,
    log: Option<&SharedBridgeLog>,
) {
    let Some(log) = log else {
        return;
    };
    let mut event = serde_json::json!({
        "ts_ms": unix_ms(),
        "event": "context_compact_fallback",
        "conversation_scope": conversation_key.scope(),
        "kind": pipeline_error_kind(error),
    });
    if let PipelineError::ContinuationInvariant(failure) = error {
        event["unmatched_call_count"] = failure.unmatched_call_count.into();
        event["input_count"] = failure.input_count.into();
    }
    if let PipelineError::Upstream(UpstreamError::Status(failure)) = error {
        add_failure_fields(&mut event, failure);
    }
    with_log(log, |log| log.record(event));
}

pub(super) fn serve_context_clear(
    stream: &mut BridgeSocket,
    conversations: &ConversationStore,
    conversation_key: ConversationKey,
    cache_health: &SharedCacheHealth,
    status_usage: &SharedStatusUsage,
) {
    let state = (|| {
        let mut health = lock_state(cache_health)
            .map_err(crate::codex_history::HistoryError::Synchronization)?;
        let mut status = lock_state(status_usage)
            .map_err(crate::codex_history::HistoryError::Synchronization)?;
        conversations.clear_session(&conversation_key.session_prefix)?;
        health.clear_session(&conversation_key.session_prefix);
        status.totals = UsageTotals::default();
        status.main_codex_label = None;
        status.main_cache_health = None;
        status.generation = status.generation.saturating_add(1);
        Ok::<_, crate::codex_history::HistoryError>((status.writer.clone(), status.generation))
    })();
    let Ok((writer, generation)) = state else {
        let _ = write_bridge_error(stream, 503);
        return;
    };
    if let Some(writer) = writer {
        writer.reset_usage(generation);
    }
    clear_session_cache_alerts(status_usage, &conversation_key.session_prefix);
    clear_terminal_failure_notice(status_usage);
    let _ = write_response(stream, 204, "application/json", b"", false);
}
