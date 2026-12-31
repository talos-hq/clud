//! Credential-scoped local exhaustion cooldown fuse for the Codex bridge (#3589).
//!
//! Direct Codex launches and single-rung unified launches have no failover
//! `RouteLedger`, so an upstream multi-hour `usage_limit_reached` lockout used
//! to be discarded immediately after answering each turn. This fuse caches a
//! bounded cooldown keyed by a non-secret SHA-256 fingerprint of the active
//! upstream credential identity (`base_url`, `account_id`, `authorization`):
//!
//! - Re-authenticating or switching accounts changes the fingerprint and
//!   clears the fuse immediately.
//! - The local expiry is clamped to `1s..=route_health::MAX_COOLDOWN` (1h),
//!   defaulting to `route_health::DEFAULT_EXHAUSTED_COOLDOWN` (15m) when
//!   upstream supplies no reset window, so a plan upgrade or top-up is still
//!   probed periodically.
//! - Any successful upstream response clears the fuse immediately.
//! - Unified `--failover` probing (`probe = true`) bypasses this direct-route
//!   fuse so the failover ladder still advances to the next rung.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::bridge_log::unix_ms;
use crate::codex_pipeline::{quota_exhausted_message, Pipeline, PipelineError};
use crate::codex_sse::ProviderKind;
use crate::codex_upstream::{FailureClass, ResolvedCredentials, UpstreamError};
use crate::route_health::{DEFAULT_EXHAUSTED_COOLDOWN, MAX_COOLDOWN};
use crate::sync::Mutex;

use super::diagnostics::{self, RequestTrace};
use super::socket::BridgeSocket;
use super::{lock_state, with_log, write_response_with, BridgeConfig, MessagesTurn, ProxyOutcome};

const MIN_COOLDOWN: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ExhaustedCooldownEntry {
    pub(super) credential_fingerprint: [u8; 32],
    pub(super) expires_at: Instant,
    pub(super) resets_at: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ActiveCooldown {
    pub(super) retry_after_secs: u64,
    pub(super) remaining_for_message: Duration,
}

pub(super) type SharedExhaustedCooldown = Arc<Mutex<Option<ExhaustedCooldownEntry>>>;

pub(super) fn new_shared() -> SharedExhaustedCooldown {
    Arc::new(Mutex::new(None))
}

pub(super) fn clamp_cooldown(resets_in: Option<Duration>) -> Duration {
    resets_in
        .unwrap_or(DEFAULT_EXHAUSTED_COOLDOWN)
        .clamp(MIN_COOLDOWN, MAX_COOLDOWN)
}

pub(super) fn is_exhaustion_error(error: &PipelineError) -> bool {
    matches!(error.failure_class(), Some(FailureClass::Exhausted))
}

fn exhaustion_resets_in(error: &PipelineError) -> Option<Duration> {
    match error {
        PipelineError::Upstream(UpstreamError::Status(failure))
            if failure.class() == FailureClass::Exhausted =>
        {
            failure.resets_in().or_else(|| failure.retry_after())
        }
        _ => None,
    }
}

fn ceil_seconds(duration: Duration) -> u64 {
    duration
        .as_secs()
        .saturating_add(u64::from(duration.subsec_nanos() > 0))
        .max(1)
}

pub(super) fn build_entry(
    fingerprint: [u8; 32],
    resets_in: Option<Duration>,
    cooldown_override: Option<Duration>,
    now: Instant,
) -> ExhaustedCooldownEntry {
    let cooldown = cooldown_override.unwrap_or_else(|| clamp_cooldown(resets_in));
    let expires_at = now.checked_add(cooldown).unwrap_or(now);
    let resets_at = resets_in.and_then(|delta| now.checked_add(delta));
    ExhaustedCooldownEntry {
        credential_fingerprint: fingerprint,
        expires_at,
        resets_at,
    }
}

pub(super) fn arm_at(
    fuse: &Mutex<Option<ExhaustedCooldownEntry>>,
    fingerprint: [u8; 32],
    resets_in: Option<Duration>,
    cooldown_override: Option<Duration>,
    now: Instant,
) {
    if let Ok(mut guard) = lock_state(fuse) {
        *guard = Some(build_entry(fingerprint, resets_in, cooldown_override, now));
    }
}

pub(super) fn check_at(
    fuse: &Mutex<Option<ExhaustedCooldownEntry>>,
    fingerprint: [u8; 32],
    now: Instant,
) -> Option<ActiveCooldown> {
    let mut guard = lock_state(fuse).ok()?;
    let entry = (*guard)?;
    if entry.credential_fingerprint != fingerprint || now >= entry.expires_at {
        *guard = None;
        return None;
    }
    let cooldown_remaining = entry.expires_at.saturating_duration_since(now);
    let resets_remaining = entry
        .resets_at
        .map(|at| at.saturating_duration_since(now))
        .filter(|remaining| !remaining.is_zero());
    let remaining = resets_remaining.unwrap_or(cooldown_remaining);
    Some(ActiveCooldown {
        retry_after_secs: ceil_seconds(remaining),
        remaining_for_message: remaining,
    })
}

pub(super) fn clear(fuse: &Mutex<Option<ExhaustedCooldownEntry>>) {
    if let Ok(mut guard) = lock_state(fuse) {
        *guard = None;
    }
}

fn configured_override(config: &BridgeConfig) -> Option<Duration> {
    #[cfg(test)]
    {
        config.exhausted_cooldown_override
    }
    #[cfg(not(test))]
    {
        let _ = config;
        None
    }
}

pub(super) fn arm_from_error(
    config: &BridgeConfig,
    pipeline: &Pipeline<ResolvedCredentials>,
    error: &PipelineError,
) {
    if !is_exhaustion_error(error) {
        return;
    }
    let Ok(target) = pipeline.credential_target() else {
        return;
    };
    arm_at(
        &config.exhausted_cooldown,
        target.credential_fingerprint(),
        exhaustion_resets_in(error),
        configured_override(config),
        Instant::now(),
    );
}

pub(super) fn arm_from_in_band_billing(
    config: &BridgeConfig,
    pipeline: &Pipeline<ResolvedCredentials>,
) {
    let Ok(target) = pipeline.credential_target() else {
        return;
    };
    arm_at(
        &config.exhausted_cooldown,
        target.credential_fingerprint(),
        None,
        configured_override(config),
        Instant::now(),
    );
}

pub(super) fn note_success(config: &BridgeConfig) {
    clear(&config.exhausted_cooldown);
}

pub(super) fn note_failure(turn: &MessagesTurn<'_>, error: &PipelineError) {
    if !turn.probe {
        arm_from_error(turn.config, turn.pipeline, error);
    }
}

pub(super) fn note_stream_summary(
    turn: &MessagesTurn<'_>,
    summary: &crate::codex_pipeline::StreamSummary,
) {
    let billing_failure = summary
        .in_band_failure
        .as_ref()
        .is_some_and(|failure| failure.kind == ProviderKind::BillingError);
    if billing_failure {
        if !turn.probe {
            arm_from_in_band_billing(turn.config, turn.pipeline);
        }
    } else {
        clear(&turn.config.exhausted_cooldown);
    }
}

pub(super) fn maybe_short_circuit(
    stream: &mut BridgeSocket,
    config: &BridgeConfig,
    pipeline: &Pipeline<ResolvedCredentials>,
    trace: &RequestTrace,
) -> Option<ProxyOutcome> {
    let target = pipeline.credential_target().ok()?;
    let active = check_at(
        &config.exhausted_cooldown,
        target.credential_fingerprint(),
        Instant::now(),
    )?;
    log_short_circuit(trace);
    let message = quota_exhausted_message(Some(active.remaining_for_message));
    let body = serde_json::json!({
        "type": "error",
        "error": {
            "type": "billing_error",
            "message": message,
        },
    });
    let headers = [
        ("x-should-retry".to_string(), "false".to_string()),
        (
            "Retry-After".to_string(),
            active.retry_after_secs.to_string(),
        ),
    ];
    let _ = write_response_with(
        stream,
        429,
        "application/json",
        body.to_string().as_bytes(),
        false,
        &headers,
    );
    Some(ProxyOutcome::local(429))
}

fn log_short_circuit(trace: &RequestTrace) {
    if let Some(log) = &trace.log {
        let outcome = diagnostics::Outcome {
            trace: trace.fields(),
            downstream_status: 429,
            upstream_status: None,
            committed: false,
            provider_kind: Some(ProviderKind::BillingError),
            model_not_found: None,
            reason: Some(diagnostics::Reason::ExhaustedCooldown),
        };
        let record = diagnostics::Record {
            ts_ms: unix_ms(),
            kind: diagnostics::RecordKind::ExhaustedCooldown,
            event: diagnostics::Event::PipelineFailure { outcome },
        };
        with_log(log, |log| log.record(serde_json::json!(record)));
    }
    if std::env::var_os("CLUD_CODEX_BRIDGE_DEBUG").is_some_and(|value| value == "1") {
        crate::loop_console::diagnostic!(
            "[clud] codex bridge: local exhausted cooldown active -> HTTP 429"
        );
    }
}
