//! Per-dispatch diagnostics. Concurrent side calls can share a conversation,
//! so correlate by a fresh bridge ID, never by prompt, session or URL.
use super::{new_message_id, SharedBridgeLog, UpstreamError};
use crate::codex_sse::ProviderKind;
use crate::codex_upstream::{CredentialFailure, TransportFailure};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Operation {
    MessagesStream,
    MessagesComplete,
    ContextCompact,
    History,
    Images,
    Search,
    ResponsesCompact,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Reason {
    Expired,
    RefreshRejected,
    RefreshTemporary,
    RefreshMalformed,
    Connect,
    Read,
    ReadTimeout,
    PrematureEof,
    ExhaustedCooldown,
    Unknown,
}

/// Never forward arbitrary reason strings, even for internal failures.
pub(super) fn reason(error: &UpstreamError) -> Option<Reason> {
    use UpstreamError::{Credentials, Transport};
    Some(match error {
        Credentials(CredentialFailure::CludLoginExpired | CredentialFailure::CodexLoginExpired) => {
            Reason::Expired
        }
        Credentials(CredentialFailure::RefreshRejected) => Reason::RefreshRejected,
        Credentials(CredentialFailure::RefreshTemporary) => Reason::RefreshTemporary,
        Credentials(CredentialFailure::RefreshMalformed) => Reason::RefreshMalformed,
        Transport(failure) => match failure {
            TransportFailure::ConnectionFailed => Reason::Connect,
            TransportFailure::ReadFailed => Reason::Read,
            TransportFailure::ReadTimedOut => Reason::ReadTimeout,
            TransportFailure::StreamEndedBeforeTerminal => Reason::PrematureEof,
            TransportFailure::ImagesUnreadable
            | TransportFailure::ImagesStreamUnreadable
            | TransportFailure::CompactUnreadable
            | TransportFailure::SearchUnreadable
            | TransportFailure::ClientWentAway
            | TransportFailure::RedactionRequestInvalid => Reason::Unknown,
        },
        Credentials(_) => Reason::Unknown,
        _ => return None,
    })
}

#[derive(Clone)]
pub(super) struct RequestTrace {
    pub log: Option<SharedBridgeLog>,
    pub id: String,
    operation: Operation,
    pub attempts: Arc<AtomicU32>,
}

impl RequestTrace {
    pub fn new(log: Option<&SharedBridgeLog>, operation: Operation) -> Self {
        Self {
            log: log.cloned(),
            id: new_message_id(),
            operation,
            attempts: Arc::default(),
        }
    }

    pub fn fields(&self) -> TraceFields {
        TraceFields {
            bridge_version: env!("CARGO_PKG_VERSION").into(),
            bridge_request_id: self.id.clone(),
            operation: self.operation,
            attempt: self.attempts.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct TraceFields {
    pub bridge_version: String,
    pub bridge_request_id: String,
    pub operation: Operation,
    pub attempt: u32,
}

/// Which error or decision produced a bridge log record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RecordKind {
    Translate,
    Compaction,
    ContinuationInvariant,
    ProviderInBand,
    Credentials,
    Transport,
    CompactMalformed,
    Status,
    Timeout,
    TooLarge,
    Cancelled,
    Downstream,
    ContextRecovery,
    ExhaustedCooldown,
}

#[derive(Serialize)]
pub(super) struct Record {
    pub ts_ms: u64,
    pub kind: RecordKind,
    #[serde(flatten)]
    pub event: Event,
}

fn default_upstream_endpoint() -> crate::codex_upstream::UpstreamEndpoint {
    crate::codex_upstream::UpstreamEndpoint::Responses
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(super) enum Event {
    PipelineFailure {
        #[serde(flatten)]
        outcome: Outcome,
    },
    UpstreamAttempt {
        #[serde(flatten)]
        trace: TraceFields,
        #[serde(default = "default_upstream_endpoint")]
        upstream_endpoint: crate::codex_upstream::UpstreamEndpoint,
        reason: Option<Reason>,
        budget: u32,
        decision: Decision,
        backoff_ms: Option<u64>,
    },
    CompactRecoveryFailed {
        #[serde(flatten)]
        trace: TraceFields,
        conversation_scope: String,
        reason: Option<Reason>,
    },
    ContextRecovery {
        #[serde(flatten)]
        trace: TraceFields,
        conversation_scope: String,
        #[serde(flatten)]
        report: crate::codex_pipeline::ContextRecoveryReport,
    },
    InBandUpstreamFailure {
        ts_ms: u64,
        upstream_status: u16,
        bridge_request_id: String,
        category: crate::codex_sse::Category,
        code: Option<crate::codex_sse::ErrorCode>,
        request_id: Option<String>,
        phase: Phase,
        request_shape: crate::codex_pipeline::RequestShape,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    Initial,
    Continuation,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Decision {
    Retry,
    Stop,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Outcome {
    #[serde(flatten)]
    pub trace: TraceFields,
    pub downstream_status: u16,
    pub upstream_status: Option<u16>,
    pub committed: bool,
    pub provider_kind: Option<ProviderKind>,
    pub model_not_found: Option<bool>,
    pub reason: Option<Reason>,
}
