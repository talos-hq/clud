//! Best-effort daemon board HTTP client for hooks (`SubagentStart` /
//! `SubagentStop`) and foreground `clud` sessions.
//!
//! Always uses tight bounded timeouts so an unavailable or busy daemon never
//! blocks agent startup, hooks, or exit.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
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

#[derive(Clone)]
struct ActiveForegroundLease {
    state_dir: Option<PathBuf>,
    id: String,
    /// Strictly orders any in-flight throttled renewal ahead of Drop release
    /// so a detached renewal thread can never resurrect a released lease.
    released: Arc<Mutex<bool>>,
}

fn foreground_slot() -> &'static Mutex<Option<ActiveForegroundLease>> {
    static SLOT: OnceLock<Mutex<Option<ActiveForegroundLease>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

static LAST_FOREGROUND_TOUCH_MS: AtomicU64 = AtomicU64::new(0);

/// RAII guard registering a foreground `clud` session on `/v1/board/agents`
/// with a bounded activity lease and releasing it on exit.
pub struct ForegroundBoardPresence {
    state_dir: Option<PathBuf>,
    id: String,
    released: Arc<Mutex<bool>>,
}

impl Drop for ForegroundBoardPresence {
    fn drop(&mut self) {
        {
            let mut slot = foreground_slot()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.as_ref().is_some_and(|active| active.id == self.id) {
                *slot = None;
            }
        }
        let mut released = self
            .released
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *released = true;
        let payload = json!({
            "id": self.id,
            "release": true,
        });
        let _ = post_board_agent(self.state_dir.as_deref(), &payload);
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

    let cwd = plan
        .cwd
        .clone()
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        })
        .unwrap_or_default();
    let mut payload = json!({
        "id": identity.id,
        "cwd": cwd,
        "kind": plan.backend.executable_name(),
        "active": true,
    });
    if let Some(parent) = &identity.parent {
        payload["parent"] = json!(parent);
    }

    let response = post_board_agent(Some(&resolved_dir), &payload)?;
    emit_conflict_notice(&response, identity.parent.as_deref());

    let released = Arc::new(Mutex::new(false));
    LAST_FOREGROUND_TOUCH_MS.store(now_ms(), Ordering::Relaxed);
    *foreground_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ActiveForegroundLease {
        state_dir: Some(resolved_dir.clone()),
        id: identity.id.clone(),
        released: Arc::clone(&released),
    });

    Some(ForegroundBoardPresence {
        state_dir: Some(resolved_dir),
        id: identity.id,
        released,
    })
}

fn emit_conflict_notice(response: &Value, parent: Option<&str>) {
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

/// Best-effort throttled lease renewal when a foreground subprocess streams
/// output lines, so long non-interactive `clud -p` / `clud loop` runs stay
/// active without blocking the stdout reader or racing with Drop release.
pub(crate) fn touch_foreground_board_lease_throttled() {
    let now = now_ms();
    let last = LAST_FOREGROUND_TOUCH_MS.load(Ordering::Relaxed);
    if now.saturating_sub(last) < FOREGROUND_TOUCH_THROTTLE_MS {
        return;
    }
    let active = foreground_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let Some(active) = active else {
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
            let released = active
                .released
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *released {
                return;
            }
            let payload = json!({
                "id": active.id,
                "active": true,
            });
            let _ = post_board_agent(active.state_dir.as_deref(), &payload);
        });
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
