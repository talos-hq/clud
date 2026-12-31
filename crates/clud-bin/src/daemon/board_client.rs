//! Best-effort daemon board HTTP client for hooks (`SubagentStart` /
//! `SubagentStop`) and foreground `clud` sessions.
//!
//! Always uses tight bounded timeouts so an unavailable or busy daemon never
//! blocks agent startup, hooks, or exit.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};

use super::api_http_client::ApiClient;
use super::board::now_ms;
use super::http::read_api_info;
use super::paths::default_state_dir;
use super::types::ENV_STATE_DIR;

/// Env var recording which board id belongs to the enclosing `clud` process or
/// daemon turn. Nested `clud` launches compare `CLUD_BOARD_ID` against this
/// marker so they never steal or release their parent's lease.
pub(crate) const BOARD_OWNER_ENV: &str = "CLUD_BOARD_OWNER";

use crate::backend::HarnessName;
use crate::sync::{Deadline, Mutex, MutexGuard, WaitError};

const CONNECT_TIMEOUT: Duration = Duration::from_millis(200);
const REQUEST_TIMEOUT: Duration = Duration::from_millis(500);
const STOMP_CONNECT_TIMEOUT: Duration = Duration::from_millis(150);
const STOMP_REQUEST_TIMEOUT: Duration = Duration::from_millis(300);
const FOREGROUND_TOUCH_THROTTLE_MS: u64 = 60_000;

/// Resolve the daemon state directory for best-effort board calls.
/// Under `cfg!(test)`, never falls back to the host's live `~/.clud/state`
/// unless `explicit` or `CLUD_DAEMON_STATE_DIR` is set.
pub(crate) fn resolve_state_dir(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = explicit {
        return Some(dir.to_path_buf());
    }
    if let Some(env_dir) = std::env::var_os(ENV_STATE_DIR).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(env_dir));
    }
    if cfg!(test) {
        return None;
    }
    default_state_dir().ok()
}

/// Best-effort `POST /v1/board/agents` with tight connect/overall timeouts.
/// Returns the parsed JSON response on HTTP 200, or `None` on any error.
pub(crate) fn post_board_agent(state_dir: Option<&Path>, payload: &Value) -> Option<Value> {
    let dir = resolve_state_dir(state_dir)?;
    let info = read_api_info(&dir).ok()?;
    let endpoint = info.endpoint()?;
    let client = ApiClient::with_timeout(endpoint, Some(CONNECT_TIMEOUT), REQUEST_TIMEOUT);
    let (status, body) = client.post("/v1/board/agents", payload).ok()?;
    (status == 200).then_some(body)
}

/// Best-effort `GET /v1/board/agents?cwd=<worktree>&active_only=true` with
/// tight PreToolUse hook timeouts (150ms connect / 300ms overall) (`#3056`).
pub(crate) fn get_board_agents_for_worktree(state_dir: &Path, worktree: &str) -> Option<Value> {
    let info = read_api_info(state_dir).ok()?;
    let endpoint = info.endpoint()?;
    let query: String = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("cwd", worktree)
        .append_pair("active_only", "true")
        .finish();
    let path = format!("/v1/board/agents?{query}");
    let client =
        ApiClient::with_timeout(endpoint, Some(STOMP_CONNECT_TIMEOUT), STOMP_REQUEST_TIMEOUT);
    let (status, body) = client.get(&path).ok()?;
    (status == 200).then_some(body)
}

// Foreground slot access copies only a small record. Board lease RPC access
// also covers one bounded HTTP request and must allow it to complete.
const FOREGROUND_SLOT_BUDGET: Duration = Duration::from_millis(50);
const LEASE_RPC_BUDGET: Duration = Duration::from_millis(800);

#[derive(Default)]
struct LeaseRpc {
    closing: AtomicBool,
    release_sent: Mutex<bool>,
}

impl LeaseRpc {
    fn lock(&self) -> Result<MutexGuard<'_, bool>, WaitError> {
        self.release_sent
            .lock_for(Deadline::after(LEASE_RPC_BUDGET), LEASE_RPC_BUDGET)
    }

    fn renew(&self, state_dir: Option<&Path>, id: &str) -> Result<(), WaitError> {
        let mut sent = self.lock()?;
        if !self.closing.load(Ordering::Acquire) {
            let _ = post_board_agent(state_dir, &json!({"id": id, "active": true}));
        }
        if self.closing.load(Ordering::Acquire) {
            Self::send_release(&mut sent, state_dir, id);
        }
        Ok(())
    }

    fn release(&self, state_dir: Option<&Path>, id: &str) -> Result<(), WaitError> {
        // Even if waiting for a renewal times out, the renewal owns the
        // final release when it returns and future renewals see this flag.
        self.closing.store(true, Ordering::Release);
        let mut sent = self.lock()?;
        Self::send_release(&mut sent, state_dir, id);
        Ok(())
    }

    fn send_release(sent: &mut bool, state_dir: Option<&Path>, id: &str) {
        if !*sent {
            *sent = true;
            let _ = post_board_agent(state_dir, &json!({"id": id, "release": true}));
        }
    }
}

#[derive(Clone)]
struct ActiveForegroundLease {
    state_dir: Option<PathBuf>,
    id: String,
    lease: Arc<LeaseRpc>,
}

fn lock_foreground_slot() -> Result<MutexGuard<'static, Option<ActiveForegroundLease>>, WaitError> {
    static SLOT: OnceLock<Mutex<Option<ActiveForegroundLease>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None)).lock_for(
        Deadline::after(FOREGROUND_SLOT_BUDGET),
        FOREGROUND_SLOT_BUDGET,
    )
}

static LAST_FOREGROUND_TOUCH_MS: AtomicU64 = AtomicU64::new(0);

/// RAII guard registering a foreground `clud` session on `/v1/board/agents`
/// with a bounded activity lease and releasing it on exit.
pub struct ForegroundBoardPresence {
    state_dir: Option<PathBuf>,
    id: String,
    lease: Arc<LeaseRpc>,
}

impl Drop for ForegroundBoardPresence {
    fn drop(&mut self) {
        if let Ok(mut slot) = lock_foreground_slot() {
            if slot.as_ref().is_some_and(|active| active.id == self.id) {
                *slot = None;
            }
        }
        let _ = self.lease.release(self.state_dir.as_deref(), &self.id);
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ResolvedForegroundIdentity {
    id: String,
    parent: Option<String>,
    export_session_id: bool,
    export_board_id: bool,
    export_parent: bool,
}

fn mint_foreground_board_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "clud-{}-{nanos}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn resolve_foreground_identity(
    in_clud: bool,
    env_board_id: Option<&str>,
    env_session_id: Option<&str>,
    env_parent: Option<&str>,
    env_owner: Option<&str>,
    mint: impl FnOnce() -> String,
) -> ResolvedForegroundIdentity {
    let board_id = env_board_id.map(str::trim).filter(|v| !v.is_empty());
    let session_id = env_session_id.map(str::trim).filter(|v| !v.is_empty());
    let parent = env_parent.map(str::trim).filter(|v| !v.is_empty());
    let owner_id = env_owner.map(str::trim).filter(|v| !v.is_empty());

    // A nested `clud` (including one spawned inside a `CLUD_BOARD_ID`-named
    // parent or daemon `session_start` turn) inherits its parent's env vars.
    // Mint a distinct child id whenever `board_id` is absent or matches the
    // enclosing owner/session so our Drop guard never releases the parent's
    // lease or breaks its daemon turn fence.
    let inherited_board = board_id.is_none() || board_id == session_id || board_id == owner_id;
    if in_clud && inherited_board {
        let inherited_parent = owner_id.or(board_id).or(session_id).map(str::to_string);
        return ResolvedForegroundIdentity {
            id: mint(),
            export_parent: inherited_parent.is_some(),
            parent: inherited_parent,
            export_session_id: true,
            export_board_id: board_id.is_some(),
        };
    }

    if let Some(bid) = board_id {
        let effective_parent = parent.or_else(|| owner_id.filter(|o| *o != bid));
        return ResolvedForegroundIdentity {
            id: bid.to_string(),
            export_parent: parent.is_none() && effective_parent.is_some(),
            parent: effective_parent.map(str::to_string),
            export_session_id: false,
            export_board_id: false,
        };
    }

    if let Some(sid) = session_id {
        return ResolvedForegroundIdentity {
            id: sid.to_string(),
            parent: parent.map(str::to_string),
            export_session_id: false,
            export_board_id: false,
            export_parent: false,
        };
    }

    ResolvedForegroundIdentity {
        id: mint(),
        parent: parent.map(str::to_string),
        export_session_id: true,
        export_board_id: false,
        export_parent: false,
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Register the current foreground `clud` session on `/v1/board/agents` with
/// a bounded activity lease, aligning `CLUD_SESSION_ID` and `CLUD_BOARD_OWNER`
/// so the spawned child's MCP bridge uses the exact same board identity while
/// nested `clud` children mint their own child id.
pub fn start_foreground_board_presence(
    state_dir: Option<&Path>,
    plan: &crate::command::LaunchPlan,
) -> Option<ForegroundBoardPresence> {
    let kind = match plan.backend {
        crate::backend::Backend::Antigravity => HarnessName::Antigravity,
        other => HarnessName::from(other.executable_name()),
    };
    start_foreground_board_presence_for(state_dir, plan.cwd.as_deref().map(Path::new), &kind)
}

/// Shared foreground board lease registration for both `run_backend_direct`
/// and foreground `clud --antigravity` launches (`#3055`).
pub fn start_foreground_board_presence_for(
    state_dir: Option<&Path>,
    cwd: Option<&Path>,
    kind: &HarnessName,
) -> Option<ForegroundBoardPresence> {
    let resolved_dir = resolve_state_dir(state_dir)?;
    let in_clud = non_empty_env("IN_CLUD").as_deref() == Some("1");
    let env_board_id = non_empty_env("CLUD_BOARD_ID");
    let env_session_id = non_empty_env("CLUD_SESSION_ID");
    let env_parent = non_empty_env("CLUD_BOARD_PARENT");
    let env_owner = non_empty_env(BOARD_OWNER_ENV);
    let identity = resolve_foreground_identity(
        in_clud,
        env_board_id.as_deref(),
        env_session_id.as_deref(),
        env_parent.as_deref(),
        env_owner.as_deref(),
        mint_foreground_board_id,
    );
    if identity.export_session_id {
        std::env::set_var("CLUD_SESSION_ID", &identity.id);
    }
    if identity.export_board_id {
        std::env::set_var("CLUD_BOARD_ID", &identity.id);
    }
    if identity.export_parent {
        if let Some(parent) = &identity.parent {
            std::env::set_var("CLUD_BOARD_PARENT", parent);
        }
    }
    std::env::set_var(BOARD_OWNER_ENV, &identity.id);

    let cwd_str = cwd
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        })
        .unwrap_or_default();
    let mut payload = json!({
        "id": identity.id,
        "cwd": cwd_str,
        "kind": kind,
        "active": true,
    });
    if let Some(parent) = &identity.parent {
        payload["parent"] = json!(parent);
    }

    let response = post_board_agent(Some(&resolved_dir), &payload)?;
    emit_conflict_notice(&response, identity.parent.as_deref());

    let lease = Arc::new(LeaseRpc::default());
    LAST_FOREGROUND_TOUCH_MS.store(now_ms(), Ordering::Relaxed);
    if let Ok(mut slot) = lock_foreground_slot() {
        *slot = Some(ActiveForegroundLease {
            state_dir: Some(resolved_dir.clone()),
            id: identity.id.clone(),
            lease: Arc::clone(&lease),
        });
    }

    Some(ForegroundBoardPresence {
        state_dir: Some(resolved_dir),
        id: identity.id,
        lease,
    })
}

pub(crate) fn emit_conflict_notice(response: &Value, parent: Option<&str>) {
    let Some(conflicts) = response.get("conflicts").and_then(Value::as_array) else {
        return;
    };
    let others: Vec<String> = conflicts
        .iter()
        .filter_map(|entry| {
            let id = entry.get("id")?.as_str()?;
            if parent.is_some_and(|p| p == id) {
                return None;
            }
            let work = entry
                .get("working_on")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if work.is_empty() {
                Some(id.to_string())
            } else {
                Some(format!("{id} ({work})"))
            }
        })
        .collect();
    if !others.is_empty() {
        eprintln!(
            "[clud] note: active agent(s) on board in this worktree: {}",
            others.join(", ")
        );
    }
}

/// Returns `true` when `now` is still within the throttle window after `last`.
/// A backward wall-clock jump (`last > now`) is NOT throttled so NTP/VM clock
/// corrections can never wedge renewals.
fn should_throttle_touch(last: u64, now: u64, throttle_ms: u64) -> bool {
    now >= last && now - last < throttle_ms
}

/// Best-effort throttled lease renewal when a foreground subprocess streams
/// output lines, so long non-interactive `clud -p` / `clud loop` runs stay
/// active without blocking the stdout reader or racing with Drop release.
pub(crate) fn touch_foreground_board_lease_throttled() {
    let now = now_ms();
    let last = LAST_FOREGROUND_TOUCH_MS.load(Ordering::Relaxed);
    if should_throttle_touch(last, now, FOREGROUND_TOUCH_THROTTLE_MS) {
        return;
    }
    let Some(active) = lock_foreground_slot().ok().and_then(|slot| slot.clone()) else {
        return;
    };
    if LAST_FOREGROUND_TOUCH_MS
        .compare_exchange(last, now, Ordering::SeqCst, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("clud-board-touch".to_string())
        .spawn(move || {
            let _ = active.lease.renew(active.state_dir.as_deref(), &active.id);
        });
}

/// Resolved board identity for a centralized/detached daemon worker (`#3055`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkerBoardIdentity {
    pub id: String,
    pub parent: Option<String>,
}

fn env_lookup<'a>(env: &'a [(String, String)], name: &str) -> Option<&'a str> {
    env.iter()
        .rev()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())
}

/// Resolve the board identity for a centralized daemon worker from the
/// submitting client's environment, reusing [`resolve_foreground_identity`] so
/// nested launches never steal or release their enclosing parent's lease.
pub(crate) fn resolve_worker_board_identity(
    session_id: &str,
    client_env: &[(String, String)],
) -> WorkerBoardIdentity {
    let in_clud = env_lookup(client_env, "IN_CLUD") == Some("1");
    let resolved = resolve_foreground_identity(
        in_clud,
        env_lookup(client_env, "CLUD_BOARD_ID"),
        env_lookup(client_env, "CLUD_SESSION_ID"),
        env_lookup(client_env, "CLUD_BOARD_PARENT"),
        env_lookup(client_env, BOARD_OWNER_ENV),
        || session_id.to_string(),
    );
    WorkerBoardIdentity {
        id: resolved.id,
        parent: resolved.parent,
    }
}

/// Stamp `CLUD_BOARD_ID`, `CLUD_BOARD_OWNER`, and optional `CLUD_BOARD_PARENT`
/// onto a centralized worker's child environment so its MCP bridge and hooks
/// share the exact registered card identity.
pub(crate) fn apply_worker_board_env(
    env: &mut Vec<(String, String)>,
    identity: &WorkerBoardIdentity,
) {
    env.retain(|(k, _)| {
        !k.eq_ignore_ascii_case("CLUD_BOARD_ID")
            && !k.eq_ignore_ascii_case(BOARD_OWNER_ENV)
            && !k.eq_ignore_ascii_case("CLUD_BOARD_PARENT")
    });
    env.push(("CLUD_BOARD_ID".to_string(), identity.id.clone()));
    env.push((BOARD_OWNER_ENV.to_string(), identity.id.clone()));
    if let Some(parent) = &identity.parent {
        env.push(("CLUD_BOARD_PARENT".to_string(), parent.clone()));
    }
}

/// Cloneable handle for renewing or releasing a centralized worker's bounded
/// board lease from reader/waiter threads.
#[derive(Clone)]
pub(crate) struct WorkerBoardLeaseHandle {
    state_dir: PathBuf,
    id: String,
    lease: Arc<LeaseRpc>,
    last_touch_ms: Arc<AtomicU64>,
}

impl WorkerBoardLeaseHandle {
    /// Throttled non-blocking renewal while the worker's child streams output.
    pub(crate) fn touch_throttled(&self) {
        let now = now_ms();
        let last = self.last_touch_ms.load(Ordering::Relaxed);
        if should_throttle_touch(last, now, FOREGROUND_TOUCH_THROTTLE_MS) {
            return;
        }
        if self
            .last_touch_ms
            .compare_exchange(last, now, Ordering::SeqCst, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let handle = self.clone();
        let _ = std::thread::Builder::new()
            .name("clud-worker-board-touch".to_string())
            .spawn(move || {
                let _ = handle.lease.renew(Some(&handle.state_dir), &handle.id);
            });
    }

    /// Idempotently release the worker's board lease immediately.
    pub(crate) fn release(&self) {
        let _ = self.lease.release(Some(&self.state_dir), &self.id);
    }
}

/// RAII board lease guard for centralized/detached daemon workers (`#3055`).
pub(crate) struct WorkerBoardPresence {
    handle: WorkerBoardLeaseHandle,
}

impl WorkerBoardPresence {
    pub(crate) fn start(
        state_dir: &Path,
        identity: &WorkerBoardIdentity,
        cwd: Option<&str>,
        kind: &HarnessName,
    ) -> Self {
        let mut payload = json!({
            "id": identity.id,
            "cwd": cwd.unwrap_or(""),
            "kind": kind,
            "active": true,
        });
        if let Some(parent) = &identity.parent {
            payload["parent"] = json!(parent);
        }
        let _ = post_board_agent(Some(state_dir), &payload);
        Self {
            handle: WorkerBoardLeaseHandle {
                state_dir: state_dir.to_path_buf(),
                id: identity.id.clone(),
                lease: Arc::new(LeaseRpc::default()),
                last_touch_ms: Arc::new(AtomicU64::new(now_ms())),
            },
        }
    }

    pub(crate) fn handle(&self) -> WorkerBoardLeaseHandle {
        self.handle.clone()
    }
}

impl Drop for WorkerBoardPresence {
    fn drop(&mut self) {
        self.handle.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timed_out_release_prevents_renewal_and_leaves_release_pending() {
        let state_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let lease = LeaseRpc::default();
        let active = lease.lock().unwrap();
        assert_eq!(
            lease.release(Some(state_dir.path()), "test-lease"),
            Err(WaitError::TimedOut)
        );
        assert!(lease.closing.load(Ordering::Acquire));
        assert!(!*active);
        drop(active);

        lease.renew(Some(state_dir.path()), "test-lease").unwrap();
        assert!(*lease.lock().unwrap());
    }

    #[test]
    fn nested_clud_mints_child_id_with_parent_instead_of_reusing_parent_id() {
        let resolved =
            resolve_foreground_identity(true, None, Some("clud-parent-1"), None, None, || {
                "clud-child-2".to_string()
            });
        assert_eq!(resolved.id, "clud-child-2");
        assert_eq!(resolved.parent.as_deref(), Some("clud-parent-1"));
        assert!(resolved.export_session_id);
        assert!(resolved.export_parent);
    }

    #[test]
    fn nested_clud_inside_session_start_or_named_parent_mints_child_instead_of_stealing_lease() {
        // Simulates a daemon session_start turn (CLUD_BOARD_ID=sess-42,
        // CLUD_BOARD_OWNER=sess-42, CLUD_SESSION_ID=clud-turn-99, IN_CLUD=1).
        let resolved = resolve_foreground_identity(
            true,
            Some("sess-42"),
            Some("clud-turn-99"),
            Some("grandparent"),
            Some("sess-42"),
            || "clud-nested-1".to_string(),
        );
        assert_eq!(resolved.id, "clud-nested-1");
        assert_eq!(resolved.parent.as_deref(), Some("sess-42"));
        assert!(resolved.export_session_id);
        assert!(resolved.export_board_id);
        assert!(resolved.export_parent);
    }

    #[test]
    fn top_level_clud_mints_and_exports_session_id_when_unset() {
        let resolved = resolve_foreground_identity(false, None, None, None, None, || {
            "clud-root-1".to_string()
        });
        assert_eq!(resolved.id, "clud-root-1");
        assert_eq!(resolved.parent, None);
        assert!(resolved.export_session_id);
    }

    #[test]
    fn explicit_board_id_override_in_nested_clud_is_respected_and_links_owner_as_parent() {
        let resolved = resolve_foreground_identity(
            true,
            Some("custom-worker"),
            Some("clud-parent-1"),
            None,
            Some("boss-owner"),
            || "unused".to_string(),
        );
        assert_eq!(resolved.id, "custom-worker");
        assert_eq!(resolved.parent.as_deref(), Some("boss-owner"));
        assert!(resolved.export_parent);
        assert!(!resolved.export_session_id);
        assert!(!resolved.export_board_id);
    }

    #[test]
    fn worker_board_identity_uses_session_id_and_isolates_nested_launches() {
        // Top-level centralized session without CLUD_BOARD_ID uses daemon session_id.
        let top = resolve_worker_board_identity("sess-100", &[]);
        assert_eq!(top.id, "sess-100");
        assert_eq!(top.parent, None);

        // Explicit CLUD_BOARD_ID on top-level centralized session is honored.
        let named = resolve_worker_board_identity(
            "sess-101",
            &[("CLUD_BOARD_ID".into(), "worker-alpha".into())],
        );
        assert_eq!(named.id, "worker-alpha");
        assert_eq!(named.parent, None);

        // Nested centralized session inheriting parent's owner mints session_id under parent.
        let nested = resolve_worker_board_identity(
            "sess-102",
            &[
                ("IN_CLUD".into(), "1".into()),
                ("CLUD_BOARD_ID".into(), "parent-boss".into()),
                ("CLUD_BOARD_OWNER".into(), "parent-boss".into()),
            ],
        );
        assert_eq!(nested.id, "sess-102");
        assert_eq!(nested.parent.as_deref(), Some("parent-boss"));

        let mut env = vec![
            ("clud_board_id".into(), "stale".into()),
            ("CLUD_BOARD_OWNER".into(), "parent-boss".into()),
            ("KEEP".into(), "1".into()),
        ];
        apply_worker_board_env(&mut env, &nested);
        assert_eq!(env_lookup(&env, "CLUD_BOARD_ID"), Some("sess-102"));
        assert_eq!(env_lookup(&env, BOARD_OWNER_ENV), Some("sess-102"));
        assert_eq!(env_lookup(&env, "CLUD_BOARD_PARENT"), Some("parent-boss"));
        assert_eq!(env_lookup(&env, "KEEP"), Some("1"));

        // Stale CLUD_BOARD_PARENT is stripped unconditionally when identity has no parent.
        let mut stale_env = vec![
            ("CLUD_BOARD_PARENT".into(), "stale-parent".into()),
            ("KEEP".into(), "1".into()),
        ];
        apply_worker_board_env(&mut stale_env, &top);
        assert_eq!(env_lookup(&stale_env, "CLUD_BOARD_ID"), Some("sess-100"));
        assert_eq!(env_lookup(&stale_env, BOARD_OWNER_ENV), Some("sess-100"));
        assert_eq!(env_lookup(&stale_env, "CLUD_BOARD_PARENT"), None);
    }

    #[test]
    fn throttle_helper_handles_window_boundaries_and_clock_backward_jumps() {
        assert!(should_throttle_touch(100_000, 100_000, 60_000));
        assert!(should_throttle_touch(100_000, 159_999, 60_000));
        assert!(!should_throttle_touch(100_000, 160_000, 60_000));
        assert!(!should_throttle_touch(100_000, 200_000, 60_000));
        // Wall-clock jumped backward (`last > now`): must not suppress renewal.
        assert!(!should_throttle_touch(100_000, 50_000, 60_000));
    }
}
