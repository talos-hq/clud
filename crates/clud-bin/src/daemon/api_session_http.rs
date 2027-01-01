//! Typed, bearer-authenticated logical-session HTTP DTOs and routing.
//!
//! The boundary accepts stable JSON only. Provider argv, environment, and
//! per-turn cwd values never cross it.

use std::path::PathBuf;
#[cfg(test)]
use std::sync::{Mutex, OnceLock};

use serde::Serialize;
use tiny_http::Method;

use super::http::Request;

use crate::args::Args;
use crate::backend::{
    Backend, HarnessSelection, ModelProvider, PreferenceSource, ResolvedLaunchTarget, RoutingMode,
};
use crate::command::{HeadlessSession, HeadlessTurnRequest};

use super::api_http_types::{CreateSessionRequest, SubmitTurnRequest};
use super::api_session_lifecycle::{ApiSessionLifecycle, LifecycleError, LifecycleReply};
use super::api_sessions::{
    ApiSessionBackend, ApiSessionEvent, ApiSessionRecord, ApiSessionStore, ApiSessionStoreError,
    CreateApiSession, ResolvedApiSessionSettings, DEFAULT_EVENT_LIMIT,
};
use super::headless_adapter::{antigravity_turn_plan, build_turn_plan, ManagedTurnPlan};
use super::http::http_response::{read_body, respond_json};

const MAX_MESSAGE_BYTES: usize = 64 * 1024;
const MAX_EVENTS_PAGE: usize = 128;

#[cfg(test)]
type TestHeadlessCommand = (String, Vec<String>);
#[cfg(test)]
static TEST_HEADLESS_EXECUTABLE: OnceLock<Mutex<Option<TestHeadlessCommand>>> = OnceLock::new();
#[cfg(test)]
static TEST_HEADLESS_EXECUTABLE_SERIAL: OnceLock<Mutex<()>> = OnceLock::new();

#[cfg(test)]
pub(super) struct TestHeadlessExecutableGuard {
    previous: Option<TestHeadlessCommand>,
    _serial: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for TestHeadlessExecutableGuard {
    fn drop(&mut self) {
        *TEST_HEADLESS_EXECUTABLE
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = self.previous.take();
    }
}

/// The HTTP DTO never chooses a command line. Production always resolves the
/// installed backend executable; unit request tests may substitute one
/// already-built mock executable without widening the HTTP contract.
fn headless_command(executable: &str) -> (String, Vec<String>) {
    #[cfg(test)]
    if let Some(command) = TEST_HEADLESS_EXECUTABLE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone()
    {
        return command;
    }
    (executable.to_string(), Vec::new())
}

#[cfg(test)]
pub(super) fn set_test_headless_executable(
    path: String,
    arguments: Vec<String>,
) -> TestHeadlessExecutableGuard {
    let serial = TEST_HEADLESS_EXECUTABLE_SERIAL
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let previous = (*TEST_HEADLESS_EXECUTABLE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poison| poison.into_inner()))
    .replace((path, arguments));
    TestHeadlessExecutableGuard {
        previous,
        _serial: serial,
    }
}

/// File a new API session's bulletin-board card: its id is the session id
/// (the turn's `CLUD_BOARD_ID`), pre-populated with cwd, worktree, repo,
/// branch, backend and parent. Starts idle until its first turn launches.
fn register_board_card(record: &super::api_sessions::ApiSessionRecord, parent: Option<String>) {
    let update = super::board::AgentUpdate {
        id: record.id.clone(),
        parent: Some(parent.unwrap_or_default()),
        // `\\?\` verbatim prefixes are an implementation detail of the
        // canonicalized record path; agents compare against plain paths.
        cwd: Some(
            crate::path_norm::strip_verbatim(&record.cwd)
                .to_string_lossy()
                .into_owned(),
        ),
        agent_type: Some(record.backend.as_str().to_string()),
        ..super::board::AgentUpdate::default()
    };
    if let Err(error) = super::board::register_agent(update) {
        eprintln!(
            "[clud daemon] board card for {} not filed: {error}",
            record.id
        );
    }
}

#[derive(Serialize)]
struct ErrorDto<'a> {
    code: &'a str,
    message: &'a str,
}
/// What the daemon did with a turn or interrupt request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ApiAck {
    Started,
    /// The idempotency key named a turn that already exists.
    Replayed,
    Interrupted,
}

#[derive(Serialize)]
struct TurnResponse<'a> {
    session_id: &'a str,
    turn_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation: Option<u64>,
    status: ApiAck,
}
#[derive(Serialize)]
struct InterruptResponse {
    status: ApiAck,
    forced: bool,
}
#[derive(Serialize)]
struct EventsResponse {
    events: Vec<ApiSessionEvent>,
    next_cursor: u64,
    retention_gap: bool,
}

fn events_query(url: &str, first_available: u64) -> Result<(u64, usize, bool), &'static str> {
    let mut after = 0_u64;
    let mut limit = MAX_EVENTS_PAGE;
    if let Some((_, query)) = url.split_once('?') {
        for pair in query.split('&') {
            let (key, value) = pair
                .split_once('=')
                .ok_or("query parameters must use key=value")?;
            match key {
                "after" => {
                    after = value
                        .parse()
                        .map_err(|_| "after must be an unsigned cursor")?
                }
                "limit" => {
                    limit = value.parse().map_err(|_| "limit must be an integer")?;
                    if limit == 0 || limit > MAX_EVENTS_PAGE {
                        return Err("limit must be between 1 and 128");
                    }
                }
                _ => return Err("unknown events query parameter"),
            }
        }
    }
    Ok((after, limit, after.saturating_add(1) < first_available))
}

fn error(request: Request, status: u16, code: &str, message: &str) {
    respond_json(
        request,
        status,
        &serde_json::to_vec(&ErrorDto { code, message }).unwrap_or_else(|_| b"{}".to_vec()),
    );
}
fn header(request: &Request, name: &'static str) -> Option<String> {
    request.header(name).map(str::to_owned)
}

fn store_error(request: Request, value: ApiSessionStoreError) {
    match value {
        ApiSessionStoreError::NotFound(_) => error(request, 404, "not_found", "session not found"),
        ApiSessionStoreError::InvalidCwd { .. }
        | ApiSessionStoreError::InvalidTransition { .. } => error(
            request,
            400,
            "invalid_request",
            "request violates the session contract",
        ),
        ApiSessionStoreError::Corrupt { .. } => error(
            request,
            409,
            "corrupt_session",
            "session state is unreadable",
        ),
        ApiSessionStoreError::IdempotencyConflict { .. } => error(
            request,
            409,
            "idempotency_conflict",
            "Idempotency-Key was reused with a different request",
        ),
        ApiSessionStoreError::EventTooLarge { .. } | ApiSessionStoreError::Io(_) => error(
            request,
            500,
            "internal_error",
            "daemon session storage failed",
        ),
    }
}

fn lifecycle_error(request: Request, value: LifecycleError) {
    match value {
        LifecycleError::NotFound => error(request, 404, "not_found", "session not found"),
        LifecycleError::Terminated => error(
            request,
            409,
            "session_terminated",
            "session has been terminated",
        ),
        LifecycleError::ResumeUnavailable => error(
            request,
            409,
            "resume_unavailable",
            "a provider session identity has not been captured",
        ),
        LifecycleError::IdempotencyConflict => error(
            request,
            409,
            "idempotency_conflict",
            "Idempotency-Key was reused with a different request",
        ),
        LifecycleError::AdmissionTimeout => error(
            request,
            503,
            super::api_session_lifecycle::LIFECYCLE_TIMEOUT_CODE,
            "session lifecycle is busy; retry shortly",
        ),
        LifecycleError::ReplacementTimeout => error(
            request,
            409,
            "replacement_timeout",
            "previous turn has not exited",
        ),
        LifecycleError::KillTimeout => error(
            request,
            409,
            "terminal_kill_timeout",
            "terminal kill was sealed but process exit confirmation timed out",
        ),
        LifecycleError::Launch(_) => error(
            request,
            422,
            "launch_rejected",
            "stored settings cannot produce a headless plan",
        ),
    }
}

fn new_claude_session_id() -> Result<String, String> {
    crate::session_history::new_session_uuid()
}

fn map_codex_daemon_model_arg(
    raw: &str,
    provider: ModelProvider,
    choice: &crate::codex_runtime::Choice,
) -> String {
    let trimmed = raw.trim();
    let (base, effort_suffix) = match trimmed.rsplit_once('@') {
        Some((head, tail)) if crate::provider_catalog::EffortLevel::parse(tail).is_some() => {
            (head.trim(), Some(tail))
        }
        _ => (trimmed, None),
    };
    if base.starts_with("gpt-") {
        return raw.to_string();
    }
    let Some(entry) = crate::provider_catalog::non_claude_model_by_any_id(base)
        .filter(|entry| entry.provider == provider)
    else {
        return raw.to_string();
    };
    let wire = crate::codex_runtime::wire_id_for_choice(entry.cli_id, entry.wire_id, choice);
    match effort_suffix {
        Some(suffix) => format!("{wire}@{suffix}"),
        None => wire,
    }
}

fn apply_codex_daemon_selection(args: &mut Args, provider: ModelProvider) {
    let (choice, _) = crate::codex_runtime::daemon_choice();
    let requested_model = args
        .model
        .as_deref()
        .map(|raw| map_codex_daemon_model_arg(raw, provider, &choice));
    let (server_default, server_effort) = if requested_model.is_none() {
        (
            Some(choice.default_model.as_str()),
            Some(choice.default_effort),
        )
    } else {
        (None, None)
    };
    if let Ok(selection) = crate::provider_catalog::resolve_for_launch_with_server_defaults(
        provider,
        requested_model.as_deref(),
        args.effort.as_deref(),
        args.context_window.as_deref(),
        None,
        true,
        server_default,
        server_effort,
    ) {
        args.resolved_model_selection = selection;
    }
}

pub(super) fn turn_plan(
    record: &ApiSessionRecord,
    message: String,
) -> Result<ManagedTurnPlan, String> {
    if message.trim().is_empty() || message.len() > MAX_MESSAGE_BYTES {
        return Err("message must be non-empty and at most 64 KiB".to_string());
    }
    if record.backend == ApiSessionBackend::Antigravity {
        return managed_antigravity_plan(record, message);
    }
    let backend = match record.backend {
        ApiSessionBackend::Claude => Backend::Claude,
        ApiSessionBackend::Codex => Backend::Codex,
        ApiSessionBackend::Antigravity => unreachable!("Antigravity handled above"),
    };
    let mut argv = vec!["clud".to_string()];
    if record.resolved_settings.safe {
        argv.push("--safe".to_string());
    }
    if let Some(model) = &record.resolved_settings.model {
        argv.extend(["--model".to_string(), model.clone()]);
    }
    let mut args =
        Args::try_parse_from(argv).map_err(|_| "stored settings are invalid".to_string())?;
    let provider = record
        .resolved_settings
        .model_provider
        .unwrap_or_else(|| backend.as_model_provider());
    let harness = record
        .resolved_settings
        .harness
        .as_ref()
        .and_then(|name| HarnessSelection::from_settings_str(name.wire()))
        .unwrap_or_else(|| HarnessSelection::for_backend(backend));
    let routing_mode = record
        .resolved_settings
        .routing_mode
        .unwrap_or(RoutingMode::Direct);
    if provider == ModelProvider::Codex && routing_mode == RoutingMode::Direct {
        apply_codex_daemon_selection(&mut args, provider);
    }
    let target = ResolvedLaunchTarget {
        routing_mode,
        model_provider: provider,
        requested_harness: harness,
        effective_harness: backend,
        provider_source: PreferenceSource::BuiltInDefault,
        harness_source: PreferenceSource::BuiltInDefault,
    };
    let session = match (record.generation, record.provider_session_id.as_ref()) {
        (0, _) if backend == Backend::Claude => HeadlessSession::Initial {
            claude_session_id: Some(new_claude_session_id()?),
        },
        (0, _) => HeadlessSession::Initial {
            claude_session_id: None,
        },
        (_, Some(id)) => HeadlessSession::Resume {
            provider_session_id: id.clone(),
        },
        (_, None) => return Err("provider identity is required to resume".to_string()),
    };
    let (executable, _test_arguments) = headless_command(backend.executable_name());
    let plan = build_turn_plan(
        &args,
        target,
        &executable,
        &HeadlessTurnRequest {
            message,
            cwd: record.cwd.clone(),
            session,
        },
    )?;
    let mut plan = ManagedTurnPlan::from_launch(plan)?;
    plan.command.splice(1..1, _test_arguments);
    Ok(plan)
}

fn managed_antigravity_plan(
    record: &ApiSessionRecord,
    message: String,
) -> Result<ManagedTurnPlan, String> {
    if record.needs_provider_identity() {
        return Err("provider identity is required to resume".into());
    }
    let resume = record
        .provider_session_id
        .as_deref()
        .filter(|id| !id.is_empty());

    let (executable, test_arguments) = headless_command("agy");
    let executable = if executable == "agy" {
        match crate::antigravity_cli::locate_installed() {
            Some(path) => path.to_string_lossy().into_owned(),
            None if cfg!(test) => executable,
            None => {
                return Err(
                    "Antigravity CLI (agy) is missing; use clud --antigravity install".into(),
                );
            }
        }
    } else {
        executable
    };
    let active_soul = crate::soul::resolve_for_host_launch(Some(&record.cwd), false, false);
    let mcp_plan = crate::antigravity_cli::mcp::host_plan_for_daemon_turn(
        &record.cwd,
        record.resolved_settings.safe,
        active_soul.as_ref(),
    );
    let overlay = crate::antigravity_cli::mcp::materialize_for_daemon_turn(&mcp_plan)?;
    let mut plan = antigravity_turn_plan(
        &executable,
        &record.cwd,
        record.resolved_settings.model.as_deref(),
        resume,
        crate::antigravity_cli::PermissionMode::from_safe(record.resolved_settings.safe),
        message,
        overlay,
    );
    if let Some(soul) = active_soul {
        plan.soul_env = soul.env_vars();
    }
    plan.command.splice(1..1, test_arguments);
    Ok(plan)
}

fn fingerprint(message: &str, interrupt_running: bool) -> String {
    format!("v1:{}:{message}", interrupt_running as u8)
}

#[expect(
    clippy::too_many_lines,
    reason = "complexity ratchet baseline (zackees/ci.yml#229); split this function"
)]
pub(super) fn handle(
    mut request: Request,
    method: Method,
    path: &str,
    state_dir: PathBuf,
    lifecycle: &ApiSessionLifecycle,
) {
    let store = ApiSessionStore::new(state_dir);
    if method == Method::Get && path == "/v1/sessions" {
        return match store.list() {
            Ok(records) => respond_json(
                request,
                200,
                &serde_json::to_vec(&records).unwrap_or_else(|_| b"[]".to_vec()),
            ),
            Err(value) => store_error(request, value),
        };
    }
    if method == Method::Post && path == "/v1/sessions" {
        let Some(body) = read_body(&mut request)
            .ok()
            .and_then(|body| serde_json::from_slice::<CreateSessionRequest>(&body).ok())
        else {
            return error(
                request,
                400,
                "invalid_request",
                "expected typed backend and cwd",
            );
        };
        let board_parent = body.board_parent.clone();
        return match store.create(CreateApiSession {
            backend: body.backend,
            cwd: body.cwd,
            name: body.name,
            origin: body.origin,
            resolved_settings: ResolvedApiSessionSettings {
                model: body.model,
                safe: body.safe,
                model_provider: None,
                harness: None,
                routing_mode: None,
            },
        }) {
            Ok(record) => {
                register_board_card(&record, board_parent);
                respond_json(
                    request,
                    201,
                    &serde_json::to_vec(&record).unwrap_or_else(|_| b"{}".to_vec()),
                )
            }
            Err(value) => store_error(request, value),
        };
    }
    let Some(rest) = path.strip_prefix("/v1/sessions/") else {
        return error(request, 404, "not_found", "API route not found");
    };
    let mut parts = rest.split('/');
    let Some(id) = parts.next().filter(|id| !id.is_empty()) else {
        return error(request, 404, "not_found", "session not found");
    };
    let action = parts.next();
    if parts.next().is_some() {
        return error(request, 404, "not_found", "API route not found");
    }
    match (method, action) {
        (Method::Get, None) => match store.get(id) {
            Ok(record) => respond_json(
                request,
                200,
                &serde_json::to_vec(&record).unwrap_or_else(|_| b"{}".to_vec()),
            ),
            Err(value) => store_error(request, value),
        },
        (Method::Get, Some("events")) => {
            let record = match store.get(id) {
                Ok(record) => record,
                Err(value) => return store_error(request, value),
            };
            let first_available = record
                .events
                .front()
                .map(|event| event.cursor)
                .unwrap_or(record.next_event_cursor);
            let (after, limit, retention_gap) = match events_query(request.url(), first_available) {
                Ok(value) => value,
                Err(message) => return error(request, 400, "invalid_cursor", message),
            };
            let events = record
                .events
                .into_iter()
                .filter(|event| event.cursor > after)
                .take(limit.min(DEFAULT_EVENT_LIMIT))
                .collect::<Vec<_>>();
            let next_cursor = events.last().map(|event| event.cursor).unwrap_or(after);
            respond_json(
                request,
                200,
                &serde_json::to_vec(&EventsResponse {
                    events,
                    next_cursor,
                    retention_gap,
                })
                .unwrap_or_else(|_| b"{}".to_vec()),
            )
        }
        (Method::Post, Some("interrupt")) => {
            if let Err(value) = store.get(id) {
                return store_error(request, value);
            }
            match lifecycle.interrupt(id) {
                Ok(LifecycleReply::Interrupted { forced }) => respond_json(
                    request,
                    200,
                    &serde_json::to_vec(&InterruptResponse {
                        status: ApiAck::Interrupted,
                        forced,
                    })
                    .unwrap(),
                ),
                Ok(_) | Err(LifecycleError::NotFound) => {
                    error(request, 409, "session_not_running", "no active API turn")
                }
                Err(value) => lifecycle_error(request, value),
            }
        }
        (Method::Delete, None) => match lifecycle.kill(id) {
            Ok(_) => respond_json(request, 200, br#"{"status":"terminated"}"#),
            Err(value) => lifecycle_error(request, value),
        },
        (Method::Post, Some("turns")) => {
            let key = header(&request, "Idempotency-Key");
            let Some(body) = read_body(&mut request)
                .ok()
                .and_then(|body| serde_json::from_slice::<SubmitTurnRequest>(&body).ok())
            else {
                return error(
                    request,
                    400,
                    "invalid_request",
                    "expected message and optional interrupt_running",
                );
            };
            let record = match store.get(id) {
                Ok(record) => record,
                Err(value) => return store_error(request, value),
            };
            // A retry must be answerable from durable idempotency state before
            // constructing a resume plan: a just-started first turn may not
            // yet have emitted its provider identity. Lifecycle repeats this
            // check under its per-session gate for the concurrent case.
            let request_fingerprint = fingerprint(&body.message, body.interrupt_running);
            if let Some(key) = key.as_ref() {
                if let Some(entry) = record.idempotency.iter().find(|entry| entry.key == *key) {
                    if entry.request_fingerprint != request_fingerprint {
                        return lifecycle_error(request, LifecycleError::IdempotencyConflict);
                    }
                    return respond_json(
                        request,
                        200,
                        &serde_json::to_vec(&TurnResponse {
                            session_id: id,
                            turn_id: entry.turn_id.clone(),
                            generation: None,
                            status: ApiAck::Replayed,
                        })
                        .unwrap(),
                    );
                }
            }
            if body.message.trim().is_empty() || body.message.len() > MAX_MESSAGE_BYTES {
                return error(
                    request,
                    400,
                    "invalid_request",
                    "message must be non-empty and at most 64 KiB",
                );
            }
            match lifecycle.submit_managed(
                id,
                |record| turn_plan(record, body.message).map_err(LifecycleError::Launch),
                key,
                request_fingerprint,
                body.interrupt_running,
            ) {
                Ok(LifecycleReply::Started {
                    generation,
                    turn_id,
                }) => respond_json(
                    request,
                    202,
                    &serde_json::to_vec(&TurnResponse {
                        session_id: id,
                        turn_id,
                        generation: Some(generation),
                        status: ApiAck::Started,
                    })
                    .unwrap(),
                ),
                Ok(LifecycleReply::Replayed { turn_id }) => respond_json(
                    request,
                    200,
                    &serde_json::to_vec(&TurnResponse {
                        session_id: id,
                        turn_id,
                        generation: None,
                        status: ApiAck::Replayed,
                    })
                    .unwrap(),
                ),
                Ok(LifecycleReply::SessionBusy) => error(
                    request,
                    409,
                    "session_busy",
                    "an API turn is already active",
                ),
                Ok(_) => error(request, 409, "session_busy", "session cannot accept a turn"),
                Err(value) => lifecycle_error(request, value),
            }
        }
        _ => error(request, 404, "not_found", "API route not found"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::platform::fs::TemporaryDirectory;

    fn record(temp: &TemporaryDirectory, backend: ApiSessionBackend) -> ApiSessionRecord {
        ApiSessionStore::new(temp.path())
            .create(CreateApiSession {
                backend,
                cwd: temp.path().to_path_buf(),
                name: Some("api-test".to_string()),
                origin: crate::session_origin::SessionOrigin::Test,
                resolved_settings: ResolvedApiSessionSettings {
                    model: Some("test-model".to_string()),
                    safe: true,
                    model_provider: None,
                    harness: None,
                    routing_mode: None,
                },
            })
            .unwrap()
    }

    #[test]
    fn create_body_carries_the_declared_origin_verbatim() {
        use crate::session_origin::SessionOrigin;
        for origin in SessionOrigin::ALL {
            let body = format!(
                r#"{{"backend":"claude","cwd":"/","origin":"{}"}}"#,
                origin.as_str()
            );
            let dto: CreateSessionRequest = serde_json::from_str(&body).unwrap();
            assert_eq!(dto.origin, origin);
        }
        let absent: CreateSessionRequest =
            serde_json::from_str(r#"{"backend":"claude","cwd":"/"}"#).unwrap();
        assert_eq!(absent.origin, SessionOrigin::Daemon);
        assert!(serde_json::from_str::<CreateSessionRequest>(
            r#"{"backend":"claude","cwd":"/","origin":"bogus"}"#
        )
        .is_err());
    }

    #[test]
    fn acks_keep_their_wire_text() {
        for (ack, text) in [
            (ApiAck::Started, "started"),
            (ApiAck::Replayed, "replayed"),
            (ApiAck::Interrupted, "interrupted"),
        ] {
            assert_eq!(serde_json::to_value(ack).unwrap(), text);
        }
    }

    #[test]
    fn events_query_is_bounded_and_reports_retention_gap() {
        assert_eq!(
            events_query("/v1/sessions/a/events?after=2&limit=3", 9).unwrap(),
            (2, 3, true)
        );
        assert!(events_query("/v1/sessions/a/events?after=no", 1).is_err());
        assert!(events_query("/v1/sessions/a/events?limit=129", 1).is_err());
        assert!(events_query("/v1/sessions/a/events?cursor=1", 1).is_err());
    }

    #[test]
    fn stored_cwd_is_the_only_plan_cwd_and_initial_backends_are_typed() {
        let temp = TemporaryDirectory::new().unwrap();
        let claude = record(&temp, ApiSessionBackend::Claude);
        let claude_plan = turn_plan(&claude, "hello".to_string()).unwrap();
        assert_eq!(
            claude_plan.cwd.as_deref(),
            Some(claude.cwd.to_string_lossy().as_ref())
        );
        assert_eq!(claude_plan.backend, ApiSessionBackend::Claude);
        assert!(claude_plan
            .command
            .windows(2)
            .any(|pair| pair[0] == "--session-id"));
        let codex = record(&temp, ApiSessionBackend::Codex);
        let codex_plan = turn_plan(&codex, "hello".to_string()).unwrap();
        assert_eq!(codex_plan.backend, ApiSessionBackend::Codex);
        assert!(codex_plan.command.iter().any(|part| part == "exec"));
        assert!(codex_plan
            .command
            .windows(2)
            .any(|pair| pair == ["-m", "test-model"]));

        let mut codex_default = record(&temp, ApiSessionBackend::Codex);
        codex_default.resolved_settings.model = None;
        let default_plan = turn_plan(&codex_default, "hello".to_string()).unwrap();
        assert!(
            default_plan
                .command
                .windows(2)
                .any(|pair| pair == ["-m", "gpt-6.3-astra"]),
            "default Codex session turn must use server-default Astra 6.3: {:?}",
            default_plan.command
        );
        assert!(
            default_plan
                .command
                .windows(2)
                .any(|pair| pair == ["-c", "model_reasoning_effort=\"medium\""]),
            "default Codex session turn must use server-default effort: {:?}",
            default_plan.command
        );

        let mut codex_alias = record(&temp, ApiSessionBackend::Codex);
        codex_alias.resolved_settings.model = Some("astra@low".into());
        let alias_plan = turn_plan(&codex_alias, "hello".to_string()).unwrap();
        assert!(alias_plan
            .command
            .windows(2)
            .any(|pair| pair == ["-m", "gpt-6.3-astra"]));
        assert!(alias_plan
            .command
            .windows(2)
            .any(|pair| pair == ["-c", "model_reasoning_effort=\"low\""]));
        assert!(turn_plan(&claude, " ".to_string()).is_err());
    }

    #[test]
    fn antigravity_turns_use_native_ndjson_and_resume_by_google_id() {
        let temp = TemporaryDirectory::new().unwrap();
        let mut session = record(&temp, ApiSessionBackend::Antigravity);
        session.resolved_settings.model = Some("gemini-model".into());
        let safe_plan = turn_plan(&session, "hello".into()).unwrap();
        assert_eq!(safe_plan.backend, ApiSessionBackend::Antigravity);
        assert_eq!(
            &safe_plan.command[1..],
            [
                "--model",
                "gemini-model",
                "--print",
                "hello",
                "--output-format",
                "stream-json"
            ]
        );
        session.resolved_settings.safe = false;
        let plan = turn_plan(&session, "hello".into()).unwrap();
        assert_eq!(plan.backend, ApiSessionBackend::Antigravity);
        assert_eq!(
            &plan.command[1..],
            [
                "--dangerously-skip-permissions",
                "--model",
                "gemini-model",
                "--print",
                "hello",
                "--output-format",
                "stream-json"
            ]
        );
        session.generation = 1;
        assert!(turn_plan(&session, "again".into()).is_err());
        session.provider_session_id = Some("google-id".into());
        let resumed = turn_plan(&session, "again".into()).unwrap();
        assert!(resumed
            .command
            .windows(2)
            .any(|args| args == ["--conversation", "google-id"]));
    }

    #[test]
    fn antigravity_retries_when_a_failed_first_turn_has_no_google_id() {
        use super::super::api_sessions::ApiTurnState;

        let temp = TemporaryDirectory::new().unwrap();
        let initial = record(&temp, ApiSessionBackend::Antigravity);
        let store = ApiSessionStore::new(temp.path());
        let turn = store
            .begin_turn(&initial.id, "failed-first".into())
            .unwrap();
        let mut session = store
            .finish_turn(&initial.id, &turn.id, ApiTurnState::Failed, None)
            .unwrap();
        session.resolved_settings.safe = false;
        let plan = turn_plan(&session, "retry".into()).unwrap();
        assert!(session.provider_session_id.is_none());
        assert!(!plan.command.iter().any(|arg| arg == "--conversation"));
    }

    #[test]
    fn provider_identity_is_required_only_after_initial_generation() {
        let temp = TemporaryDirectory::new().unwrap();
        let store = ApiSessionStore::new(temp.path());
        let record = record(&temp, ApiSessionBackend::Claude);
        let turn = store.begin_turn(&record.id, "turn-1".to_string()).unwrap();
        store
            .finish_turn(
                &record.id,
                &turn.id,
                super::super::api_sessions::ApiTurnState::Completed,
                Some("exit_0".to_string()),
            )
            .unwrap();
        assert!(turn_plan(&store.get(&record.id).unwrap(), "resume".to_string()).is_err());
        store
            .set_provider_session_id(&record.id, "provider-1".to_string())
            .unwrap();
        let plan = turn_plan(&store.get(&record.id).unwrap(), "resume".to_string()).unwrap();
        assert!(plan
            .command
            .windows(2)
            .any(|pair| pair[0] == "--resume" && pair[1] == "provider-1"));
    }

    #[test]
    fn event_page_reports_a_gap_and_never_exceeds_the_contract_limit() {
        let temp = TemporaryDirectory::new().unwrap();
        let store = ApiSessionStore::new(temp.path());
        let record = record(&temp, ApiSessionBackend::Claude);
        for cursor in 0..3 {
            store
                .append_event(
                    &record.id,
                    None,
                    "opaque".into(),
                    serde_json::json!({"cursor": cursor}),
                )
                .unwrap();
        }
        let loaded = store.get(&record.id).unwrap();
        let first = loaded.events.front().unwrap().cursor;
        assert_eq!(
            events_query("/v1/sessions/a/events?after=0&limit=128", first)
                .unwrap()
                .2,
            first > 1
        );
        assert!(events_query("/v1/sessions/a/events?after=1&limit=0", first).is_err());
    }

    #[test]
    fn daemon_codex_model_arg_maps_family_aliases_and_preserves_effort_suffix() {
        let mut choice = crate::codex_runtime::active_choice().clone();
        choice.astra = "gpt-6.4-astra".to_string();
        assert_eq!(
            map_codex_daemon_model_arg("astra@low", ModelProvider::Codex, &choice),
            "gpt-6.4-astra@low"
        );
        assert_eq!(
            map_codex_daemon_model_arg("codex-astra", ModelProvider::Codex, &choice),
            "gpt-6.4-astra"
        );
        assert_eq!(
            map_codex_daemon_model_arg("gpt-6.3-astra@high", ModelProvider::Codex, &choice),
            "gpt-6.3-astra@high"
        );
    }
}
