//! Captured JSONL execution for one durable API-session generation.
//!
//! This is intentionally not an HTTP handler or lifecycle-control state
//! machine. It only launches an already canonical headless `LaunchPlan`,
//! drains it independently of consumers, and seals durable turn metadata.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use running_process::{NativeProcess, ProcessConfig, ReadStatus, StderrMode, StdinMode};
use serde_json::{json, Value};

use crate::command::LaunchPlan;
use crate::process_identity::ProcessIdentity;
use crate::win_creation_flags::invisible_helper_creationflags;

use super::api_sessions::{
    ApiEventKind, ApiSessionBackend, ApiSessionStore, ApiSessionStoreError, ApiTurnRecord,
    ApiTurnState,
};
use super::headless_adapter::{parse_backend_event, BackendEvent, ManagedTurnPlan};
use super::paths::api_turn_log_path;
use super::types::unix_millis_now;

const RAW_LOG_MAX_BYTES: u64 = 1024 * 1024;
const EVENT_LINE_MAX_BYTES: usize = 8 * 1024;

/// Captured API turns do not post dashboard telemetry. Never pass the
/// dashboard capability to a subprocess whose complete output is
/// persisted in an API-readable raw log.
///
/// `client_env` is the creating client's environment, layered over the
/// daemon's by `io_helpers::child_env_from` (#933/#1157). An empty slice
/// is the documented fallback and is what every call site passes today:
/// an API session is created over HTTP and its durable record carries no
/// environment, so there is nothing to forward yet. #933 owns adding the
/// field; until then this is byte-for-byte the previous behaviour.
/// Read by the MCP bridge's `board_*` tools (docs/architecture/agent-board.md).
pub(crate) const BOARD_ID_ENV: &str = "CLUD_BOARD_ID";
/// The board id of the agent that created the session (its card's `parent`),
/// so the sub-agent can report back without being told who asked.
const BOARD_PARENT_ENV: &str = "CLUD_BOARD_PARENT";

fn api_turn_env(client_env: &[(String, String)], unsafe_mode: bool) -> Vec<(String, String)> {
    super::io_helpers::child_env_from_login_base(Vec::new(), client_env, unsafe_mode)
        .into_iter()
        .filter(|(key, _)| {
            key != crate::log_event::ENV_DAEMON_HTTP_TOKEN
                && key != crate::log_event::ENV_DAEMON_HTTP_SERVER
        })
        .collect()
}

/// The exact `ProcessConfig` a captured turn spawns with. Extracted so
/// the client-env routing is testable: this is the value handed to
/// `NativeProcess::new`, not a reconstruction of it.
///
/// The API session id becomes the agent's bulletin-board address, so the
/// client that created the session can message the agent it is running.
fn turn_process_config(
    command: Vec<String>,
    cwd: std::path::PathBuf,
    client_env: &[(String, String)],
    session_id: &str,
    unsafe_mode: bool,
) -> ProcessConfig {
    let mut env = api_turn_env(client_env, unsafe_mode);
    env.retain(|(key, _)| {
        key != BOARD_ID_ENV
            && key != BOARD_PARENT_ENV
            && key != super::board_client::BOARD_OWNER_ENV
            && !crate::soul::is_soul_strip_key(key)
    });
    env.push((BOARD_ID_ENV.to_string(), session_id.to_string()));
    env.push((
        super::board_client::BOARD_OWNER_ENV.to_string(),
        session_id.to_string(),
    ));
    if let Some(parent) = super::board::agent_card(session_id)
        .map(|card| card.parent)
        .filter(|parent| !parent.is_empty())
    {
        env.push((BOARD_PARENT_ENV.to_string(), parent));
    }
    ProcessConfig {
        command: crate::subprocess::command_spec_for_subprocess(command),
        cwd: Some(cwd),
        env: Some(env),
        capture: true,
        stderr_mode: StderrMode::Stdout,
        creationflags: invisible_helper_creationflags(),
        create_process_group: false,
        stdin_mode: StdinMode::Null,
        nice: None,
        address_space_limit_bytes: None,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ApiTurnLaunchError {
    #[error("{0}")]
    Store(ApiSessionStoreError),
    #[error("{0}")]
    Io(io::Error),
    #[error("{0}")]
    InvalidPlan(String),
}

impl From<ApiSessionStoreError> for ApiTurnLaunchError {
    fn from(value: ApiSessionStoreError) -> Self {
        Self::Store(value)
    }
}
impl From<io::Error> for ApiTurnLaunchError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}
/// Starts a subprocess-only API turn. `plan` must be produced by the typed
/// headless adapter; this boundary rejects a missing or mismatched cwd rather
/// than inheriting the daemon's working directory.
///
/// Forwards no client environment: [`launch_captured_turn_with_client_env`]
/// with an empty slice, i.e. the pre-#1209 daemon-env behaviour.
pub fn launch_captured_turn(
    store: ApiSessionStore,
    session_id: &str,
    plan: LaunchPlan,
) -> Result<Arc<NativeProcess>, ApiTurnLaunchError> {
    launch_captured_turn_with_client_env(store, session_id, plan, &[])
}

/// [`launch_captured_turn`], with the creating client's environment layered
/// over the daemon's (#933/#1157). A caller with no client env in hand
/// passes `&[]` and gets the pre-#1209 daemon-env behaviour unchanged; the
/// live wiring waits on #933 adding an env to the durable API session
/// record, since that record is the only place a client env could come
/// from once the HTTP request that created it has returned.
pub fn launch_captured_turn_with_client_env(
    store: ApiSessionStore,
    session_id: &str,
    plan: LaunchPlan,
    client_env: &[(String, String)],
) -> Result<Arc<NativeProcess>, ApiTurnLaunchError> {
    let plan = ManagedTurnPlan::from_launch(plan).map_err(ApiTurnLaunchError::InvalidPlan)?;
    let session = store.get(session_id)?;
    let plan_cwd = plan.cwd.as_ref().map(Path::new).ok_or_else(|| {
        ApiTurnLaunchError::InvalidPlan("headless turn plan omitted cwd".to_string())
    })?;
    if plan_cwd != session.cwd.as_path() {
        return Err(ApiTurnLaunchError::InvalidPlan(
            "headless turn plan cwd differs from persisted API session cwd".to_string(),
        ));
    }
    let backend = session.backend;
    if plan.backend != backend {
        return Err(ApiTurnLaunchError::InvalidPlan(
            "headless turn backend differs from logical session backend".to_string(),
        ));
    }
    let turn_id = format!(
        "turn-{}-{}",
        session.generation.saturating_add(1),
        unix_millis_now()
    );
    let turn = store.begin_turn(session_id, turn_id)?;
    launch_claimed_turn_with_client_env(store, session_id, plan, turn, client_env)
}

/// Starts an already-durably-claimed generation.  Lifecycle admission must
/// claim before process creation so duplicate concurrent requests cannot spawn
/// two children between an idempotency check and ledger write.
///
/// Forwards no client environment: [`launch_claimed_turn_with_client_env`]
/// with an empty slice, i.e. the pre-#1209 daemon-env behaviour.
pub(super) fn launch_claimed_turn(
    store: ApiSessionStore,
    session_id: &str,
    plan: ManagedTurnPlan,
    turn: ApiTurnRecord,
) -> Result<Arc<NativeProcess>, ApiTurnLaunchError> {
    launch_claimed_turn_with_client_env(store, session_id, plan, turn, &[])
}

/// [`launch_claimed_turn`], with the creating client's environment layered
/// over the daemon's (#933/#1157). A caller with no client env in hand
/// passes `&[]` and gets the pre-#1209 daemon-env behaviour unchanged; the
/// live wiring waits on #933 adding an env to the durable API session
/// record, since that record is the only place a client env could come
/// from once the HTTP request that created it has returned.
pub(super) fn launch_claimed_turn_with_client_env(
    store: ApiSessionStore,
    session_id: &str,
    plan: ManagedTurnPlan,
    turn: ApiTurnRecord,
    client_env: &[(String, String)],
) -> Result<Arc<NativeProcess>, ApiTurnLaunchError> {
    let session = store.get(session_id)?;
    let plan_cwd = plan.cwd.as_ref().map(Path::new).ok_or_else(|| {
        ApiTurnLaunchError::InvalidPlan("headless turn plan omitted cwd".to_string())
    })?;
    if plan_cwd != session.cwd.as_path() {
        return Err(ApiTurnLaunchError::InvalidPlan(
            "headless turn plan cwd differs from persisted API session cwd".to_string(),
        ));
    }
    let backend = session.backend;
    if plan.backend != backend {
        return Err(ApiTurnLaunchError::InvalidPlan(
            "headless turn backend differs from logical session backend".to_string(),
        ));
    }
    if session.current_turn_id.as_deref() != Some(turn.id.as_str()) {
        return Err(ApiTurnLaunchError::InvalidPlan(
            "claimed API turn is no longer current".to_string(),
        ));
    }
    if let Some(harness) = crate::backend::Backend::from_settings_str(backend.as_str()) {
        crate::launch_setup::prepare_worker_assets(harness);
    }
    let overlay = plan.overlay;
    let resurrect_ctx = plan.resurrect_token.map(|token| ResurrectObserveContext {
        token,
        cwd: session.cwd.to_string_lossy().into_owned(),
    });
    let mut config = turn_process_config(
        plan.command,
        session.cwd.clone(),
        client_env,
        session_id,
        plan.unsafe_mode,
    );
    apply_turn_plan_env(
        &mut config,
        plan.soul_env,
        resurrect_ctx.as_ref().map(|ctx| ctx.token.as_str()),
    );
    if backend == ApiSessionBackend::Antigravity {
        config.stderr_mode = StderrMode::Pipe;
    }
    let process = Arc::new(NativeProcess::new(config));
    let admission =
        super::session_admission::SessionAdmission::acquire(false).and_then(|admission| {
            process
                .start()
                .map_err(|error| io::Error::other(error.to_string()))?;
            Ok(admission)
        });
    let admission = admission.inspect_err(|_| {
        let _ = store.finish_turn(
            session_id,
            &turn.id,
            ApiTurnState::Failed,
            Some("spawn_failed".to_string()),
        );
        super::board::release_session_turn(session_id, &turn.id);
    })?;
    super::board::activate_session_turn(&session, &turn.id);
    if let Some(pid) = process.pid() {
        let _ = store.set_turn_root_identity(
            session_id,
            &turn.id,
            ProcessIdentity::observe(pid).unwrap_or_else(|| ProcessIdentity::pid_only(pid)),
        );
    }
    let log = api_turn_log_path(store.state_dir(), session_id, turn.generation);
    let drain_handle = {
        let (p, s, sid, tid) = (
            Arc::clone(&process),
            store.clone(),
            session_id.to_string(),
            turn.id.clone(),
        );
        thread::spawn(move || drain_jsonl(p, s, sid, tid, backend, log, resurrect_ctx))
    };
    let (wait_process, wait_session, wait_turn) =
        (Arc::clone(&process), session_id.to_string(), turn.id);
    thread::spawn(move || {
        let _overlay = overlay;
        let code =
            crate::subprocess::wait_for_subprocess_exit(&wait_process, Duration::from_secs(5))
                .unwrap_or(1);
        drop(admission);
        let (state, reason) = turn_completion(code, backend, drain_handle);
        let _ = store.finish_turn(&wait_session, &wait_turn, state, Some(reason));
        super::board::release_session_turn(&wait_session, &wait_turn);
    });
    Ok(process)
}

fn apply_turn_plan_env(
    config: &mut ProcessConfig,
    soul_env: Vec<(String, String)>,
    resurrect_token: Option<&str>,
) {
    if let Some(ref mut env) = config.env {
        if !soul_env.is_empty() {
            env.extend(soul_env);
        }
        crate::resurrect::apply_token_env(env, resurrect_token);
    }
}

struct ResurrectObserveContext {
    token: String,
    cwd: String,
}

fn turn_completion(
    code: i32,
    backend: ApiSessionBackend,
    drain_handle: thread::JoinHandle<Option<bool>>,
) -> (ApiTurnState, String) {
    let drain = crate::sync::join(
        drain_handle,
        crate::sync::Deadline::after(Duration::from_secs(5)),
    );
    match (code, backend, drain) {
        (0, _, Err(crate::sync::JoinError::TimedOut(_))) => {
            (ApiTurnState::Failed, "output_drain_timeout".into())
        }
        (0, _, Err(crate::sync::JoinError::Panicked(_))) => {
            (ApiTurnState::Failed, "output_drain_panicked".into())
        }
        (0, ApiSessionBackend::Antigravity, Ok(None)) => {
            (ApiTurnState::Failed, "missing_result".into())
        }
        (0, ApiSessionBackend::Antigravity, Ok(Some(true))) => {
            (ApiTurnState::Failed, "backend_result_error".into())
        }
        (0, _, _) => (ApiTurnState::Completed, "exit_0".into()),
        (code, _, _) => (ApiTurnState::Failed, format!("exit_{code}")),
    }
}
fn drain_jsonl(
    process: Arc<NativeProcess>,
    store: ApiSessionStore,
    session_id: String,
    turn_id: String,
    backend: ApiSessionBackend,
    log_path: std::path::PathBuf,
    resurrect: Option<ResurrectObserveContext>,
) -> Option<bool> {
    let mut result = None;
    let mut observe = |event: running_process::StreamEvent| {
        super::board::touch_session_turn(&session_id, &turn_id);
        let provider_output = backend != ApiSessionBackend::Antigravity
            || event.stream == running_process::StreamKind::Stdout;
        if let Some(failed) = observe_line_with_resurrect(
            &store,
            &session_id,
            &turn_id,
            backend,
            &event.line,
            &log_path,
            provider_output,
            resurrect.as_ref(),
        ) {
            result = Some(failed);
        }
    };
    loop {
        match process.read_combined(Some(Duration::from_millis(100))) {
            ReadStatus::Line(event) => observe(event),
            ReadStatus::Timeout => {
                if process.returncode().is_some() {
                    break;
                }
            }
            ReadStatus::Eof => break,
        }
    }
    // Exit is not end of output: the last lines can reach the capture queue
    // after the exit code on a loaded machine. `wait` runs running-process's
    // bounded capture drain, so the queue is complete once it returns (#2159).
    crate::subprocess::wait_for_capture_drain(
        &process,
        Duration::from_secs(2),
        "api_turn_controller",
    );
    process.drain_combined().into_iter().for_each(observe);
    result
}

#[cfg(test)]
fn observe_line(
    store: &ApiSessionStore,
    session_id: &str,
    turn_id: &str,
    backend: ApiSessionBackend,
    bytes: &[u8],
    log_path: &Path,
    provider_output: bool,
) -> Option<bool> {
    observe_line_with_resurrect(
        store,
        session_id,
        turn_id,
        backend,
        bytes,
        log_path,
        provider_output,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn observe_line_with_resurrect(
    store: &ApiSessionStore,
    session_id: &str,
    turn_id: &str,
    backend: ApiSessionBackend,
    bytes: &[u8],
    log_path: &Path,
    provider_output: bool,
    resurrect: Option<&ResurrectObserveContext>,
) -> Option<bool> {
    append_raw_line(log_path, bytes);
    let line = String::from_utf8_lossy(bytes).to_string();
    let raw = truncate(&line);
    if !provider_output {
        let _ = store.append_event(
            session_id,
            Some(turn_id.to_string()),
            ApiEventKind::BackendDiagnostic,
            json!({"line": raw}),
        );
        return None;
    }
    let _ = store.append_event(
        session_id,
        Some(turn_id.to_string()),
        ApiEventKind::RawJsonl,
        json!({"line": raw}),
    );
    match parse_backend_event(backend, &line) {
        BackendEvent::ProviderSessionId(id) => {
            observe_identity(store, session_id, turn_id, &id);
            if backend == ApiSessionBackend::Codex {
                if let Some(ctx) = resurrect {
                    crate::resurrect::observe_codex_thread(
                        Some(store.state_dir()),
                        Some(&ctx.token),
                        &id,
                        Some(&ctx.cwd),
                    );
                }
            }
        }
        BackendEvent::Opaque(value) => {
            let _ = store.append_event(
                session_id,
                Some(turn_id.to_string()),
                ApiEventKind::BackendEvent,
                bounded_value(value),
            );
        }
        BackendEvent::AntigravityResult {
            id,
            payload,
            failed,
        } => {
            if let Some(id) = id {
                observe_identity(store, session_id, turn_id, &id);
            }
            let _ = store.append_event(
                session_id,
                Some(turn_id.to_string()),
                ApiEventKind::BackendResult,
                bounded_antigravity_result(payload),
            );
            return Some(failed);
        }
        BackendEvent::Malformed { line, error } => {
            let _ = store.append_event(
                session_id,
                Some(turn_id.to_string()),
                ApiEventKind::BackendMalformed,
                json!({"line": truncate(&line), "error": error}),
            );
        }
    }
    None
}

fn observe_identity(store: &ApiSessionStore, session_id: &str, turn_id: &str, id: &str) {
    if matches!(
        store.observe_provider_session_id(session_id, turn_id, id),
        Ok(true)
    ) {
        let _ = store.append_event(
            session_id,
            Some(turn_id.to_string()),
            ApiEventKind::ProviderIdentity,
            json!({"provider_session_id": id}),
        );
    }
}

fn append_raw_line(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if fs::metadata(path).map(|m| m.len()).unwrap_or(0) >= RAW_LOG_MAX_BYTES {
        let _ = fs::rename(path, path.with_extension("jsonl.1"));
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(bytes);
        let _ = file.write_all(b"\n");
    }
}
fn truncate(value: &str) -> String {
    value.chars().take(EVENT_LINE_MAX_BYTES).collect()
}
fn bounded_value(value: Value) -> Value {
    if serde_json::to_vec(&value)
        .map(|b| b.len())
        .unwrap_or(usize::MAX)
        <= EVENT_LINE_MAX_BYTES
    {
        value
    } else {
        json!({"truncated": true})
    }
}

fn bounded_antigravity_result(value: Value) -> Value {
    if serde_json::to_vec(&value).is_ok_and(|bytes| bytes.len() <= EVENT_LINE_MAX_BYTES) {
        return value;
    }
    let text = |key: &str, limit: usize| {
        value[key]
            .as_str()
            .map(|text| text.chars().take(limit).collect::<String>())
    };
    let usage = &value["usage"];
    let usage = serde_json::to_vec(usage)
        .is_ok_and(|bytes| bytes.len() <= 1024)
        .then_some(usage);
    json!({
        "conversation_id": text("conversation_id", 64),
        "status": text("status", 32),
        "response": text("response", 700),
        "error": text("error", 200),
        "usage": usage,
        "truncated": true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::api_sessions::{CreateApiSession, ResolvedApiSessionSettings};
    use kernal_api::platform::fs::TemporaryDirectory;
    fn store() -> (TemporaryDirectory, ApiSessionStore, String) {
        let temp = TemporaryDirectory::new().unwrap();
        let store = ApiSessionStore::new(temp.path());
        let record = store
            .create(CreateApiSession {
                backend: ApiSessionBackend::Claude,
                cwd: temp.path().to_path_buf(),
                name: None,
                origin: crate::session_origin::SessionOrigin::Test,
                resolved_settings: ResolvedApiSessionSettings {
                    model: None,
                    safe: true,
                    model_provider: None,
                    harness: None,
                    routing_mode: None,
                },
            })
            .unwrap();
        (temp, store, record.id)
    }
    #[test]
    fn observes_identity_opaque_and_malformed_without_unbounded_events() {
        let (temp, store, id) = store();
        let turn = store.begin_turn(&id, "turn-a".to_string()).unwrap();
        let log = api_turn_log_path(temp.path(), &id, turn.generation);
        observe_line(
            &store,
            &id,
            &turn.id,
            ApiSessionBackend::Claude,
            br#"{"type":"system","subtype":"init","session_id":"provider-a"}"#,
            &log,
            true,
        );
        observe_line(
            &store,
            &id,
            &turn.id,
            ApiSessionBackend::Claude,
            br#"{"type":"future"}"#,
            &log,
            true,
        );
        observe_line(
            &store,
            &id,
            &turn.id,
            ApiSessionBackend::Claude,
            b"not json",
            &log,
            true,
        );
        for _ in 0..600 {
            observe_line(
                &store,
                &id,
                &turn.id,
                ApiSessionBackend::Claude,
                br#"{"type":"progress"}"#,
                &log,
                true,
            );
        }
        let record = store.get(&id).unwrap();
        assert_eq!(record.provider_session_id.as_deref(), Some("provider-a"));
        assert_eq!(
            record.events.len(),
            super::super::api_sessions::DEFAULT_EVENT_LIMIT
        );
        assert!(log.exists());
    }

    #[test]
    fn codex_identity_is_persisted_before_turn_completion() {
        let (temp, store, id) = store();
        let turn = store.begin_turn(&id, "turn-codex".to_string()).unwrap();
        let log = api_turn_log_path(temp.path(), &id, turn.generation);
        observe_line(
            &store,
            &id,
            &turn.id,
            ApiSessionBackend::Codex,
            br#"{"type":"thread.started","thread_id":"thread-a"}"#,
            &log,
            true,
        );
        let record = store.get(&id).unwrap();
        assert_eq!(record.provider_session_id.as_deref(), Some("thread-a"));
        assert_eq!(record.current_turn_id.as_deref(), Some(turn.id.as_str()));
    }

    #[test]
    fn antigravity_keeps_result_usage_and_treats_stderr_as_diagnostic() {
        let (temp, store, id) = store();
        let turn = store.begin_turn(&id, "turn-agy".into()).unwrap();
        let log = api_turn_log_path(temp.path(), &id, turn.generation);
        let result = br#"{"event":"result","result":{"conversation_id":"google-id","status":"ERROR","error":"denied","usage":{"total_tokens":12}}}"#;
        assert_eq!(
            observe_line(
                &store,
                &id,
                &turn.id,
                ApiSessionBackend::Antigravity,
                result,
                &log,
                false
            ),
            None
        );
        assert!(store.get(&id).unwrap().provider_session_id.is_none());
        assert_eq!(
            observe_line(
                &store,
                &id,
                &turn.id,
                ApiSessionBackend::Antigravity,
                result,
                &log,
                true
            ),
            Some(true)
        );
        let record = store.get(&id).unwrap();
        assert_eq!(record.provider_session_id.as_deref(), Some("google-id"));
        let result = record
            .events
            .iter()
            .find(|event| event.kind == "backend_result")
            .unwrap();
        assert_eq!(result.data["error"], "denied");
        assert_eq!(result.data["usage"]["total_tokens"], 12);
    }

    #[test]
    fn late_antigravity_results_cannot_replace_the_current_identity() {
        let (_temp, store, id) = store();
        let previous = store.begin_turn(&id, "previous".into()).unwrap();
        store
            .finish_turn(&id, &previous.id, ApiTurnState::Interrupted, None)
            .unwrap();
        let current = store.begin_turn(&id, "current".into()).unwrap();
        observe_identity(&store, &id, &current.id, "current-google-id");
        observe_identity(&store, &id, &previous.id, "stale-google-id");
        let record = store.get(&id).unwrap();
        assert_eq!(
            record.provider_session_id.as_deref(),
            Some("current-google-id")
        );
        assert_eq!(
            record
                .events
                .iter()
                .filter(|event| event.kind == "provider_identity")
                .count(),
            1
        );
    }

    #[test]
    fn oversized_antigravity_answers_keep_usage_and_error_evidence() {
        let result = bounded_antigravity_result(json!({
            "conversation_id": "google-id",
            "status": "ERROR",
            "response": "long".repeat(EVENT_LINE_MAX_BYTES),
            "error": "provider error",
            "usage": {"total_tokens": 12},
        }));
        assert_eq!(result["usage"]["total_tokens"], 12);
        assert_eq!(result["error"], "provider error");
        assert_eq!(result["truncated"], true);
        assert!(serde_json::to_vec(&result).unwrap().len() <= EVENT_LINE_MAX_BYTES);
    }

    #[test]
    fn raw_log_rotates_before_appending_next_line() {
        let (temp, store, id) = store();
        let turn = store.begin_turn(&id, "turn-log".to_string()).unwrap();
        let log = api_turn_log_path(temp.path(), &id, turn.generation);
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, vec![b'x'; RAW_LOG_MAX_BYTES as usize]).unwrap();
        observe_line(
            &store,
            &id,
            &turn.id,
            ApiSessionBackend::Claude,
            br#"{"type":"future"}"#,
            &log,
            true,
        );
        assert!(log.with_extension("jsonl.1").exists());
        assert_eq!(fs::read_to_string(&log).unwrap(), "{\"type\":\"future\"}\n");
    }

    #[test]
    fn captured_api_turn_environment_excludes_dashboard_capabilities() {
        assert!(!api_turn_env(&[], false)
            .iter()
            .any(|(key, _)| key == crate::log_event::ENV_DAEMON_HTTP_TOKEN
                || key == crate::log_event::ENV_DAEMON_HTTP_SERVER));
    }

    fn value_of<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// A literal pair list as the owned shape a client env is carried in.
    fn pairs(entries: &[(&str, &str)]) -> Vec<(String, String)> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    /// RED for #1209: `api_turn_env` called `io_helpers::child_env()` with
    /// no client env, so an API turn spawned with the daemon's frozen
    /// environment even when the creating client's was known. Asserted on
    /// the `ProcessConfig` that is literally handed to `NativeProcess`.
    #[test]
    fn an_api_turn_created_with_a_client_env_spawns_with_that_envs_path() {
        let home = TemporaryDirectory::new().unwrap();
        let home_str = home.path().to_string_lossy().into_owned();
        let client = pairs(&[
            ("PATH", "/client/only/bin"),
            ("HOME", home_str.as_str()),
            ("USERPROFILE", home_str.as_str()),
            ("CLUD_TEST_CLIENT_ONLY", "1"),
        ]);
        let cwd = home.path().to_path_buf();
        let config = turn_process_config(vec!["claude".to_string()], cwd, &client, "s1", false);
        // Borrowed, not moved out: a partial move of `config.env` would stop
        // compiling the day `ProcessConfig` grows a `Drop` impl upstream.
        let env = config
            .env
            .as_deref()
            .expect("captured turns pass an explicit env");
        let path = value_of(env, "PATH").expect("PATH must be present");
        assert!(
            path.ends_with("/client/only/bin"),
            "the client's PATH must reach the turn; got {path}"
        );
        assert_eq!(value_of(env, "CLUD_TEST_CLIENT_ONLY"), Some("1"));
        let token = crate::log_event::ENV_DAEMON_HTTP_TOKEN;
        let server = crate::log_event::ENV_DAEMON_HTTP_SERVER;
        assert_eq!(value_of(env, token), None);
        assert_eq!(value_of(env, server), None);
    }

    /// The empty slice must mean "exactly today's behaviour", not "empty
    /// environment" - every call site passes it until #933 gives the
    /// durable API session record an env. The assertion below scans all
    /// values instead of doing an exact-match `PATH` lookup — the live
    /// environment's PATH key is spelled `Path` on Windows, and
    /// `shim_session::prepend_to_path` matches it case-insensitively, so an
    /// exact-match `PATH` entry is absent there.
    #[test]
    fn no_client_env_falls_back_to_the_daemon_environment() {
        let temp = TemporaryDirectory::new().unwrap();
        let cwd = temp.path().to_path_buf();
        let config = turn_process_config(vec!["claude".to_string()], cwd, &[], "s1", false);
        let env = config
            .env
            .as_deref()
            .expect("captured turns pass an explicit env");
        assert_eq!(value_of(env, "IN_CLUD"), Some("1"));
        assert!(
            !env.iter().any(|(_, v)| v.contains("/client/only/bin")),
            "the empty slice must not pick up the sibling test's synthetic client PATH"
        );
    }

    #[test]
    fn the_session_id_is_the_turns_board_address() {
        let temp = TemporaryDirectory::new().unwrap();
        let client = vec![(BOARD_ID_ENV.to_string(), "stale".to_string())];
        let config = turn_process_config(
            vec!["claude".to_string()],
            temp.path().to_path_buf(),
            &client,
            "sess-42",
            false,
        );
        let env = config.env.as_deref().unwrap();
        assert_eq!(value_of(env, BOARD_ID_ENV), Some("sess-42"));
        assert_eq!(env.iter().filter(|(k, _)| k == BOARD_ID_ENV).count(), 1);
    }

    #[test]
    fn the_board_card_parent_is_exported_to_the_turn() {
        let temp = TemporaryDirectory::new().unwrap();
        crate::daemon::board::register_agent(crate::daemon::board::AgentUpdate {
            id: "sess-parented".to_string(),
            parent: Some("main-agent".to_string()),
            ..crate::daemon::board::AgentUpdate::default()
        })
        .unwrap();
        let client = vec![(BOARD_PARENT_ENV.to_string(), "stale".to_string())];
        let config = turn_process_config(
            vec!["codex".to_string()],
            temp.path().to_path_buf(),
            &client,
            "sess-parented",
            false,
        );
        let env = config.env.as_deref().unwrap();
        assert_eq!(value_of(env, BOARD_PARENT_ENV), Some("main-agent"));
        assert_eq!(env.iter().filter(|(k, _)| k == BOARD_PARENT_ENV).count(), 1);
    }
}
