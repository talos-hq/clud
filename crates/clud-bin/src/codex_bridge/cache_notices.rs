//! Status usage snapshots, cache-health notices, and bridge toast emission.

use super::*;
use crate::codex_history::ConversationScope;

/// Launch-wide terminal usage is deliberately separate from the per-agent
/// cache-health windows. Compaction and sibling conversations reset their
/// safety-fuse state, but must never make a user's visible totals decrease.
/// Aggregate, PII-free alert metadata tracked per conversation so toasts and
/// fallback diagnostics carry triggering scope, per-turn input/cache%, and
/// miss streak (#3393, #3397).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CacheHealthAlert {
    pub(super) level: CacheHealth,
    pub(super) scope: ConversationScope,
    pub(super) input_tokens: u64,
    pub(super) cached_input_tokens: u64,
    pub(super) low_cache_turns: u8,
}

impl CacheHealthAlert {
    fn from_level(level: CacheHealth, conversation_id: &str) -> Self {
        Self {
            level,
            scope: crate::codex_history::scope_for_key(conversation_id),
            input_tokens: 0,
            cached_input_tokens: 0,
            low_cache_turns: match level {
                CacheHealth::FuseTripped => crate::cache_health::CONSECUTIVE_LOW_CACHE_TURNS,
                CacheHealth::Degraded => 2,
                CacheHealth::Cold | CacheHealth::Healthy => 0,
            },
        }
    }
}

#[derive(Default)]
pub(super) struct StatusUsageState {
    pub(super) writer: Option<Arc<crate::toast::statusline::StatusStateWriter>>,
    pub(super) toast_sink: crate::toast::ToastSink,
    /// Per-conversation active cache-health alerts (`Degraded` / `FuseTripped`)
    /// so an auxiliary conversation recovering cannot clear `main`'s sticky
    /// fuse alert (#3393, #3397).
    pub(super) active_cache_alerts: std::collections::HashMap<String, CacheHealthAlert>,
    /// Tracks whether `TERMINAL_FAILURE_TOAST_KEY` is currently active for this
    /// bridge so `/clear`, route switches, or successful recovery clear it and
    /// re-arm the warn-once gate (#3393).
    pub(super) terminal_failure_warned: bool,
    pub(super) totals: UsageTotals,
    // Background requests contribute tokens but must not replace the last
    // main turn's model or cache_health when they finish after it (#3397).
    pub(super) main_codex_label: Option<String>,
    pub(super) main_cache_health: Option<CacheHealth>,
    /// Bumped by `/clear`; the status line shows one conversation (#2045).
    pub(super) generation: u64,
}

pub(super) type SharedStatusUsage = Arc<Mutex<StatusUsageState>>;

/// Announce a terminal account failure on stderr, once per process.
///
/// Every other diagnostic the bridge produces is gated behind
/// `CLUD_CODEX_BRIDGE_DEBUG=1` or buried in the forensic log that nothing
/// reads back. A drained account is not a debugging detail: the session cannot
/// continue, no retry will fix it, and the user has to go do something in a
/// browser. It gets the one ungated line in the module.
///
/// Once per process, not per request: a failing turn can produce several of
/// these, and a banner repeated ten times is noise that trains people to
/// ignore it. Follows the `wedge_watchdog` warn-once-per-episode precedent.
pub(super) fn warn_once_on_terminal_failure(
    error: &PipelineError,
    status_usage: Option<&SharedStatusUsage>,
) {
    static FALLBACK_WARNED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    if !error.is_terminal_account_failure() {
        return;
    }
    if let Some(state) = status_usage {
        let Ok(mut status) = lock_state(state) else {
            return;
        };
        if status.terminal_failure_warned {
            return;
        }
        status.terminal_failure_warned = true;
    } else if FALLBACK_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let message = error.client_message();
    // Emit plain diagnostic text on the headless/fallback path without a
    // leading `\x07` BEL: background terminal bells trigger compositor window
    // attention and focus stealing (#3545). Interactive sessions get an Alert toast.
    emit_bridge_notice(
        status_usage,
        TERMINAL_FAILURE_TOAST_KEY,
        &format!("codex bridge: {message}"),
        crate::toast::Severity::Alert,
        None,
        &format!("[clud] codex bridge: {message}"),
    );
}

pub(super) fn clear_terminal_failure_notice(status_usage: &SharedStatusUsage) {
    let was_active = lock_state(status_usage)
        .map(|mut status| std::mem::replace(&mut status.terminal_failure_warned, false))
        .unwrap_or(false);
    if was_active {
        clear_bridge_notice(status_usage, TERMINAL_FAILURE_TOAST_KEY);
    }
}

/// Whether a `claude*` id on the direct Codex route names a built-in
/// Anthropic model that something chose *after* launch, as opposed to the
/// harness's own background traffic (#1007).
///
/// Two facts make the prefix alone insufficient and this predicate possible:
///
/// - The cross route launches the harness with `--model <discovery-id>`
///   (`command::builder::gateway_model_selection`), so an ordinary foreground
///   turn arrives as `clud-claude-codex-*`, not `claude*`. A `claude*` main
///   model was therefore selected later: by the user, from the rows Claude
///   Code merges into `/model` behind clud's back (DD-054), or by a subagent
///   whose `model: opus` / `model: sonnet` alias the harness resolves to its
///   built-in id -- `apply_cross_route_overlay` deliberately does not pin the
///   `ANTHROPIC_DEFAULT_*_MODEL` tiers, the hijacking DD-054 rejects. Either
///   way the request is served by the launch selection and the user should
///   hear which.
/// - The harness's side-model calls (titles, summaries, the small fast model)
///   keep their built-in `claude-*-haiku*` ids regardless of `--model`. Those
///   are routine and are excluded by name.
pub(super) fn is_anthropic_main_model_pick(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.starts_with("claude") && !lower.contains("haiku")
}

/// The one line a user gets when their `/model` pick is not what runs (#1007).
///
/// Once per process, like [`warn_once_on_terminal_failure`]: every turn after
/// the pick would repeat it, and the useful information -- which model is
/// actually being billed, and how to change it -- does not change.
pub(super) fn warn_once_on_anthropic_pick(
    status_usage: &SharedStatusUsage,
    requested: &str,
    served: &str,
) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let requested = requested
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_LOGGED_MODEL_CHARS)
        .collect::<String>();
    emit_bridge_notice(
        Some(status_usage),
        "codex_model_substitution",
        &format!("codex bridge: '{requested}' served on {served}; pick a Codex row in /model"),
        crate::toast::Severity::Warn,
        Some(Duration::from_secs(15)),
        &format!(
            "[clud] codex bridge: '{requested}' is a built-in Anthropic model this Codex session \
             cannot serve; requests naming it (a /model pick, or a subagent's `model:` alias) run \
             on {served} instead. Use a \"Codex\" row in /model to change models."
        ),
    );
}

/// Feed the request's `output_config.effort` to the status line (#1464).
/// The gateway is the only layer that sees subagents' actual effort.
pub(super) fn record_request_effort(
    status_usage: &SharedStatusUsage,
    json: &serde_json::Value,
    agent: bool,
) {
    let Some(effort) = json
        .pointer("/output_config/effort")
        .and_then(serde_json::Value::as_str)
    else {
        return;
    };
    let writer = lock_state(status_usage)
        .ok()
        .and_then(|status| status.writer.clone());
    if let Some(writer) = writer {
        writer.record_effort(effort, agent);
    }
}

/// Publish exact terminal usage for an Anthropic-compatible upstream without
/// feeding a provider-specific cache-health state machine. The wire bytes have
/// already been forwarded unchanged; this is an independent display ledger
/// for the current conversation.
pub(super) fn publish_status_usage(
    status_usage: &SharedStatusUsage,
    provider: AnthropicUsageProvider,
    model: &str,
    usage: TokenUsage,
    cache_health: &str,
) {
    let provider = match provider {
        AnthropicUsageProvider::Claude => "claude",
        AnthropicUsageProvider::DeepSeek => "deepseek",
        AnthropicUsageProvider::Kimi => "kimi",
        AnthropicUsageProvider::OpenRouter => "openrouter",
    };
    let published = {
        let Ok(mut status) = lock_state(status_usage) else {
            return;
        };
        status.totals.request_count = status.totals.request_count.saturating_add(1);
        status.totals.input_tokens = status
            .totals
            .input_tokens
            .saturating_add(usage.input_tokens);
        status.totals.cached_input_tokens = status
            .totals
            .cached_input_tokens
            .saturating_add(usage.cached_input_tokens);
        status.totals.output_tokens = status
            .totals
            .output_tokens
            .saturating_add(usage.output_tokens);
        let totals = status.totals;
        // Preserve `main`'s Codex cache_health across non-Codex proxy turns so
        // auxiliary/proxied requests never clobber main's status (#3397).
        let effective_cache_health = status
            .main_cache_health
            .map(cache_health_name)
            .unwrap_or(cache_health)
            .to_string();
        let auxiliary_cache_health = highest_auxiliary_cache_alert(&status.active_cache_alerts)
            .map(|level| cache_health_name(level).to_string());
        status.writer.clone().map(|writer| {
            (
                writer,
                crate::toast::statusline::StatusUsage {
                    provider: provider.into(),
                    model: model.to_string(),
                    request_count: totals.request_count,
                    cached_input_tokens: totals.cached_input_tokens,
                    uncached_input_tokens: totals
                        .input_tokens
                        .saturating_sub(totals.cached_input_tokens),
                    output_tokens: totals.output_tokens,
                    cache_health: effective_cache_health,
                    auxiliary_cache_health,
                    generation: status.generation,
                },
            )
        })
    };
    if let Some((writer, status)) = published {
        writer.publish_usage(status);
    }
}

pub(super) struct CodexStatusUpdate {
    pub(super) published: Option<(
        Arc<crate::toast::statusline::StatusStateWriter>,
        crate::toast::statusline::StatusUsage,
    )>,
    pub(super) alert_action: CacheAlertAction,
}

pub(super) fn apply_codex_status_and_alerts(
    status_usage: &SharedStatusUsage,
    conversation_key: &ConversationKey,
    model: &str,
    effort: Option<&str>,
    usage: TokenUsage,
    outcome: crate::cache_health::CacheRecordOutcome,
) -> Option<CodexStatusUpdate> {
    let Ok(mut status) = lock_state(status_usage) else {
        return None;
    };
    status.totals.request_count = status.totals.request_count.saturating_add(1);
    status.totals.input_tokens = status
        .totals
        .input_tokens
        .saturating_add(usage.input_tokens);
    status.totals.cached_input_tokens = status
        .totals
        .cached_input_tokens
        .saturating_add(usage.cached_input_tokens);
    status.totals.output_tokens = status
        .totals
        .output_tokens
        .saturating_add(usage.output_tokens);
    let selection = match effort {
        Some(level) => format!("{model}@{level}"),
        None => model.to_string(),
    };
    let label = match conversation_key.auxiliary_role() {
        Some(role) => status
            .main_codex_label
            .clone()
            .unwrap_or_else(|| format!("{role} {selection}")),
        None => {
            let main = format!("last {selection}");
            status.main_codex_label = Some(main.clone());
            status.main_cache_health = Some(outcome.after);
            main
        }
    };
    let alert_action = if outcome.after != outcome.before {
        let alert = CacheHealthAlert {
            level: outcome.after,
            scope: conversation_key.scope(),
            input_tokens: usage.input_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            low_cache_turns: outcome.low_cache_turns,
        };
        reconcile_cache_alert(&mut status.active_cache_alerts, &conversation_key.id, alert)
    } else {
        CacheAlertAction::None
    };
    let aux_level = highest_auxiliary_cache_alert(&status.active_cache_alerts);
    let main_health = status
        .main_cache_health
        .map(cache_health_name)
        .unwrap_or("cold")
        .to_string();
    let totals = status.totals;
    let published = status.writer.clone().map(|writer| {
        (
            writer,
            crate::toast::statusline::StatusUsage {
                provider: crate::backend::ProviderName::Codex,
                model: label,
                request_count: totals.request_count,
                cached_input_tokens: totals.cached_input_tokens,
                uncached_input_tokens: totals
                    .input_tokens
                    .saturating_sub(totals.cached_input_tokens),
                output_tokens: totals.output_tokens,
                cache_health: main_health,
                auxiliary_cache_health: aux_level.map(|h| cache_health_name(h).to_string()),
                generation: status.generation,
            },
        )
    });
    Some(CodexStatusUpdate {
        published,
        alert_action,
    })
}

pub(super) fn record_cache_usage(
    health: &SharedCacheHealth,
    status_usage: &SharedStatusUsage,
    conversation_key: &ConversationKey,
    model: &str,
    effort: Option<&str>,
    usage: Option<TokenUsage>,
    log: Option<&SharedBridgeLog>,
) {
    let Some(usage) = usage else {
        return;
    };
    let Ok(mut health) = lock_state(health) else {
        return;
    };
    let outcome = health.record_detailed(&conversation_key.id, usage);
    drop(health);
    let Some(update) = apply_codex_status_and_alerts(
        status_usage,
        conversation_key,
        model,
        effort,
        usage,
        outcome,
    ) else {
        return;
    };
    if let Some((writer, status)) = update.published {
        writer.publish_usage(status);
    }
    clear_terminal_failure_notice(status_usage);
    if outcome.after != outcome.before
        || outcome.is_large_low_cache_miss
        || outcome.boundary_reason.is_some()
    {
        log_cache_health_event(log, conversation_key, usage, outcome);
    }
    apply_cache_alert_action(status_usage, update.alert_action);
}

pub(super) fn log_cache_health_event(
    log: Option<&SharedBridgeLog>,
    conversation_key: &ConversationKey,
    usage: TokenUsage,
    outcome: crate::cache_health::CacheRecordOutcome,
) {
    let Some(log) = log else {
        return;
    };
    let event = if outcome.after != outcome.before {
        "cache_health"
    } else if outcome.is_large_low_cache_miss {
        "cache_health_miss"
    } else {
        "cache_health_boundary"
    };
    with_log(log, |log| {
        log.record(serde_json::json!({
            "ts_ms": unix_ms(),
            "event": event,
            "conversation_scope": conversation_key.scope(),
            "before": cache_health_name(outcome.before),
            "after": cache_health_name(outcome.after),
            "state": cache_health_name(outcome.after),
            "low_cache_turns": outcome.low_cache_turns,
            "idle_gap_secs": outcome.idle_gap_secs,
            "boundary_reason": outcome.boundary_reason,
            "input_tokens": usage.input_tokens,
            "cached_input_tokens": usage.cached_input_tokens,
            "uncached_input_tokens": usage.uncached_input_tokens(),
            "output_tokens": usage.output_tokens,
            "request_count": outcome.totals.request_count,
            "total_input_tokens": outcome.totals.input_tokens,
            "total_cached_input_tokens": outcome.totals.cached_input_tokens,
            "total_output_tokens": outcome.totals.output_tokens,
        }))
    });
}

pub(super) const CACHE_HEALTH_TOAST_KEY: &str = "codex_cache_health";
pub(super) const TERMINAL_FAILURE_TOAST_KEY: &str = "codex_terminal_failure";

pub(super) fn sync_cache_boundary(
    cache_health: &SharedCacheHealth,
    status_usage: &SharedStatusUsage,
    conversation_id: &str,
    boundary_epoch: u64,
) {
    let advanced = lock_state(cache_health)
        .map(|mut health| health.sync_boundary_epoch(conversation_id, boundary_epoch))
        .unwrap_or(false);
    if advanced {
        if !crate::codex_history::scope_for_key(conversation_id).is_auxiliary() {
            if let Ok(mut status) = lock_state(status_usage) {
                if status.main_cache_health.is_some() {
                    status.main_cache_health = Some(CacheHealth::Cold);
                }
            }
        }
        emit_cache_health_notice(status_usage, conversation_id, CacheHealth::Cold);
    }
}

pub(super) fn with_conversation_history<T>(
    conversations: &ConversationStore,
    cache_health: &SharedCacheHealth,
    status_usage: &SharedStatusUsage,
    log: Option<&SharedBridgeLog>,
    conversation_id: &str,
    operation: impl FnOnce(
        &mut crate::codex_history::ConversationHistory,
    ) -> Result<T, crate::codex_history::HistoryError>,
) -> Result<T, crate::codex_history::HistoryError> {
    conversations.with_history_on_evict(
        conversation_id,
        |evicted| {
            for (evicted_key, eviction_epoch) in evicted {
                sync_cache_boundary(cache_health, status_usage, evicted_key, *eviction_epoch);
                if let Some(log) = log {
                    with_log(log, |log| {
                        log.record(serde_json::json!({
                            "ts_ms": unix_ms(),
                            "event": "history_lru_evicted",
                            "conversation_scope": crate::codex_history::scope_for_key(evicted_key),
                        }))
                    });
                }
            }
        },
        operation,
    )
}

pub(super) fn bridge_toast_sink(
    status_usage: Option<&SharedStatusUsage>,
) -> crate::toast::ToastSink {
    status_usage
        .and_then(|state| lock_state(state).ok())
        .map(|status| status.toast_sink.clone())
        .unwrap_or_default()
}

pub(super) fn emit_bridge_notice(
    status_usage: Option<&SharedStatusUsage>,
    key: &str,
    toast_text: &str,
    severity: crate::toast::Severity,
    ttl: Option<Duration>,
    fallback_line: &str,
) {
    let sink = bridge_toast_sink(status_usage);
    if !sink.is_discard() {
        let now = Instant::now();
        let toast = match ttl {
            Some(ttl) => crate::toast::Toast::expiring(key, toast_text, severity, now, ttl),
            None => crate::toast::Toast::sticky(key, toast_text, severity, now),
        };
        sink.publish(crate::toast::ToastEvent::Show(toast));
    } else {
        crate::loop_console::eprint_diagnostic(fallback_line);
    }
}

pub(super) fn clear_bridge_notice(status_usage: &SharedStatusUsage, key: &str) {
    let sink = bridge_toast_sink(Some(status_usage));
    if !sink.is_discard() {
        sink.publish(crate::toast::ToastEvent::Close {
            key: key.to_string(),
        });
    }
}

pub(super) fn alert_rank(level: CacheHealth) -> u8 {
    match level {
        CacheHealth::FuseTripped => 2,
        CacheHealth::Degraded => 1,
        CacheHealth::Cold | CacheHealth::Healthy => 0,
    }
}

pub(super) fn scope_priority(scope: ConversationScope) -> u8 {
    match scope {
        ConversationScope::Main => 3,
        ConversationScope::Fallback => 2,
        ConversationScope::Agent => 1,
        ConversationScope::Side => 0,
    }
}

pub(super) fn highest_active_cache_alert(
    alerts: &std::collections::HashMap<String, CacheHealthAlert>,
) -> Option<CacheHealthAlert> {
    alerts.values().copied().max_by_key(|alert| {
        (
            alert_rank(alert.level),
            scope_priority(alert.scope),
            alert.low_cache_turns,
            alert.input_tokens,
        )
    })
}

pub(super) fn highest_auxiliary_cache_alert(
    alerts: &std::collections::HashMap<String, CacheHealthAlert>,
) -> Option<CacheHealth> {
    alerts
        .values()
        .filter(|alert| alert.scope.is_auxiliary())
        .map(|alert| alert.level)
        .max_by_key(|level| alert_rank(*level))
}

pub(super) enum CacheAlertAction {
    None,
    Show(CacheHealthAlert),
    Clear,
}

pub(super) fn reconcile_cache_alert(
    alerts: &mut std::collections::HashMap<String, CacheHealthAlert>,
    conversation_id: &str,
    alert: CacheHealthAlert,
) -> CacheAlertAction {
    let after = alert.level;
    let had_any = !alerts.is_empty();
    let prev_highest = highest_active_cache_alert(alerts).map(|a| a.level);
    match after {
        CacheHealth::Degraded | CacheHealth::FuseTripped => {
            alerts.insert(conversation_id.to_string(), alert);
        }
        CacheHealth::Cold | CacheHealth::Healthy => {
            alerts.remove(conversation_id);
        }
    }
    match highest_active_cache_alert(alerts) {
        Some(highest)
            if (matches!(after, CacheHealth::Degraded | CacheHealth::FuseTripped)
                && highest.level == after)
                || prev_highest != Some(highest.level) =>
        {
            CacheAlertAction::Show(highest)
        }
        Some(_) => CacheAlertAction::None,
        None if had_any => CacheAlertAction::Clear,
        None => CacheAlertAction::None,
    }
}

pub(super) fn apply_cache_alert_action(status_usage: &SharedStatusUsage, action: CacheAlertAction) {
    match action {
        CacheAlertAction::Show(highest) => publish_cache_health_alert(status_usage, highest),
        CacheAlertAction::Clear => clear_bridge_notice(status_usage, CACHE_HEALTH_TOAST_KEY),
        CacheAlertAction::None => {}
    }
}

pub(super) fn clear_session_cache_alerts(status_usage: &SharedStatusUsage, session_prefix: &str) {
    let (had_any, prev_highest, next_highest) = {
        let Ok(mut status) = lock_state(status_usage) else {
            return;
        };
        let had_any = !status.active_cache_alerts.is_empty();
        let prev_highest = highest_active_cache_alert(&status.active_cache_alerts).map(|a| a.level);
        status
            .active_cache_alerts
            .retain(|id, _| !id.starts_with(session_prefix));
        (
            had_any,
            prev_highest,
            highest_active_cache_alert(&status.active_cache_alerts),
        )
    };
    match next_highest {
        Some(highest) if prev_highest != Some(highest.level) => {
            publish_cache_health_alert(status_usage, highest);
        }
        None if had_any => clear_bridge_notice(status_usage, CACHE_HEALTH_TOAST_KEY),
        _ => {}
    }
}

pub(super) fn format_cache_alert_detail(alert: CacheHealthAlert) -> String {
    if alert.input_tokens == 0 {
        return alert.scope.to_string();
    }
    let hit_pct = alert
        .cached_input_tokens
        .saturating_mul(100)
        .checked_div(alert.input_tokens)
        .unwrap_or(0);
    format!(
        "{}: {} in, {}% cached, {}/{} misses",
        alert.scope,
        crate::toast::statusline::compact_tokens(alert.input_tokens),
        hit_pct,
        alert.low_cache_turns,
        crate::cache_health::CONSECUTIVE_LOW_CACHE_TURNS,
    )
}

pub(super) fn publish_cache_health_alert(
    status_usage: &SharedStatusUsage,
    alert: CacheHealthAlert,
) {
    let detail = format_cache_alert_detail(alert);
    match alert.level {
        CacheHealth::Degraded => emit_bridge_notice(
            Some(status_usage),
            CACHE_HEALTH_TOAST_KEY,
            &format!("codex cache degraded ({detail})"),
            crate::toast::Severity::Warn,
            Some(Duration::from_secs(15)),
            &format!(
                "[clud] codex bridge: cache degraded ({detail}); the next misses may be stopped before more plan usage is consumed"
            ),
        ),
        CacheHealth::FuseTripped => emit_bridge_notice(
            Some(status_usage),
            CACHE_HEALTH_TOAST_KEY,
            &format!("codex cache fuse armed ({detail}); next uncached replay will be stopped"),
            crate::toast::Severity::Alert,
            None,
            &format!(
                "[clud] codex bridge: cache-health fuse armed ({detail}); the next Codex request will be stopped before another large uncached replay"
            ),
        ),
        CacheHealth::Cold | CacheHealth::Healthy => {}
    }
}

pub(super) fn emit_cache_health_notice(
    status_usage: &SharedStatusUsage,
    conversation_id: &str,
    after: CacheHealth,
) {
    emit_cache_health_alert(
        status_usage,
        conversation_id,
        CacheHealthAlert::from_level(after, conversation_id),
    );
}

pub(super) fn emit_cache_health_alert(
    status_usage: &SharedStatusUsage,
    conversation_id: &str,
    alert: CacheHealthAlert,
) {
    let action = {
        let Ok(mut status) = lock_state(status_usage) else {
            return;
        };
        reconcile_cache_alert(&mut status.active_cache_alerts, conversation_id, alert)
    };
    apply_cache_alert_action(status_usage, action);
}

pub(super) fn record_cache_fuse_refusal(
    log: Option<&SharedBridgeLog>,
    conversation_key: &ConversationKey,
) {
    if let Some(log) = log {
        with_log(log, |log| {
            log.record(serde_json::json!({
                "ts_ms": unix_ms(),
                "event": "cache_health_fuse_refused",
                "conversation_scope": conversation_key.scope(),
            }))
        });
    }
}

/// Not retryable by the client (see [`write_cache_fuse_refusal`]).
pub(super) const CACHE_FUSE_REFUSAL_STATUS: u16 = 400;
pub(super) const CACHE_FUSE_REFUSAL_BODY: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"clud cache-health fuse: this conversation sent repeated large uncached requests and was stopped before another one. This is not retryable and is not a provider rate limit. The likely cause is a wrong or oversized diff range (for example a stale @{upstream} after a rebase): check the range, then run /clear or restart to resume, or switch to --harness codex"}}"#;

pub(super) fn write_cache_fuse_refusal(
    stream: &mut BridgeSocket,
    log: Option<&SharedBridgeLog>,
    conversation_key: &ConversationKey,
) {
    record_cache_fuse_refusal(log, conversation_key);
    // A 400 `invalid_request_error`, not a 429 `overloaded_error`: Claude Code
    // retries a 429 on its own, which is the loop this refusal exists to stop
    // (#1301). The likely cause is a wrong diff range, so the message says so.
    let _ = write_response(
        stream,
        CACHE_FUSE_REFUSAL_STATUS,
        "application/json",
        CACHE_FUSE_REFUSAL_BODY.as_bytes(),
        false,
    );
}

pub(super) fn cache_health_name(health: CacheHealth) -> &'static str {
    match health {
        CacheHealth::Cold => "cold",
        CacheHealth::Healthy => "healthy",
        CacheHealth::Degraded => "degraded",
        CacheHealth::FuseTripped => "fuse_tripped",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discarded_sink_fallback_diagnostics_omit_bel_3545() {
        let _lock = crate::loop_console::deferred_test_lock();
        let _guard = crate::loop_console::StderrGuard::acquire();
        let _ = crate::loop_console::take_deferred_for_test();

        let status_usage: SharedStatusUsage = Arc::new(Mutex::new(StatusUsageState::default()));
        let err = PipelineError::Upstream(crate::codex_upstream::UpstreamError::Credentials(
            "session expired",
        ));
        let terminal_msg = err.client_message();
        warn_once_on_terminal_failure(&err, Some(&status_usage));
        publish_cache_health_alert(
            &status_usage,
            CacheHealthAlert {
                level: CacheHealth::Degraded,
                scope: "main",
                input_tokens: 123_000,
                cached_input_tokens: 6_150,
                low_cache_turns: 2,
            },
        );
        publish_cache_health_alert(
            &status_usage,
            CacheHealthAlert {
                level: CacheHealth::FuseTripped,
                scope: "main",
                input_tokens: 234_000,
                cached_input_tokens: 4_680,
                low_cache_turns: 3,
            },
        );

        let lines = crate::loop_console::take_deferred_for_test();
        let terminal_line = lines
            .iter()
            .find(|line| line.contains(&terminal_msg))
            .unwrap_or_else(|| panic!("missing terminal failure fallback diagnostic in {lines:?}"));
        let degraded_line = lines
            .iter()
            .find(|line| line.contains("cache degraded (main: 123K in"))
            .unwrap_or_else(|| panic!("missing degraded fallback diagnostic in {lines:?}"));
        let fuse_line = lines
            .iter()
            .find(|line| line.contains("cache-health fuse armed (main: 234K in"))
            .unwrap_or_else(|| panic!("missing fuse fallback diagnostic in {lines:?}"));

        for line in [terminal_line, degraded_line, fuse_line] {
            assert!(
                !line.contains('\x07'),
                "fallback diagnostic must not emit ASCII BEL: {line:?}"
            );
            assert!(
                line.starts_with("[clud] codex bridge: "),
                "fallback diagnostic should preserve readable prefix: {line:?}"
            );
        }
    }

    #[test]
    fn interactive_toast_sink_receives_notices_unchanged_3545() {
        let _lock = crate::loop_console::deferred_test_lock();
        let _guard = crate::loop_console::StderrGuard::acquire();
        let _ = crate::loop_console::take_deferred_for_test();

        let status_usage: SharedStatusUsage = Arc::new(Mutex::new(StatusUsageState::default()));
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        lock_state(&status_usage).unwrap().toast_sink =
            crate::toast::ToastSink::Recorder(Arc::clone(&events));

        let err = PipelineError::Upstream(crate::codex_upstream::UpstreamError::Credentials(
            "session expired",
        ));
        warn_once_on_terminal_failure(&err, Some(&status_usage));
        publish_cache_health_alert(
            &status_usage,
            CacheHealthAlert {
                level: CacheHealth::Degraded,
                scope: "main",
                input_tokens: 345_000,
                cached_input_tokens: 17_250,
                low_cache_turns: 2,
            },
        );
        publish_cache_health_alert(
            &status_usage,
            CacheHealthAlert {
                level: CacheHealth::FuseTripped,
                scope: "main",
                input_tokens: 456_000,
                cached_input_tokens: 9_120,
                low_cache_turns: 3,
            },
        );

        let deferred = crate::loop_console::take_deferred_for_test();
        assert!(
            !deferred
                .iter()
                .any(|line| { line.contains("main: 345K in") || line.contains("main: 456K in") }),
            "interactive toast sink should not fall back to stderr diagnostics: {deferred:?}"
        );
        assert_eq!(events.lock().unwrap().len(), 3);
    }
}
