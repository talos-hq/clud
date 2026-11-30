//! `clud inject <session> "<message>"`: the human/CLI face of
//! `POST /v1/sessions/{id}/inject` (docs/architecture/session-inject.md).
//! Never prompts. Blocks until the injection is delivered or failed unless
//! `--detach` is given.

use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::api_http_client::ApiClient;

use super::api_http_types::InjectTurnRequest;
use super::api_session_inject::{InjectOutcome, InjectionKind, InjectionState};

#[derive(Serialize)]
struct InjectionResult {
    #[serde(flatten)]
    outcome: InjectOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(flatten)]
    settled_nulls: SettledNulls,
}

/// Settled CLI results historically include both fields, even when the
/// server's outcome omits them. Present unit values serialize as JSON null.
#[derive(Default, Serialize)]
struct SettledNulls {
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_id: Option<()>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<()>,
}

impl InjectionResult {
    fn settled(outcome: InjectOutcome) -> Self {
        Self {
            settled_nulls: SettledNulls {
                turn_id: outcome.turn_id.is_none().then_some(()),
                error: outcome.error.is_none().then_some(()),
            },
            outcome,
            note: None,
        }
    }
}

#[derive(Deserialize)]
struct SessionInjections {
    #[serde(default)]
    injections: Vec<InjectionProgress>,
}

#[derive(Deserialize)]
struct InjectionProgress {
    seq: u64,
    state: InjectionState,
    turn_id: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize, Default)]
struct ApiError {
    code: Option<String>,
    message: Option<String>,
}

/// Parsed `clud inject` options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InjectOptions {
    pub session: String,
    pub message: String,
    pub interrupt: bool,
    pub client_msg_id: Option<String>,
    pub from: Option<String>,
    pub ticket: Option<String>,
    pub detach: bool,
    pub timeout_secs: u64,
    pub json: bool,
}

/// The stable id a retry of the same CLI call reuses when none is given.
pub fn default_client_msg_id(session: &str, message: &str) -> String {
    use kernal_api::hash::Sha256Hasher as Sha256;
    let digest = Sha256::digest(format!("{session}\n{message}").as_bytes());
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("cli-{hex}")
}

/// The JSON body sent to the daemon.
fn request_body(options: &InjectOptions) -> InjectTurnRequest {
    let from = options
        .from
        .clone()
        .or_else(|| std::env::var("CLUD_BOARD_ID").ok())
        .or_else(|| std::env::var("CLUD_SESSION_ID").ok())
        .unwrap_or_else(|| "cli".to_string());
    InjectTurnRequest {
        message: options.message.clone(),
        client_msg_id: Some(
            options
                .client_msg_id
                .clone()
                .unwrap_or_else(|| default_client_msg_id(&options.session, &options.message)),
        ),
        interrupt: options.interrupt,
        from: Some(from),
        ticket: options.ticket.clone(),
        kind: InjectionKind::Directive,
    }
}

/// Run `clud inject`; returns the process exit code.
pub fn run(state_dir: &Path, options: &InjectOptions) -> i32 {
    if let Err(error) = super::ensure_daemon(state_dir) {
        eprintln!("[clud] daemon unavailable: {error}");
        return 1;
    }
    let info = super::http::read_api_info(state_dir).ok();
    let endpoint = match info.as_ref().and_then(super::http::ApiInfo::endpoint) {
        Some(endpoint) => endpoint,
        _ => {
            eprintln!("[clud] daemon API listener unavailable; restart the daemon");
            return 1;
        }
    };
    match inject(ApiClient::new(endpoint), options) {
        Ok(result) => report(&result, options.json),
        Err(message) => {
            if options.json {
                println!(
                    "{}",
                    serde_json::json!({"accepted": false, "error": message})
                );
            } else {
                eprintln!("[clud] inject failed: {message}");
            }
            1
        }
    }
}

/// POST the injection, then (unless detached) wait for it to settle.
fn inject(client: ApiClient, options: &InjectOptions) -> Result<InjectionResult, String> {
    let path = format!("/v1/sessions/{}", options.session);
    let (status, reply) = client.post(&format!("{path}/inject"), request_body(options))?;
    if status != 202 {
        let error: ApiError = serde_json::from_value(reply).unwrap_or_default();
        let code = error.code.as_deref().unwrap_or("error");
        let message = error.message.as_deref().unwrap_or("request rejected");
        return Err(format!("{code}: {message} (HTTP {status})"));
    }
    let mut outcome: InjectOutcome = serde_json::from_value(reply)
        .map_err(|error| format!("invalid injection response: {error}"))?;
    if options.detach || outcome.state != InjectionState::Queued {
        return Ok(InjectionResult {
            outcome,
            note: None,
            settled_nulls: SettledNulls::default(),
        });
    }

    let deadline = Instant::now() + Duration::from_secs(options.timeout_secs);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
        let (status, record) = client.get(&path)?;
        if status != 200 {
            return Err(format!("session lookup failed (HTTP {status})"));
        }
        let record: SessionInjections = serde_json::from_value(record)
            .map_err(|error| format!("invalid session injection list: {error}"))?;
        if let Some(entry) = record
            .injections
            .into_iter()
            .find(|entry| entry.seq == outcome.seq && entry.state != InjectionState::Queued)
        {
            outcome.state = entry.state;
            outcome.turn_id = entry.turn_id;
            outcome.error = entry.error;
            outcome.accepted = entry.state != InjectionState::Failed;
            return Ok(InjectionResult::settled(outcome));
        }
    }
    let note = format!(
        "still queued after {}s; the running turn has not ended. It stays queued and is delivered at the next turn boundary",
        options.timeout_secs
    );
    Ok(InjectionResult {
        outcome,
        note: Some(note),
        settled_nulls: SettledNulls::default(),
    })
}

fn report(result: &InjectionResult, json: bool) -> i32 {
    let outcome = &result.outcome;
    if json {
        println!(
            "{}",
            serde_json::to_string(result).expect("serialize injection result")
        );
    } else {
        let state = outcome.state.as_str();
        let seq = outcome.seq;
        let mut line = format!("[clud] injection seq {seq}: {state}");
        if let Some(turn) = &outcome.turn_id {
            line.push_str(&format!(" (turn {turn})"));
        }
        if outcome.duplicate {
            line.push_str(" [duplicate client_msg_id; not delivered again]");
        }
        if let Some(error) = &outcome.error {
            line.push_str(&format!(": {error}"));
        }
        if let Some(note) = &result.note {
            line.push_str(&format!(" -- {note}"));
        }
        println!("{line}");
    }
    i32::from(outcome.state == InjectionState::Failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> InjectOptions {
        InjectOptions {
            session: "sess-1".to_string(),
            message: "do X".to_string(),
            interrupt: true,
            client_msg_id: None,
            from: Some("op".to_string()),
            ticket: Some("T-2".to_string()),
            detach: true,
            timeout_secs: 5,
            json: true,
        }
    }

    #[test]
    fn retries_of_the_same_cli_call_share_a_client_msg_id() {
        let a = request_body(&options());
        let b = request_body(&options());
        assert_eq!(a.client_msg_id, b.client_msg_id);
        let mut other = options();
        other.message = "do Y".to_string();
        assert_ne!(a.client_msg_id, request_body(&other).client_msg_id);
    }

    #[test]
    fn body_carries_interrupt_from_and_ticket() {
        let body = request_body(&options());
        assert!(body.interrupt);
        assert_eq!(body.from.as_deref(), Some("op"));
        assert_eq!(body.ticket.as_deref(), Some("T-2"));
        assert_eq!(body.message, "do X");
    }

    #[test]
    fn only_settled_cli_output_fills_in_missing_fields_with_null() {
        let outcome = InjectOutcome {
            accepted: true,
            session_id: "sess-a".into(),
            seq: 1,
            state: InjectionState::Delivered,
            turn_id: Some("turn-a".into()),
            error: None,
            duplicate: false,
        };
        let direct = serde_json::to_value(InjectionResult {
            outcome: outcome.clone(),
            note: None,
            settled_nulls: SettledNulls::default(),
        })
        .unwrap();
        assert!(direct.get("error").is_none());
        let settled = serde_json::to_value(InjectionResult::settled(outcome)).unwrap();
        assert_eq!(settled.get("error"), Some(&serde_json::Value::Null));
        assert_eq!(settled["turn_id"], "turn-a");
    }
}
