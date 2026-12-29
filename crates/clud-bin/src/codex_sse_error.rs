//! Decode only the classification fields of a Responses error. Never retain
//! provider prose: it can quote account identifiers, credentials and prompts.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, strum::Display)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ProviderKind {
    BillingError,
    AuthenticationError,
    RateLimitError,
    InvalidRequestError,
    OverloadedError,
    #[serde(other, rename = "api_error")]
    #[strum(serialize = "api_error")]
    Generic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    ContextLengthExceeded,
    CyberPolicy,
    ModelNotFound,
    RateLimitExceeded,
    #[serde(alias = "quota_exceeded", alias = "insufficient_quota")]
    UsageLimitReached,
    #[serde(
        alias = "token_expired",
        alias = "invalid_api_key",
        alias = "unauthorized",
        alias = "authentication_error"
    )]
    InvalidToken,
    #[serde(alias = "invalid_request_error")]
    InvalidRequest,
    #[serde(
        alias = "internal_error",
        alias = "internal_server_error",
        alias = "bad_gateway"
    )]
    ServerError,
    #[serde(
        alias = "overloaded_error",
        alias = "service_unavailable",
        alias = "slow_down"
    )]
    Overloaded,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    ContextLength,
    Policy,
    ModelNotFound,
    MalformedRequest,
    UnknownInvalidRequest,
    Account,
    Throttle,
    Provider,
}

#[derive(Default, Deserialize)]
struct Envelope {
    response: Option<Response>,
    #[serde(flatten)]
    root: Response,
    code: Option<ErrorCode>,
}

#[derive(Default, Deserialize)]
struct Response {
    error: Option<ErrorFields>,
    request_id: Option<String>,
}

#[derive(Default, Deserialize)]
struct ErrorFields {
    code: Option<ErrorCode>,
    #[serde(rename = "type")]
    kind: Option<ErrorCode>,
}

/// Canonical client-facing message for terminal `context_length_exceeded`
/// failures (#3596). Prefixes Anthropic's `"prompt is too long"` marker so
/// Claude Code's reactive overflow detector and `transcript_report.py` classify
/// it accurately while preserving `"context is too long"` for existing readers.
pub(crate) const CONTEXT_LENGTH_EXCEEDED_MESSAGE: &str =
    "prompt is too long: upstream rejected this request because its context is too long";

/// Allowlisted classification of an error inside a successful HTTP stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InBandFailure {
    pub kind: ProviderKind,
    pub category: Category,
    pub code: Option<ErrorCode>,
    pub request_id: Option<String>,
}

impl InBandFailure {
    pub(super) fn from_upstream(value: &serde_json::Value) -> Self {
        let envelope = Envelope::deserialize(value).unwrap_or_default();
        let response = envelope.response.unwrap_or_default();
        let nested = response.error.unwrap_or_default();
        let direct = envelope.root.error.unwrap_or_default();
        let code = nested.code.or(direct.code).or(envelope.code);
        let kind = nested.kind.or(direct.kind);
        let (provider, category) = classify(code, kind);
        let resolved_code = code.filter(|c| *c != ErrorCode::Unknown).or_else(|| {
            kind.filter(|k| matches!(k, ErrorCode::Overloaded | ErrorCode::ServerError))
        });
        Self {
            kind: provider,
            category,
            code: resolved_code,
            request_id: response
                .request_id
                .or(envelope.root.request_id)
                .filter(|id| {
                    !id.is_empty()
                        && id.len() <= 128
                        && id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                }),
        }
    }

    pub(crate) fn client_message(&self) -> &'static str {
        match self.category {
            Category::ContextLength => CONTEXT_LENGTH_EXCEEDED_MESSAGE,
            Category::Policy if self.code == Some(ErrorCode::CyberPolicy) => {
                "upstream rejected this request due to provider policy (cyber_policy); this is not retryable as-is -- rephrase or omit the flagged content, or switch providers with --claude"
            }
            Category::Policy => {
                "upstream rejected this request due to provider policy; this is not retryable as-is -- rephrase or omit the flagged content, or switch providers with --claude"
            }
            Category::ModelNotFound => "upstream rejected the selected Codex model",
            Category::MalformedRequest => "upstream rejected an unsupported or malformed bridge request",
            Category::UnknownInvalidRequest => "upstream rejected the request as invalid (unclassified; enable CLUD_CODEX_BRIDGE_DEBUG=1 for a safe diagnostic)",
            Category::Account if self.kind == ProviderKind::BillingError => "upstream account quota exhausted -- check your plan usage, or switch providers with --claude",
            Category::Account => "upstream rejected the bridge's credentials",
            Category::Throttle if self.kind == ProviderKind::OverloadedError => {
                "upstream provider is overloaded"
            }
            Category::Throttle => "upstream rate limited this request",
            Category::Provider => "upstream provider error",
        }
    }
}

fn classify(code: Option<ErrorCode>, kind: Option<ErrorCode>) -> (ProviderKind, Category) {
    use ErrorCode as C;
    use ProviderKind as K;
    match (code, kind) {
        (Some(C::InvalidToken), _) | (_, Some(C::InvalidToken)) => {
            (K::AuthenticationError, Category::Account)
        }
        (Some(C::CyberPolicy), _) => (K::InvalidRequestError, Category::Policy),
        (Some(C::ContextLengthExceeded), _) => (K::InvalidRequestError, Category::ContextLength),
        (Some(C::ModelNotFound), _) => (K::InvalidRequestError, Category::ModelNotFound),
        (Some(C::UsageLimitReached), _) => (K::BillingError, Category::Account),
        (Some(C::RateLimitExceeded), _) => (K::RateLimitError, Category::Throttle),
        (Some(C::Overloaded), _) | (_, Some(C::Overloaded)) => {
            (K::OverloadedError, Category::Throttle)
        }
        (Some(C::ServerError), _) => (K::Generic, Category::Provider),
        (_, Some(C::InvalidRequest)) => (K::InvalidRequestError, Category::MalformedRequest),
        (Some(C::InvalidRequest), _) => (K::InvalidRequestError, Category::UnknownInvalidRequest),
        _ => (K::Generic, Category::Provider),
    }
}
