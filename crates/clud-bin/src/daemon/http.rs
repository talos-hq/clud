//! Issue #183: in-process HTTP dashboard.
//!
//! Binds a second loopback `tiny_http::Server` alongside the IPC TCP
//! listener (`daemon/server.rs`). Serves three routes:
//!
//! - `GET /` / `GET /index.html` — the embedded single-page dashboard.
//! - `GET /state.json` — one consolidated JSON document with daemon meta,
//!   live sessions, GC tracked entries, repo visits, and aggregate stats.
//! - `POST /proc/reap` — body `{pid, start_time}`; kills a sampled process
//!   subtree from the Processes tab (#340).
//! - `POST /gc/purge` — body `{id?, kind?}`; delegates to the existing
//!   `GcOp::Purge` IPC op and returns `{removed, skipped}`.
//!
//! Loopback-only with a per-daemon capability: browser requests must target
//! an allowed Host and present the capability established by `clud ui`.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tiny_http::{Method, Request, Server};

use crate::dashboard_auth::{DashboardAccess, COOKIE_NAME};

use super::activity::DaemonActivity;
use super::gc_service::{GcRequestMsg, RegistryMsg, WORKER_REPLY_TIMEOUT};
use super::io_helpers::read_json_file;
use super::paths::{daemon_info_path, sessions_dir};
use super::process_utils::{identity_is_alive, pid_is_alive};
use super::runtime_config::TestRuntimeActivity;
use super::types::{
    CtrlCProfile, DaemonInfo, GcOp, GcReply, ListRow, RepoVisit, SessionKind, SessionSnapshot,
};
use crate::ctrl_c_track::{self, CtrlCEvent};
use crate::launch_log::{self, LaunchRecord};
use crate::session_registry::LiveSession;
use crate::sync::{Deadline, DeadlineTcpStream, Mutex, WaitError};

#[path = "http_response.rs"]
pub(crate) mod http_response;
use http_response::{
    find_body_start, json_error_bytes, read_body, respond_capability_bootstrap, respond_html,
    respond_json, respond_text,
};

/// Supplier of live session-registry rows. Injected at the dashboard
/// boundary so production wires in the redb-backed reader while unit
/// tests pass a no-op stub. This avoids env-var coupling between
/// parallel tests in `daemon::http::tests` (issue #190 follow-up: the
/// initial implementation that read `CLUD_SESSION_DB` directly inside
/// `build_dashboard_state` raced with `build_state_with_empty_state_dir_returns_zeros`
/// on macOS x86 CI).
pub(super) type LiveSessionsProvider =
    std::sync::Arc<dyn Fn() -> Vec<LiveSession> + Send + Sync + 'static>;

/// Test-only public entry point: spawn the dashboard HTTP listener for
/// telemetry-only scenarios (no GC backend). Integration tests under
/// `tests/integration/diagnostics/telemetry_endpoint.rs` use this to wire up the server without
/// taking on the `gc_service::RegistryMsg` type that the full
/// `spawn_dashboard` signature otherwise leaks.
pub fn spawn_dashboard_telemetry_only(
    state_dir: PathBuf,
    ipc_port: u16,
    started_at_unix: i64,
    telemetry: TelemetryStore,
    dashboard_token: String,
) -> Option<u16> {
    let live_provider: LiveSessionsProvider = std::sync::Arc::new(Vec::new);
    let tool_telemetry = ToolTelemetryStore::new();
    spawn_dashboard(
        state_dir,
        None,
        ipc_port,
        started_at_unix,
        live_provider,
        telemetry,
        tool_telemetry,
        dashboard_token,
    )
}

/// Production provider: reads the redb session registry under the
/// cross-process advisory lock. Errors are swallowed so a registry
/// hiccup never blanks the dashboard for sessions that *do* have
/// JSON snapshots.
pub(super) fn default_live_sessions_provider() -> LiveSessionsProvider {
    std::sync::Arc::new(|| {
        crate::session_registry::list_live_sessions_under_lock().unwrap_or_default()
    })
}

/// Bundled single-page dashboard. Vanilla JS, no build step. Polls
/// `/state.json` every 5s and renders the three tabs (Sessions / GC /
/// Repos) plus per-row and per-kind purge controls.
const DASHBOARD_HTML: &str = include_str!("../../assets/dashboard/index.html");

/// Hard cap on a POST request body so a misbehaving client can't OOM the
/// daemon. The purge payload is two short JSON fields; 16 KiB is generous.
const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024;

/// Issue #469 (beta): per-PID cap on telemetry entries. A runaway logger
/// can't grow this past N — oldest entries get dropped first.
const TELEMETRY_PER_PID_CAP: usize = 500;
const TOOL_TELEMETRY_CAP: usize = 1000;

/// Issue #469 — one telemetry record submitted by `clud log`. Mirrors
/// `log_event::TelemetryPayload` plus the daemon-added receive timestamp.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryEntry {
    pub parent_pid: u32,
    pub time_ms: u64,
    pub received_at_ms: u64,
    pub cmd: String,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
}

/// `POST /telemetry/log` body — same shape as the entry minus the
/// server-side `received_at_ms` timestamp (daemon assigns it).
#[derive(Debug, Clone, Deserialize)]
pub struct TelemetryIngest {
    pub parent_pid: u32,
    pub time_ms: u64,
    pub cmd: String,
    pub cwd: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Compact per-PID view returned inside `/state.json` — totals only, so
/// the polled summary stays bounded regardless of entry count. The
/// per-entry detail (with envs) lives behind `/telemetry/by-pid/<pid>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryPidSummary {
    pub parent_pid: u32,
    pub entry_count: usize,
    pub last_at_ms: u64,
}

/// Full per-PID payload returned by `GET /telemetry/by-pid/<pid>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryPidDetail {
    pub parent_pid: u32,
    pub entries: Vec<TelemetryEntry>,
}

// The dashboard only snapshots or updates bounded in-memory telemetry buffers.
const TELEMETRY_BUDGET: Duration = Duration::from_secs(2);

/// In-memory telemetry sink shared between the HTTP listener and any
/// other daemon component that wants to read it. Lifetime = daemon
/// lifetime; restart wipes it (persistence is a follow-up).
#[derive(Debug, Default, Clone)]
pub struct TelemetryStore {
    inner: Arc<Mutex<TelemetryStoreInner>>,
}

#[derive(Debug, Default)]
struct TelemetryStoreInner {
    by_pid: HashMap<u32, VecDeque<TelemetryEntry>>,
}

impl TelemetryStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append one entry. Trims the per-PID ring buffer to `TELEMETRY_PER_PID_CAP`
    /// (drop-oldest).
    pub fn push(&self, entry: TelemetryEntry) -> Result<(), WaitError> {
        let mut guard = self
            .inner
            .lock_for(Deadline::after(TELEMETRY_BUDGET), TELEMETRY_BUDGET)?;
        let dq = guard.by_pid.entry(entry.parent_pid).or_default();
        dq.push_back(entry);
        while dq.len() > TELEMETRY_PER_PID_CAP {
            dq.pop_front();
        }
        Ok(())
    }

    /// Per-PID summary keyed by parent_pid, sorted by last activity desc.
    pub fn summary(&self) -> Result<Vec<TelemetryPidSummary>, WaitError> {
        let guard = self
            .inner
            .lock_for(Deadline::after(TELEMETRY_BUDGET), TELEMETRY_BUDGET)?;
        let mut rows: Vec<_> = guard
            .by_pid
            .iter()
            .map(|(pid, dq)| {
                let last_at_ms = dq.back().map(|e| e.received_at_ms).unwrap_or(0);
                TelemetryPidSummary {
                    parent_pid: *pid,
                    entry_count: dq.len(),
                    last_at_ms,
                }
            })
            .collect();
        drop(guard);
        rows.sort_by_key(|row| std::cmp::Reverse(row.last_at_ms));
        Ok(rows)
    }

    /// Full per-PID detail or `None` if the PID has no entries.
    pub fn detail(&self, pid: u32) -> Result<Option<TelemetryPidDetail>, WaitError> {
        let guard = self
            .inner
            .lock_for(Deadline::after(TELEMETRY_BUDGET), TELEMETRY_BUDGET)?;
        Ok(guard.by_pid.get(&pid).map(|dq| TelemetryPidDetail {
            parent_pid: pid,
            entries: dq.iter().cloned().collect(),
        }))
    }
}

/// One `clud tool` invocation reported by the lightweight launcher.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallEntry {
    pub id: String,
    pub name: String,
    pub start_time_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_time_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_tail: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ToolEventIngest {
    pub event: String,
    pub id: String,
    pub name: String,
    pub start_time_ms: u64,
    #[serde(default)]
    pub end_time_ms: Option<u64>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub stderr_tail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolAggregateBucket {
    pub label: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub total: usize,
    pub success: usize,
    pub failed: usize,
    pub running: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolTelemetryView {
    pub entries: Vec<ToolCallEntry>,
    pub aggregate: Vec<ToolAggregateBucket>,
}

#[derive(Debug, Default, Clone)]
pub struct ToolTelemetryStore {
    inner: Arc<Mutex<ToolTelemetryStoreInner>>,
}

#[derive(Debug, Default)]
struct ToolTelemetryStoreInner {
    entries: VecDeque<ToolCallEntry>,
}

#[derive(Debug, Clone)]
struct DashboardTelemetryStores {
    telemetry: TelemetryStore,
    tool_telemetry: ToolTelemetryStore,
}

impl ToolTelemetryStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_event(&self, event: ToolEventIngest) -> Result<(), WaitError> {
        let mut guard = self
            .inner
            .lock_for(Deadline::after(TELEMETRY_BUDGET), TELEMETRY_BUDGET)?;
        match event.event.as_str() {
            "start" => {
                if let Some(existing) = guard.entries.iter_mut().find(|entry| entry.id == event.id)
                {
                    existing.name = event.name;
                    existing.start_time_ms = event.start_time_ms;
                    return Ok(());
                }
                guard.entries.push_back(ToolCallEntry {
                    id: event.id,
                    name: event.name,
                    start_time_ms: event.start_time_ms,
                    end_time_ms: None,
                    exit_code: None,
                    stderr_tail: None,
                });
                while guard.entries.len() > TOOL_TELEMETRY_CAP {
                    guard.entries.pop_front();
                }
            }
            "finish" => {
                if let Some(existing) = guard.entries.iter_mut().find(|entry| entry.id == event.id)
                {
                    existing.name = event.name;
                    existing.start_time_ms = event.start_time_ms;
                    existing.end_time_ms = event.end_time_ms;
                    existing.exit_code = event.exit_code;
                    existing.stderr_tail = event.stderr_tail;
                } else {
                    guard.entries.push_back(ToolCallEntry {
                        id: event.id,
                        name: event.name,
                        start_time_ms: event.start_time_ms,
                        end_time_ms: event.end_time_ms,
                        exit_code: event.exit_code,
                        stderr_tail: event.stderr_tail,
                    });
                }
                while guard.entries.len() > TOOL_TELEMETRY_CAP {
                    guard.entries.pop_front();
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub fn view(&self) -> Result<ToolTelemetryView, WaitError> {
        self.view_at(current_unix_millis())
    }

    fn view_at(&self, now_ms: u64) -> Result<ToolTelemetryView, WaitError> {
        let guard = self
            .inner
            .lock_for(Deadline::after(TELEMETRY_BUDGET), TELEMETRY_BUDGET)?;
        let mut entries: Vec<_> = guard.entries.iter().cloned().collect();
        drop(guard);
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.start_time_ms));
        Ok(ToolTelemetryView {
            aggregate: tool_aggregate_at(&entries, now_ms),
            entries,
        })
    }
}

fn tool_aggregate_at(entries: &[ToolCallEntry], now_ms: u64) -> Vec<ToolAggregateBucket> {
    let mut buckets = Vec::new();
    push_tool_bucket(
        &mut buckets,
        "last 10s",
        now_ms.saturating_sub(10_000),
        now_ms,
    );
    push_tool_bucket(
        &mut buckets,
        "10-20s",
        now_ms.saturating_sub(20_000),
        now_ms.saturating_sub(10_000),
    );
    push_tool_bucket(
        &mut buckets,
        "20-30s",
        now_ms.saturating_sub(30_000),
        now_ms.saturating_sub(20_000),
    );
    for minute in 1..=10 {
        let end_ms = now_ms.saturating_sub(30_000 + ((minute - 1) * 60_000));
        let start_ms = end_ms.saturating_sub(60_000);
        push_tool_bucket(&mut buckets, &format!("{minute}m"), start_ms, end_ms);
    }

    for entry in entries {
        if entry.start_time_ms < now_ms.saturating_sub(10 * 60_000) || entry.start_time_ms > now_ms
        {
            continue;
        }
        if let Some(bucket) = buckets.iter_mut().find(|bucket| {
            entry.start_time_ms >= bucket.start_ms && entry.start_time_ms < bucket.end_ms
        }) {
            bucket.total += 1;
            match entry.exit_code {
                Some(0) => bucket.success += 1,
                Some(_) => bucket.failed += 1,
                None => bucket.running += 1,
            }
        }
    }
    buckets
}

fn push_tool_bucket(
    buckets: &mut Vec<ToolAggregateBucket>,
    label: &str,
    start_ms: u64,
    end_ms: u64,
) {
    buckets.push(ToolAggregateBucket {
        label: label.to_string(),
        start_ms,
        end_ms,
        total: 0,
        success: 0,
        failed: 0,
        running: 0,
    });
}

/// Aggregate document returned by `GET /state.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DashboardState {
    pub daemon: DaemonStateView,
    pub sessions: Vec<SessionView>,
    pub gc: Vec<ListRow>,
    pub repos: Vec<RepoVisit>,
    /// Recent cross-path Ctrl+C exit events. Each entry is one CLI
    /// process that observed Ctrl+C and recorded the elapsed wall-clock
    /// time from observation to process-exit. Capped at
    /// [`ctrl_c_track::DASHBOARD_EVENT_LIMIT`], newest first.
    #[serde(default)]
    pub ctrl_c_events: Vec<CtrlCEvent>,
    pub stats: Stats,
    /// Cached daemon process sample, consumed by the Processes dashboard tab.
    #[serde(default)]
    pub process_tree: serde_json::Value,
    /// Live A2A board worktree occupancy snapshot (in-memory, zero extra I/O).
    #[serde(default)]
    pub board_repos: Vec<super::board_agents::RepoOccupancy>,
    /// Read-only snapshot of configured and auto-discovered `SOUL.md` bindings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub souls: Option<crate::soul::DashboardSoulsView>,
}

/// Meta about the daemon serving this dashboard.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStateView {
    pub pid: u32,
    pub ipc_port: u16,
    pub dashboard_port: Option<u16>,
    pub started_at_unix: i64,
    pub now_unix: i64,
    pub uptime_secs: u64,
    pub version: String,
}

/// Public-safe projection of `SessionSnapshot` — drops the *_pid fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionView {
    pub id: String,
    pub kind: String,
    pub source: String,
    pub backend: Option<String>,
    pub launch_mode: Option<String>,
    pub name: Option<String>,
    pub cwd: Option<String>,
    pub repo_root: Option<String>,
    pub command: Vec<String>,
    pub clud_argv: Vec<String>,
    pub clud_pid: Option<u32>,
    pub created_at: Option<u64>,
    pub exited_at: Option<u64>,
    pub duration_ms: Option<u64>,
    pub detachable: bool,
    pub background: bool,
    pub attachable: bool,
    pub repeat_interval_secs: Option<u64>,
    pub repeat_next_run_at: Option<u64>,
    pub repeat_running: bool,
    pub exit_code: Option<i32>,
    /// Mirrors `LaunchRecord::failure_reason` (#998): why clud itself ended the
    /// launch, so the dashboard can say more than `exit 1`. Always `None` for
    /// daemon-hosted sessions, which do not carry one.
    #[serde(default)]
    pub failure_reason: Option<String>,
    pub worker_port: u16,
    pub live: bool,
    pub ctrl_c: Option<CtrlCProfileView>,
    /// Active `SOUL.md` summary recorded at launch, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soul: Option<crate::soul::SoulSessionSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CtrlCProfileView {
    pub cli_pid: Option<u32>,
    pub cli_observed_at_ms: Option<u64>,
    pub cli_handoff_at_ms: Option<u64>,
    pub cli_return_ready_at_ms: Option<u64>,
    pub cli_handoff_ms: Option<u64>,
    pub daemon_received_at_ms: Option<u64>,
    pub daemon_kill_started_at_ms: Option<u64>,
    pub daemon_kill_finished_at_ms: Option<u64>,
    pub daemon_kill_ms: Option<u64>,
    pub fast_path: bool,
}

/// Counts derived from the rest of the document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Stats {
    pub session_count: usize,
    pub live_session_count: usize,
    pub gc_count: usize,
    pub gc_by_kind: HashMap<String, usize>,
    pub repo_count: usize,
}

/// Body of `POST /gc/purge`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PurgeRequest {
    #[serde(default)]
    pub id: Option<i64>,
    #[serde(default)]
    pub kind: Option<String>,
}

/// Response body of `POST /gc/purge`. The synchronous per-row delete
/// (`{id: N}`) populates `removed`; the bulk async purge (no `id`)
/// populates `dispatched`. `skipped` is always the count of candidates
/// the worker filtered out as live or non-purgeable.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PurgeResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<usize>,
    /// Issue #268: tasks handed to the parallel purge pool. The
    /// matching filesystem removals and redb row deletes happen
    /// asynchronously; poll `/state.json` to watch counts drop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatched: Option<usize>,
    pub skipped: usize,
}

/// Spawn the dashboard's HTTP listener in a background thread.
/// Returns the bound port (or `None` if the listener could not be brought
/// up — logged once and the daemon continues without a dashboard).
#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_dashboard(
    state_dir: PathBuf,
    gc_tx: Option<mpsc::Sender<RegistryMsg>>,
    ipc_port: u16,
    started_at_unix: i64,
    live_sessions_provider: LiveSessionsProvider,
    telemetry: TelemetryStore,
    tool_telemetry: ToolTelemetryStore,
    dashboard_token: String,
) -> Option<u16> {
    spawn_dashboard_with_activity(
        state_dir,
        gc_tx,
        ipc_port,
        started_at_unix,
        live_sessions_provider,
        telemetry,
        tool_telemetry,
        dashboard_token,
        crate::dashboard_auth::generate_token(),
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_dashboard_with_activity(
    state_dir: PathBuf,
    gc_tx: Option<mpsc::Sender<RegistryMsg>>,
    ipc_port: u16,
    started_at_unix: i64,
    live_sessions_provider: LiveSessionsProvider,
    telemetry: TelemetryStore,
    tool_telemetry: ToolTelemetryStore,
    dashboard_token: String,
    api_token: String,
    test_activity: Option<TestRuntimeActivity>,
    activity: Option<DaemonActivity>,
) -> Option<u16> {
    let api_lifecycle = Arc::new(super::api_session_lifecycle::ApiSessionLifecycle::new(
        super::api_sessions::ApiSessionStore::new(state_dir.clone()),
    ));
    spawn_dashboard_with_activity_and_lifecycle(
        state_dir,
        gc_tx,
        ipc_port,
        started_at_unix,
        live_sessions_provider,
        telemetry,
        tool_telemetry,
        dashboard_token,
        api_token,
        test_activity,
        activity,
        api_lifecycle,
    )
}

/// Stack for the dashboard's serving thread.
///
/// `run_dashboard_loop` answers every dashboard route from a single frame, so a
/// debug build's frame does not fit the 2 MiB a bare `thread::spawn` allows and
/// the thread aborts with `fatal runtime error: stack overflow` before it serves
/// a request.
const DASHBOARD_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

/// Production passes the same manager to both IPC transports and HTTP. Test
/// callers use `spawn_dashboard_with_activity`, which owns an isolated one.
#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_dashboard_with_activity_and_lifecycle(
    state_dir: PathBuf,
    gc_tx: Option<mpsc::Sender<RegistryMsg>>,
    ipc_port: u16,
    started_at_unix: i64,
    live_sessions_provider: LiveSessionsProvider,
    telemetry: TelemetryStore,
    tool_telemetry: ToolTelemetryStore,
    dashboard_token: String,
    api_token: String,
    test_activity: Option<TestRuntimeActivity>,
    activity: Option<DaemonActivity>,
    api_lifecycle: Arc<super::api_session_lifecycle::ApiSessionLifecycle>,
) -> Option<u16> {
    let server = match Server::http("127.0.0.1:0") {
        Ok(s) => s,
        Err(err) => {
            eprintln!("[clud] note: dashboard listener failed to bind: {err}");
            return None;
        }
    };
    let port = match server.server_addr().to_ip() {
        Some(addr) => addr.port(),
        None => {
            eprintln!("[clud] note: dashboard listener has no IPv4 address");
            return None;
        }
    };
    let res = thread::Builder::new()
        // `run_dashboard_loop` serves every dashboard route from one frame, so
        // its debug-build frame is large enough to overflow the 2 MiB default a
        // plain `spawn` gives a thread. Give the loop room to run.
        .stack_size(DASHBOARD_THREAD_STACK_BYTES)
        .name("clud-dashboard-http".to_string())
        .spawn(move || {
            let access = DashboardAccess::new(dashboard_token);
            run_dashboard_loop(
                server,
                port,
                access,
                api_token,
                state_dir,
                gc_tx,
                ipc_port,
                started_at_unix,
                live_sessions_provider,
                DashboardTelemetryStores {
                    telemetry,
                    tool_telemetry,
                },
                test_activity,
                activity,
                api_lifecycle,
            )
        });
    match res {
        Ok(_) => Some(port),
        Err(err) => {
            eprintln!("[clud] note: dashboard thread spawn failed: {err}");
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_dashboard_loop(
    server: Server,
    port: u16,
    access: DashboardAccess,
    api_token: String,
    state_dir: PathBuf,
    gc_tx: Option<mpsc::Sender<RegistryMsg>>,
    ipc_port: u16,
    started_at_unix: i64,
    live_sessions_provider: LiveSessionsProvider,
    stores: DashboardTelemetryStores,
    test_activity: Option<TestRuntimeActivity>,
    activity: Option<DaemonActivity>,
    api_lifecycle: Arc<super::api_session_lifecycle::ApiSessionLifecycle>,
) {
    // #1743: the session `gh` read broker. Its store opens on first use.
    let gh_broker = Arc::new(crate::gh_broker::service::GhBroker::for_state_dir(
        &state_dir,
    ));
    let ctx = Arc::new(DashboardCtx {
        port,
        access,
        api_token,
        state_dir,
        gc_tx,
        ipc_port,
        started_at_unix,
        live_sessions_provider,
        stores,
        activity: activity.clone(),
        api_lifecycle,
        gh_broker,
    });
    for request in server.incoming_requests() {
        let connection_guard = activity.as_ref().map(DaemonActivity::start_connection);
        let activity_guard = test_activity
            .as_ref()
            .map(TestRuntimeActivity::start_request);
        // #3191: health is answered on the accept thread, so no handler,
        // however stuck, can make the daemon look dead.
        if request.method() == &Method::Get && request.url().split('?').next() == Some("/v1/health")
        {
            ctx.serve(request);
            continue;
        }
        let Some(slot) = HandlerSlot::try_acquire(&ACTIVE_HANDLERS, MAX_IN_FLIGHT_HANDLERS) else {
            respond_json(
                request,
                503,
                br#"{"code":"busy","message":"too many requests in flight"}"#,
            );
            continue;
        };
        let worker_ctx = Arc::clone(&ctx);
        let spawned = thread::Builder::new()
            .name("clud-http-handler".to_string())
            .stack_size(DASHBOARD_THREAD_STACK_BYTES)
            .spawn(move || {
                let _slot = slot;
                let _connection_guard = connection_guard;
                let _activity_guard = activity_guard;
                worker_ctx.serve(request);
            });
        if let Err(err) = spawned {
            // The request moved into the failed closure and is dropped,
            // which closes its socket instead of leaving it in CLOSE-WAIT.
            eprintln!("[clud] note: dashboard handler thread spawn failed: {err}");
        }
    }
}

/// Most dashboard/API requests handled at once (#3191). The loop used to
/// serve every request on one thread, so one handler blocked on a client that
/// sent headers and then stalled its body wedged the whole API; every later
/// connection was accepted and then sat in CLOSE-WAIT. Each request now runs
/// on its own thread and a stuck one holds only its slot. Past the cap the
/// loop answers 503 at once instead of queueing.
const MAX_IN_FLIGHT_HANDLERS: usize = 64;

static ACTIVE_HANDLERS: AtomicUsize = AtomicUsize::new(0);

pub(super) struct HandlerSlot(&'static AtomicUsize);

impl HandlerSlot {
    pub(super) fn try_acquire(count: &'static AtomicUsize, limit: usize) -> Option<Self> {
        count
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < limit).then_some(n + 1)
            })
            .ok()
            .map(|_| Self(count))
    }
}

impl Drop for HandlerSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Everything one dashboard/API request needs, shared by handler threads.
struct DashboardCtx {
    port: u16,
    access: DashboardAccess,
    api_token: String,
    state_dir: PathBuf,
    gc_tx: Option<mpsc::Sender<RegistryMsg>>,
    ipc_port: u16,
    started_at_unix: i64,
    live_sessions_provider: LiveSessionsProvider,
    stores: DashboardTelemetryStores,
    activity: Option<DaemonActivity>,
    api_lifecycle: Arc<super::api_session_lifecycle::ApiSessionLifecycle>,
    gh_broker: Arc<crate::gh_broker::service::GhBroker>,
}

impl DashboardCtx {
    fn serve(&self, request: Request) {
        let Self {
            port,
            access,
            state_dir,
            gc_tx,
            ipc_port,
            started_at_unix,
            live_sessions_provider,
            stores,
            activity,
            gh_broker,
            ..
        } = self;
        let (port, ipc_port, started_at_unix) = (*port, *ipc_port, *started_at_unix);
        let method = request.method().clone();
        let url = request.url().to_string();
        let path = url.split('?').next().unwrap_or(&url).to_string();
        let host = request_header(&request, "Host");
        if path.starts_with("/v1/") || path == crate::gh_broker::FLIGHTS_PATH {
            self.serve_api(request, method, &path, &url, host.as_deref());
            return;
        }
        let cookie = request_header(&request, "Cookie");
        let query_token = query_parameter(&url, "token");
        if !access.allows_host(host.as_deref(), port)
            || !access.allows_token(query_token.as_deref(), cookie.as_deref())
        {
            respond_json(
                request,
                403,
                json_error_bytes("dashboard capability required").as_slice(),
            );
            return;
        }
        if query_token.as_deref() == Some(access.token()) {
            respond_capability_bootstrap(request, access, &path);
            return;
        }
        // Telemetry detail route — `/telemetry/by-pid/<u32>`. Matched
        // first so the catch-all SPA fallback below never claims it.
        if method == Method::Get {
            if let Some(rest) = path.strip_prefix("/telemetry/by-pid/") {
                handle_telemetry_detail(request, rest, &stores.telemetry);
                return;
            }
        }
        match (method, path.as_str()) {
            (Method::Get, "/state.json") => {
                handle_state(
                    request,
                    state_dir,
                    gc_tx.as_ref(),
                    ipc_port,
                    started_at_unix,
                    live_sessions_provider.as_ref(),
                );
            }
            // Issue #471: telemetry summary lives at its own URL now
            // (was previously bundled into `/state.json#telemetry`).
            (Method::Get, "/telemetry") => {
                handle_telemetry_summary(request, &stores.telemetry);
            }
            (Method::Get, "/tools") => {
                handle_tools_summary(request, &stores.tool_telemetry);
            }
            (Method::Post, "/gc/purge") => {
                handle_purge(request, gc_tx.as_ref());
            }
            (Method::Post, "/proc/reap") => {
                http_proc_reap::handle_reap(request, state_dir);
            }
            (Method::Post, "/telemetry/log") => {
                handle_telemetry_log(request, &stores.telemetry);
            }
            (Method::Post, "/tools/event") => {
                handle_tool_event(request, &stores.tool_telemetry);
            }
            (Method::Post, crate::gh_broker::READ_PATH) => {
                let guard = activity.as_ref().map(DaemonActivity::start_connection);
                spawn_gh_route(request, Arc::clone(gh_broker), guard, GhRoute::Read);
            }
            (Method::Post, crate::gh_broker::WATCH_PATH) => {
                let guard = activity.as_ref().map(DaemonActivity::start_connection);
                spawn_gh_route(request, Arc::clone(gh_broker), guard, GhRoute::Watch);
            }
            (Method::Get, crate::gh_broker::PING_PATH) => respond_json(request, 200, PING_BODY),
            (Method::Get, crate::gh_broker::LEDGER_PATH) => {
                let (status, bytes) = gh_broker.handle_ledger();
                respond_json(request, status, &bytes);
            }
            (Method::Post, crate::gh_broker::INVALIDATE_PATH) => {
                let mut request = request;
                // An unreadable body still invalidates: globally.
                let body = read_body(&mut request).unwrap_or_default();
                let (status, bytes) = gh_broker.handle_invalidate(&body);
                respond_json(request, status, &bytes);
            }
            // Any other GET is an SPA route — serve the dashboard so the
            // History-API router takes over (refresh + deep-links).
            (Method::Get, _) => {
                respond_html(request, 200, DASHBOARD_HTML.as_bytes());
            }
            _ => {
                respond_text(request, 404, b"not found");
            }
        }
    }

    fn serve_api(
        &self,
        request: Request,
        method: Method,
        path: &str,
        url: &str,
        host: Option<&str>,
    ) {
        let authorized = self.access.allows_host(host, self.port)
            && crate::dashboard_auth::allows_bearer(
                &self.api_token,
                request_header(&request, "Authorization").as_deref(),
            );
        if !authorized {
            respond_json(
                request,
                401,
                br#"{"code":"unauthorized","message":"bearer authentication required"}"#,
            );
            return;
        }
        match (method, path) {
            (Method::Get, "/v1/health") => {
                respond_json(request, 200, br#"{"status":"ok","api_version":"v1"}"#)
            }
            (Method::Get, "/v1/models") => respond_json(
                request,
                200,
                &serde_json::to_vec(&models_document()).unwrap_or_else(|_| b"{}".to_vec()),
            ),
            (Method::Get, crate::gh_broker::FLIGHTS_PATH) => respond_json(
                request,
                200,
                &serde_json::to_vec(&self.gh_broker.flight_snapshot()).expect("serialize flights"),
            ),
            (Method::Get, "/v1/openapi.json") => respond_json(
                request,
                200,
                &serde_json::to_vec(&openapi_document()).unwrap_or_else(|_| b"{}".to_vec()),
            ),
            (method, _) => {
                let Some(request) = super::board::handle(request, &method, path, url) else {
                    return;
                };
                let Some(request) = super::souls_http::handle(request, &method, path, url) else {
                    return;
                };
                let Some(request) = super::api_session_inject::handle_http(
                    request,
                    &method,
                    path,
                    &self.api_lifecycle,
                ) else {
                    return;
                };
                super::api_session_http::handle(
                    request,
                    method,
                    path,
                    self.state_dir.clone(),
                    &self.api_lifecycle,
                );
            }
        }
    }
}

fn models_document() -> serde_json::Value {
    let (choice, codex_settings) = crate::codex_runtime::daemon_choice();
    let codex_models: Vec<serde_json::Value> =
        crate::provider_catalog::models_for_provider(crate::backend::ModelProvider::Codex)
            .map(|entry| {
                let wire_id =
                    crate::codex_runtime::wire_id_for_choice(entry.cli_id, entry.wire_id, &choice);
                let is_default = wire_id == choice.default_model;
                let default_effort = if is_default {
                    choice.default_effort.as_str()
                } else {
                    entry
                        .default_effort
                        .map_or("medium", crate::provider_catalog::EffortLevel::as_str)
                };
                serde_json::json!({
                    "id": wire_id,
                    "cli_id": entry.cli_id,
                    "discovery_id": entry.discovery_id,
                    "display_name": entry.display_name,
                    "aliases": entry.legacy_aliases,
                    "default": is_default,
                    "default_effort": default_effort,
                    "supported_efforts": entry
                        .supported_efforts
                        .iter()
                        .map(|effort| effort.as_str())
                        .collect::<Vec<_>>(),
                    "source": choice
                        .source_for(entry.cli_id)
                        .map_or("built_in", crate::codex_runtime::Source::as_str),
                })
            })
            .collect();
    serde_json::json!({
        "codex": {
            "default_model": choice.default_model,
            "default_effort": choice.default_effort.as_str(),
            "default_source": choice.default_source.as_str(),
            "server_default_model": codex_settings.default_model,
            "server_default_effort": codex_settings.default_effort,
            "families": {
                "astra": choice.astra,
                "sol": choice.sol,
                "terra": choice.terra,
                "luna": choice.luna,
            },
            "models": codex_models,
        }
    })
}

const OPENAPI_JSON: &str = r##"{"openapi":"3.1.0","info":{"title":"clud daemon API","version":"v1"},"paths":{"/v1/health":{"get":{"responses":{"200":{"description":"healthy"},"401":{"$ref":"#/components/responses/Error"}}}},"/v1/openapi.json":{"get":{"responses":{"200":{"description":"schema"},"401":{"$ref":"#/components/responses/Error"}}}},"/v1/sessions":{"get":{"responses":{"200":{"description":"logical sessions","content":{"application/json":{"schema":{"type":"array","items":{"$ref":"#/components/schemas/Session"}}}}},"401":{"$ref":"#/components/responses/Error"}}},"post":{"requestBody":{"required":true,"content":{"application/json":{"schema":{"$ref":"#/components/schemas/CreateSession"}}}},"responses":{"201":{"description":"created","content":{"application/json":{"schema":{"$ref":"#/components/schemas/Session"}}}},"400":{"$ref":"#/components/responses/Error"},"401":{"$ref":"#/components/responses/Error"},"409":{"$ref":"#/components/responses/Error"},"422":{"$ref":"#/components/responses/Error"}}}},"/v1/sessions/{id}":{"parameters":[{"name":"id","in":"path","required":true,"schema":{"type":"string"}}],"get":{"responses":{"200":{"description":"session","content":{"application/json":{"schema":{"$ref":"#/components/schemas/Session"}}}},"404":{"$ref":"#/components/responses/Error"}}},"delete":{"responses":{"200":{"description":"terminated","content":{"application/json":{"schema":{"$ref":"#/components/schemas/TerminalResponse"}}}},"404":{"$ref":"#/components/responses/Error"},"409":{"$ref":"#/components/responses/Error"}}}},"/v1/sessions/{id}/interrupt":{"post":{"responses":{"200":{"description":"interrupted","content":{"application/json":{"schema":{"$ref":"#/components/schemas/InterruptResponse"}}}},"404":{"$ref":"#/components/responses/Error"},"409":{"$ref":"#/components/responses/Error"}}}},"/v1/sessions/{id}/turns":{"post":{"parameters":[{"name":"Idempotency-Key","in":"header","required":false,"schema":{"type":"string"}}],"requestBody":{"required":true,"content":{"application/json":{"schema":{"$ref":"#/components/schemas/TurnRequest"}}}},"responses":{"200":{"description":"idempotent replay","content":{"application/json":{"schema":{"$ref":"#/components/schemas/TurnResponse"}}}},"202":{"description":"started","content":{"application/json":{"schema":{"$ref":"#/components/schemas/TurnResponse"}}}},"400":{"$ref":"#/components/responses/Error"},"404":{"$ref":"#/components/responses/Error"},"409":{"$ref":"#/components/responses/Error"},"422":{"$ref":"#/components/responses/Error"}}}},"/v1/sessions/{id}/events":{"get":{"parameters":[{"name":"after","in":"query","schema":{"type":"integer","minimum":0}},{"name":"limit","in":"query","schema":{"type":"integer","minimum":1,"maximum":128}}],"responses":{"200":{"description":"bounded cursor events","content":{"application/json":{"schema":{"$ref":"#/components/schemas/EventsResponse"}}}},"400":{"$ref":"#/components/responses/Error"},"404":{"$ref":"#/components/responses/Error"}}}}},"components":{"schemas":{"CreateSession":{"type":"object","required":["backend","cwd"],"properties":{"backend":{"enum":["claude","codex","antigravity"]},"cwd":{"type":"string","description":"existing directory; stored as canonical absolute path"},"name":{"type":"string"},"model":{"type":"string"},"safe":{"type":"boolean"}}},"Session":{"type":"object","required":["id","backend","cwd","state","generation"]},"TurnRequest":{"type":"object","required":["message"],"properties":{"message":{"type":"string","minLength":1,"maxLength":65536},"interrupt_running":{"type":"boolean"}}},"TurnResponse":{"type":"object","required":["session_id","turn_id","status"]},"InterruptResponse":{"type":"object","required":["status","forced"]},"TerminalResponse":{"type":"object","required":["status"]},"EventsResponse":{"type":"object","required":["events","next_cursor","retention_gap"],"properties":{"events":{"type":"array","items":{"$ref":"#/components/schemas/Event"}},"next_cursor":{"type":"integer"},"retention_gap":{"type":"boolean"}}},"Event":{"type":"object","required":["cursor","at_ms","kind","data"]},"Error":{"type":"object","required":["code","message"]}},"responses":{"Error":{"description":"stable API error","content":{"application/json":{"schema":{"$ref":"#/components/schemas/Error"}}}}}}}"##;

fn openapi_document() -> serde_json::Value {
    let mut document: serde_json::Value =
        serde_json::from_str(OPENAPI_JSON).expect("embedded OpenAPI is valid JSON");
    let id_parameter =
        serde_json::json!({"name":"id","in":"path","required":true,"schema":{"type":"string"}});
    // Operator injection (docs/architecture/session-inject.md).
    document["paths"]["/v1/models"] = serde_json::json!({"get":{
        "responses":{
            "200":{"description":"server-side resolved provider models and defaults"},
            "401":{"$ref":"#/components/responses/Error"}
        }
    }});
    document["paths"]["/v1/sessions/{id}/inject"] = serde_json::json!({"post":{
        "requestBody":{"required":true,"content":{"application/json":{"schema":{"$ref":"#/components/schemas/InjectRequest"}}}},
        "responses":{"202":{"description":"accepted: queued, delivered or failed","content":{"application/json":{"schema":{"$ref":"#/components/schemas/InjectResponse"}}}},
            "400":{"$ref":"#/components/responses/Error"},"404":{"$ref":"#/components/responses/Error"},
            "409":{"$ref":"#/components/responses/Error"},"422":{"$ref":"#/components/responses/Error"}}}});
    for path in [
        "/v1/sessions/{id}/interrupt",
        "/v1/sessions/{id}/turns",
        "/v1/sessions/{id}/events",
        "/v1/sessions/{id}/inject",
    ] {
        document["paths"][path]["parameters"] =
            serde_json::Value::Array(vec![id_parameter.clone()]);
    }
    document["components"]["securitySchemes"] = serde_json::json!({"bearerAuth":{"type":"http","scheme":"bearer","bearerFormat":"opaque daemon capability"}});
    document["security"] = serde_json::json!([{ "bearerAuth": [] }]);
    // The embedded skeleton keeps the hand-maintained route map readable; the
    // concrete durable-record shapes live here so clients can use the same
    // DTO fields actually serialized by the HTTP handler.
    let schemas = &mut document["components"]["schemas"];
    schemas["Session"]["properties"] = serde_json::json!({
        "schema_version":{"type":"integer"}, "id":{"type":"string"},
        "backend":{"type":"string","enum":["claude","codex","antigravity"]}, "cwd":{"type":"string"},
        "name":{"type":"string"}, "resolved_settings":{"type":"object"},
        "provider_session_id":{"type":"string"}, "state":{"type":"string","enum":["starting","running","interrupting","idle","failed","terminated"]},
        "generation":{"type":"integer"}, "current_turn_id":{"type":"string"},
        "created_at_ms":{"type":"integer"}, "updated_at_ms":{"type":"integer"}, "last_error":{"type":"string"},
        "turns":{"type":"array","items":{"type":"object"}}, "events":{"type":"array","items":{"$ref":"#/components/schemas/Event"}},
        "next_event_cursor":{"type":"integer"}, "idempotency":{"type":"array","items":{"type":"object"}},
        "injections":{"type":"array","items":{"type":"object"}}
    });
    schemas["InjectRequest"] = serde_json::json!({"type":"object","required":["message"],"properties":{
        "message":{"type":"string","minLength":1,"maxLength":65536},"client_msg_id":{"type":"string"},
        "interrupt":{"type":"boolean"},"from":{"type":"string"},"ticket":{"type":"string"}}});
    schemas["InjectResponse"] = serde_json::json!({"type":"object","required":["accepted","session_id","seq","state","duplicate"],"properties":{
        "accepted":{"type":"boolean"},"session_id":{"type":"string"},"seq":{"type":"integer"},
        "state":{"type":"string","enum":["queued","delivering","delivered","failed","superseded"]},"turn_id":{"type":"string"},
        "error":{"type":"string"},"duplicate":{"type":"boolean"}}});
    schemas["Event"]["properties"] = serde_json::json!({
        "cursor":{"type":"integer"}, "at_ms":{"type":"integer"}, "turn_id":{"type":"string"},
        "kind":{"type":"string"}, "data":{}
    });
    schemas["TurnResponse"]["properties"] = serde_json::json!({
        "session_id":{"type":"string"}, "turn_id":{"type":"string"}, "generation":{"type":"integer"}, "status":{"type":"string","enum":["started","replayed","busy"]}
    });
    schemas["InterruptResponse"]["properties"] = serde_json::json!({"status":{"type":"string","enum":["interrupted"]},"forced":{"type":"boolean"}});
    schemas["Error"]["properties"] =
        serde_json::json!({"code":{"type":"string"},"message":{"type":"string"}});
    for item in document["paths"]
        .as_object_mut()
        .into_iter()
        .flat_map(|paths| paths.values_mut())
    {
        for operation in ["get", "post", "delete"] {
            if let Some(responses) = item
                .get_mut(operation)
                .and_then(|value| value.get_mut("responses"))
            {
                responses["401"] = serde_json::json!({"$ref":"#/components/responses/Error"});
            }
        }
    }
    for path in ["/v1/sessions/{id}", "/v1/sessions/{id}/events"] {
        document["paths"][path]["get"]["responses"]["409"] = serde_json::json!({"$ref":"#/components/responses/Error","description":"corrupt_session"});
    }
    document
}

// ---------- route handlers ----------

fn handle_state(
    request: Request,
    state_dir: &Path,
    gc_tx: Option<&mpsc::Sender<RegistryMsg>>,
    ipc_port: u16,
    started_at_unix: i64,
    live_sessions_provider: &(dyn Fn() -> Vec<LiveSession> + Send + Sync),
) {
    let live_sessions = live_sessions_provider();
    match build_dashboard_state(state_dir, gc_tx, ipc_port, started_at_unix, live_sessions) {
        Ok(state) => match serde_json::to_vec(&state) {
            Ok(bytes) => respond_json(request, 200, &bytes),
            Err(err) => respond_json(
                request,
                500,
                json_error_bytes(&format!("serialize state failed: {err}")).as_slice(),
            ),
        },
        Err(err) => {
            respond_json(request, 500, json_error_bytes(&err.to_string()).as_slice());
        }
    }
}

fn handle_purge(mut request: Request, gc_tx: Option<&mpsc::Sender<RegistryMsg>>) {
    let body = match read_body(&mut request) {
        Ok(b) => b,
        Err(err) => {
            respond_json(
                request,
                400,
                json_error_bytes(&format!("read body failed: {err}")).as_slice(),
            );
            return;
        }
    };
    let payload: PurgeRequest = if body.is_empty() {
        PurgeRequest::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(p) => p,
            Err(err) => {
                respond_json(
                    request,
                    400,
                    json_error_bytes(&format!("invalid JSON: {err}")).as_slice(),
                );
                return;
            }
        }
    };

    let Some(tx) = gc_tx else {
        respond_json(
            request,
            503,
            json_error_bytes("gc registry unavailable").as_slice(),
        );
        return;
    };

    // Route the request: per-row delete uses the surgical `DeleteById`
    // IPC op so the on-disk and registry-row removal target exactly the
    // requested row regardless of how many siblings share its kind. The
    // bulk per-kind / per-age path keeps using `Purge`.
    let op = match payload.id {
        Some(id) => GcOp::DeleteById { id },
        None => GcOp::Purge {
            duration: None,
            kind: payload.kind.clone(),
            dry_run: false,
        },
    };

    match send_gc_op(tx, op) {
        Ok(reply) => respond_purge_reply(request, reply),
        Err(err) => respond_json(request, 500, json_error_bytes(&err).as_slice()),
    }
}

/// The broker routes that may block: a read waits on GitHub, a watch
/// waits for a change.
#[derive(Clone, Copy)]
enum GhRoute {
    Read,
    Watch,
}

/// `/gh/watch` calls blocked at once. Each holds a thread for up to 55 s; a
/// call over the limit is refused (503) and the waiter falls back to its
/// own interval polling.
const MAX_GH_WATCHES: usize = 32;
/// `/gh/read` calls in flight at once (#3206). Each holds a thread while it
/// reads its body and waits on GitHub; past the cap the shim gets a 503 and
/// runs the real `gh`, so stuck reads cannot pile up without bound.
const MAX_GH_READS: usize = 64;
/// A read that has not answered by now gets a 504 and its socket closed. The
/// shim's own read timeout is 45 s.
const GH_READ_DEADLINE: Duration = Duration::from_secs(50);
/// A watch blocks up to 55 s by design.
const GH_WATCH_DEADLINE: Duration = Duration::from_secs(70);
/// The `/gh/ping` answer.
const PING_BODY: &[u8] = br#"{"ok":true}"#;
static GH_WATCHES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static GH_READS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Run `work` on its own thread and wait at most `deadline` for its result.
/// `None` means it is still running: the caller answers 504 and drops the
/// connection, while the thread keeps its pool slot until it really ends.
fn run_bounded<T: Send + 'static>(
    deadline: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("clud-gh-work".to_string())
        .spawn(move || {
            let _ = tx.send(work());
        })
        .ok()?;
    rx.recv_timeout(deadline).ok()
}

#[cfg(test)]
pub(crate) fn spawn_test_gh_read(
    request: Request,
    broker: Arc<crate::gh_broker::service::GhBroker>,
) {
    spawn_gh_route(request, broker, None, GhRoute::Read);
}

/// #1743: answer one `/gh/read` or `/gh/watch` request on its own thread.
/// An upstream fetch takes seconds, a watch up to a minute, and concurrent
/// readers of one key must be able to join one fetch, so the dashboard loop
/// never waits on the broker. #3206: both routes are counted, and a request
/// that outlives its deadline is answered 504 so its socket closes.
fn spawn_gh_route(
    mut request: Request,
    broker: Arc<crate::gh_broker::service::GhBroker>,
    guard: Option<super::activity::ActiveWorkGuard>,
    route: GhRoute,
) {
    let (counter, max, deadline) = match route {
        GhRoute::Read => (&GH_READS, MAX_GH_READS, GH_READ_DEADLINE),
        GhRoute::Watch => (&GH_WATCHES, MAX_GH_WATCHES, GH_WATCH_DEADLINE),
    };
    let Some(slot) = HandlerSlot::try_acquire(counter, max) else {
        respond_json(request, 503, &json_error_bytes("too many gh requests"));
        return;
    };
    let spawned = thread::Builder::new()
        .name("clud-gh-read".to_string())
        .spawn(move || {
            let _guard = guard;
            let (status, bytes) = match read_body(&mut request) {
                Ok(body) => {
                    let self_exe = std::env::current_exe().unwrap_or_default();
                    let home_key = if crate::platform::host::WINDOWS {
                        "USERPROFILE"
                    } else {
                        "HOME"
                    };
                    let home = std::env::var_os(home_key).map(PathBuf::from);
                    // The slot moves with the work: a hung fetch keeps its
                    // slot, so the cap bounds hung threads too.
                    let outcome = run_bounded(deadline, move || {
                        let _slot = slot;
                        match route {
                            GhRoute::Read => broker.handle_http(&body, &self_exe, home.as_deref()),
                            GhRoute::Watch => {
                                broker.handle_watch(&body, &self_exe, home.as_deref())
                            }
                        }
                    });
                    outcome
                        .unwrap_or_else(|| (504, json_error_bytes("gh broker request timed out")))
                }
                Err(err) => (400, json_error_bytes(&format!("read body failed: {err}"))),
            };
            respond_json(request, status, &bytes);
        });
    if let Err(err) = spawned {
        eprintln!("[clud] note: gh broker thread spawn failed: {err}");
    }
}

/// Issue #471: per-PID summary list at its own URL. Returns the same
/// `Vec<TelemetryPidSummary>` shape that the bundled
/// `/state.json#telemetry` field used to carry — no behavior change
/// for the SPA's existing render code beyond the fetch destination.
fn handle_telemetry_summary(request: Request, telemetry: &TelemetryStore) {
    respond_telemetry(request, telemetry.summary());
}

fn respond_telemetry(request: Request, result: Result<impl Serialize, WaitError>) {
    let value = match result {
        Ok(value) => value,
        Err(error) => {
            respond_json(request, 503, &json_error_bytes(&error.to_string()));
            return;
        }
    };
    match serde_json::to_vec(&value) {
        Ok(bytes) => respond_json(request, 200, &bytes),
        Err(err) => respond_json(
            request,
            500,
            &json_error_bytes(&format!("serialize failed: {err}")),
        ),
    }
}

fn handle_telemetry_log(mut request: Request, telemetry: &TelemetryStore) {
    let body = match read_body(&mut request) {
        Ok(b) => b,
        Err(err) => {
            respond_json(
                request,
                400,
                json_error_bytes(&format!("read body failed: {err}")).as_slice(),
            );
            return;
        }
    };
    let payload: TelemetryIngest = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(err) => {
            respond_json(
                request,
                400,
                json_error_bytes(&format!("invalid JSON: {err}")).as_slice(),
            );
            return;
        }
    };
    let received_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let result = telemetry.push(TelemetryEntry {
        parent_pid: payload.parent_pid,
        time_ms: payload.time_ms,
        received_at_ms,
        cmd: payload.cmd,
        cwd: payload.cwd,
        env: payload.env,
    });
    respond_telemetry(request, result.map(|()| serde_json::json!({})));
}

fn handle_tools_summary(request: Request, tool_telemetry: &ToolTelemetryStore) {
    respond_telemetry(request, tool_telemetry.view());
}

fn handle_tool_event(mut request: Request, tool_telemetry: &ToolTelemetryStore) {
    let body = match read_body(&mut request) {
        Ok(b) => b,
        Err(err) => {
            respond_json(
                request,
                400,
                json_error_bytes(&format!("read body failed: {err}")).as_slice(),
            );
            return;
        }
    };
    let payload: ToolEventIngest = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(err) => {
            respond_json(
                request,
                400,
                json_error_bytes(&format!("invalid JSON: {err}")).as_slice(),
            );
            return;
        }
    };
    respond_telemetry(
        request,
        tool_telemetry
            .push_event(payload)
            .map(|()| serde_json::json!({})),
    );
}

fn handle_telemetry_detail(request: Request, pid_str: &str, telemetry: &TelemetryStore) {
    let pid: u32 = match pid_str.parse() {
        Ok(p) => p,
        Err(_) => {
            respond_json(
                request,
                400,
                json_error_bytes(&format!("invalid pid: {pid_str}")).as_slice(),
            );
            return;
        }
    };
    let detail = telemetry.detail(pid).map(|detail| {
        detail.unwrap_or(TelemetryPidDetail {
            parent_pid: pid,
            entries: Vec::new(),
        })
    });
    respond_telemetry(request, detail);
}

fn respond_purge_reply(request: Request, reply: GcReply) {
    match reply {
        GcReply::PurgeOk { removed, skipped } => {
            let body = serde_json::to_vec(&PurgeResponse {
                removed: Some(removed),
                dispatched: None,
                skipped,
            })
            .unwrap_or_else(|_| b"{}".to_vec());
            respond_json(request, 200, &body);
        }
        GcReply::PurgeStarted {
            dispatched,
            skipped,
        } => {
            let body = serde_json::to_vec(&PurgeResponse {
                removed: None,
                dispatched: Some(dispatched),
                skipped,
            })
            .unwrap_or_else(|_| b"{}".to_vec());
            respond_json(request, 200, &body);
        }
        GcReply::Error { message } => {
            respond_json(request, 500, json_error_bytes(&message).as_slice());
        }
        other => {
            respond_json(
                request,
                500,
                json_error_bytes(&format!("unexpected reply: {other:?}")).as_slice(),
            );
        }
    }
}

// ---------- state aggregation ----------

#[path = "http_dashboard_state.rs"]
mod http_dashboard_state;
use http_dashboard_state::{build_dashboard_state, send_gc_op};
#[path = "http_info.rs"]
mod http_info;
#[path = "http_proc_reap.rs"]
mod http_proc_reap;
pub use http_info::{
    read_api_info, read_dashboard_info, read_dashboard_port, ApiEndpoint, ApiInfo,
};

/// Public view of `daemon.json` used by the `clud ui` CLI.
#[derive(Debug, Clone)]
pub struct DashboardInfo {
    pub pid: u32,
    pub ipc_port: u16,
    pub dashboard_port: Option<u16>,
    pub dashboard_token: Option<String>,
}

pub fn dashboard_url_from_info(port: u16, token: &str) -> String {
    format!("http://127.0.0.1:{port}/?token={token}")
}

/// Extract a request header without retaining a reference to `Request`.
fn request_header(request: &Request, name: &'static str) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|header| header.field.equiv(name))
        .map(|header| header.value.as_str().to_string())
}

fn query_parameter(url: &str, name: &str) -> Option<String> {
    url.split_once('?')?.1.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then_some(value.to_string())
    })
}

/// Fetch `/state.json` from the running dashboard. Used by `clud ui --json`.
pub fn fetch_state_json(port: u16, token: &str) -> io::Result<String> {
    use std::io::Write;
    // A local dashboard should answer the entire request within five seconds.
    let mut stream = DeadlineTcpStream::connect(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        Deadline::after(Duration::from_secs(5)),
    )?;
    let req = format!(
        "GET /state.json HTTP/1.0\r\nHost: localhost:{port}\r\nCookie: {COOKIE_NAME}={token}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;
    let mut buf = Vec::with_capacity(4096);
    stream.read_to_end(&mut buf)?;
    // Split off the HTTP headers; we only return the body.
    let body_start = find_body_start(&buf).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "dashboard response had no headers terminator",
        )
    })?;
    let body = &buf[body_start..];
    String::from_utf8(body.to_vec())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

fn current_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn current_unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;
