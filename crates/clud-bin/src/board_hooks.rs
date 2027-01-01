//! Interactive PTY board lease lifecycle hooks (`#3054`):
//! - `UserPromptSubmit`: renew active lease and refresh `cwd` on turn start.
//! - `PostToolUse` / `PostToolUseFailure`: throttled (at most once per 60s)
//!   lease renewal so long active turns stay active without per-tool HTTP noise.
//! - `Stop` / `SessionEnd`: release lease immediately when returning to idle
//!   (preserving `working_on`), and clear the throttle stamp.
//! - `CwdChanged`: update `cwd`/`worktree` while preserving lease state, and
//!   emit an advisory stderr notice if entering a worktree occupied by another
//!   active unrelated agent.
//!
//! All calls are strictly best-effort and advisory (bounded daemon timeouts,
//! never panic, never block, never change hook exit codes).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use kernal_api::hash::Sha256Hasher;
use serde_json::{json, Value};

use crate::board_subagent::{short_agent_suffix, subagent_board_id};
use crate::daemon::{emit_board_conflict_notice, post_board_agent, resolve_board_state_dir};
use crate::hook_event::HookEvent;

const POST_TOOL_RENEW_THROTTLE_MS: u64 = 60_000;
const THROTTLE_DIR_NAME: &str = "board-hook-throttle";

#[derive(Debug, Clone, PartialEq, Eq)]
struct HookBoardIdentity {
    id: String,
    parent: Option<String>,
    /// Populated ONLY when a subagent hook payload carries `agent_id` without
    /// `agent_type` (e.g. `-abcdef12`). Used as `release_match_suffix` on
    /// `Stop`/`SessionEnd`, and signals renew/move handlers to skip rather than
    /// fabricating a duplicate `<parent>/agent-<short>` ghost card.
    subagent_missing_type_suffix: Option<String>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn trimmed_non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn pick_str<'a>(value: &'a Value, snake: &str, camel: &str) -> Option<&'a str> {
    value
        .get(snake)
        .or_else(|| value.get(camel))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn resolve_hook_identity_from(
    payload: &Value,
    env_board_id: Option<&str>,
    env_session_id: Option<&str>,
    env_parent: Option<&str>,
) -> Option<HookBoardIdentity> {
    let base_id = trimmed_non_empty(env_board_id).or_else(|| trimmed_non_empty(env_session_id));

    // Subagent payloads carry `agent_id` / `agentId`. Resolve to the subagent's
    // own board id so a subagent never renews, moves, or releases its parent.
    if let Some(agent_id) = pick_str(payload, "agent_id", "agentId") {
        let agent_type = pick_str(payload, "agent_type", "agentType").unwrap_or("");
        let parent = base_id.unwrap_or("");
        let id = subagent_board_id(parent, agent_type, agent_id);
        let subagent_missing_type_suffix = if agent_type.is_empty() {
            let short = short_agent_suffix(agent_id);
            (!short.is_empty()).then(|| format!("-{short}"))
        } else {
            None
        };
        return Some(HookBoardIdentity {
            id,
            parent: (!parent.is_empty()).then(|| parent.to_string()),
            subagent_missing_type_suffix,
        });
    }

    let id = base_id
        .or_else(|| pick_str(payload, "session_id", "sessionId"))?
        .to_string();
    let parent = trimmed_non_empty(env_parent)
        .filter(|p| *p != id.as_str())
        .map(str::to_string);
    Some(HookBoardIdentity {
        id,
        parent,
        subagent_missing_type_suffix: None,
    })
}

fn resolve_hook_identity(payload: &Value) -> Option<HookBoardIdentity> {
    resolve_hook_identity_from(
        payload,
        non_empty_env("CLUD_BOARD_ID").as_deref(),
        non_empty_env("CLUD_SESSION_ID").as_deref(),
        non_empty_env("CLUD_BOARD_PARENT").as_deref(),
    )
}

fn resolve_cwd_string(payload: &Value, fallback: Option<&Path>) -> Option<String> {
    if let Some(raw) = pick_str(payload, "cwd", "cwd") {
        return Some(raw.to_string());
    }
    if let Some(path) = fallback {
        return Some(path.to_string_lossy().into_owned());
    }
    std::env::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

fn build_renew_payload(identity: &HookBoardIdentity, cwd: Option<&str>) -> Value {
    let mut body = json!({
        "id": identity.id,
        "active": true,
    });
    if let Some(cwd) = cwd.filter(|s| !s.is_empty()) {
        body["cwd"] = json!(cwd);
    }
    if let Some(parent) = &identity.parent {
        body["parent"] = json!(parent);
    }
    body
}

fn build_release_payload(identity: &HookBoardIdentity) -> Value {
    let mut body = json!({
        "id": identity.id,
        "release": true,
    });
    if let Some(parent) = &identity.parent {
        body["parent"] = json!(parent);
    }
    if let Some(suffix) = &identity.subagent_missing_type_suffix {
        body["release_match_suffix"] = json!(suffix);
    }
    body
}

fn build_cwd_changed_payload(identity: &HookBoardIdentity, new_cwd: &Path) -> Value {
    // Omit `active` and `release` so `board_agents::upsert` uses
    // `LeaseIntent::Preserve`, updating cwd/worktree/repo/branch without
    // accidentally acquiring or releasing a lease.
    let mut body = json!({
        "id": identity.id,
        "cwd": new_cwd.to_string_lossy(),
    });
    if let Some(parent) = &identity.parent {
        body["parent"] = json!(parent);
    }
    body
}

fn throttle_stamp_path(state_dir: &Path, id: &str) -> PathBuf {
    let hex = format!("{:x}", Sha256Hasher::digest(id.as_bytes()));
    let prefix = &hex[..16.min(hex.len())];
    state_dir
        .join(THROTTLE_DIR_NAME)
        .join(format!("{prefix}.ts"))
}

fn should_renew_post_tool(state_dir: &Path, id: &str, now: u64) -> bool {
    let path = throttle_stamp_path(state_dir, id);
    let Ok(raw) = fs::read_to_string(&path) else {
        return true;
    };
    let Ok(last_ms) = raw.trim().parse::<u64>() else {
        return true;
    };
    // Treat future-dated stamps (wall-clock stepped backward) as stale so a
    // clock jump can never wedge renewals (#1910 pattern).
    last_ms > now || now - last_ms >= POST_TOOL_RENEW_THROTTLE_MS
}

fn write_renew_stamp(state_dir: &Path, id: &str, now: u64) {
    let path = throttle_stamp_path(state_dir, id);
    let _ = crate::fs_private::write_private_atomic(&path, now.to_string().as_bytes());
}

fn clear_renew_stamp(state_dir: &Path, id: &str) {
    let _ = fs::remove_file(throttle_stamp_path(state_dir, id));
}

/// Remove any persisted throttle stamp for `id` (called by `SubagentStop` so
/// finished subagents never leave orphan stamp files behind).
pub(crate) fn clear_throttle_stamp_for_id(id: &str) {
    if let Some(state_dir) = resolve_board_state_dir(None) {
        clear_renew_stamp(&state_dir, id);
    }
}

fn parse_json_or_empty(raw_payload: &str) -> Value {
    if raw_payload.trim().is_empty() {
        Value::Object(serde_json::Map::new())
    } else {
        serde_json::from_str(raw_payload).unwrap_or_else(|_| Value::Object(serde_json::Map::new()))
    }
}

/// Observe a hook lifecycle event (`UserPromptSubmit`, `PostToolUse`,
/// `PostToolUseFailure`, `Stop`, `SessionEnd`) and apply the corresponding
/// best-effort board lease transition.
pub fn observe(event: &HookEvent, raw_payload: &str) {
    if !matches!(
        event,
        HookEvent::UserPromptSubmit
            | HookEvent::PostToolUse
            | HookEvent::PostToolUseFailure
            | HookEvent::Stop
            | HookEvent::SessionEnd
    ) {
        return;
    }
    let Some(state_dir) = resolve_board_state_dir(None) else {
        return;
    };
    observe_at(&state_dir, event, raw_payload);
}

fn observe_at(state_dir: &Path, event: &HookEvent, raw_payload: &str) {
    // Fast-path: skip both stamp I/O and HTTP when no daemon is active here.
    if !state_dir.join("daemon.json").is_file() {
        return;
    }

    let payload = parse_json_or_empty(raw_payload);
    let Some(identity) = resolve_hook_identity(&payload) else {
        return;
    };

    match event {
        HookEvent::UserPromptSubmit => {
            if identity.subagent_missing_type_suffix.is_some() {
                return;
            }
            let cwd = resolve_cwd_string(&payload, None);
            let body = build_renew_payload(&identity, cwd.as_deref());
            if post_board_agent(Some(state_dir), &body).is_some() {
                write_renew_stamp(state_dir, &identity.id, now_ms());
            }
        }
        HookEvent::PostToolUse | HookEvent::PostToolUseFailure => {
            // Avoid fabricating a duplicate `<parent>/agent-<short>` ghost card
            // when a subagent payload omits `agent_type` (`SubagentStart`
            // already grants a 15-minute lease).
            if identity.subagent_missing_type_suffix.is_some() {
                return;
            }
            let now = now_ms();
            if !should_renew_post_tool(state_dir, &identity.id, now) {
                return;
            }
            let cwd = resolve_cwd_string(&payload, None);
            let body = build_renew_payload(&identity, cwd.as_deref());
            if post_board_agent(Some(state_dir), &body).is_some() {
                write_renew_stamp(state_dir, &identity.id, now);
            }
        }
        HookEvent::Stop | HookEvent::SessionEnd => {
            clear_renew_stamp(state_dir, &identity.id);
            let body = build_release_payload(&identity);
            let _ = post_board_agent(Some(state_dir), &body);
        }
        _ => {}
    }
}

/// Handle `CwdChanged`: update the agent's board `cwd`/`worktree` while
/// preserving its lease state, and emit an advisory stderr notice if another
/// unrelated active agent already occupies the target worktree.
pub fn on_cwd_changed(payload: &Value, new_cwd: &Path) {
    let Some(state_dir) = resolve_board_state_dir(None) else {
        return;
    };
    if !state_dir.join("daemon.json").is_file() {
        return;
    }
    let Some(identity) = resolve_hook_identity(payload) else {
        return;
    };
    if identity.subagent_missing_type_suffix.is_some() {
        return;
    }
    let body = build_cwd_changed_payload(&identity, new_cwd);
    if let Some(response) = post_board_agent(Some(&state_dir), &body) {
        emit_board_conflict_notice(&response, identity.parent.as_deref());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::platform::fs::TemporaryDirectory;

    #[test]
    fn resolves_main_session_and_subagent_identities() {
        let main_payload = json!({ "session_id": "sess-from-payload" });
        assert_eq!(
            resolve_hook_identity_from(&main_payload, Some("board-1"), Some("sess-1"), Some("p-0")),
            Some(HookBoardIdentity {
                id: "board-1".to_string(),
                parent: Some("p-0".to_string()),
                subagent_missing_type_suffix: None,
            })
        );
        // Whitespace-only env_board_id must fall back to env_session_id.
        assert_eq!(
            resolve_hook_identity_from(&main_payload, Some("   "), Some("sess-1"), None),
            Some(HookBoardIdentity {
                id: "sess-1".to_string(),
                parent: None,
                subagent_missing_type_suffix: None,
            })
        );
        assert_eq!(
            resolve_hook_identity_from(&main_payload, None, None, None),
            Some(HookBoardIdentity {
                id: "sess-from-payload".to_string(),
                parent: None,
                subagent_missing_type_suffix: None,
            })
        );

        let sub_payload = json!({
            "session_id": "sess-1",
            "agent_id": "abcdef123456",
            "agent_type": "Explore",
        });
        assert_eq!(
            resolve_hook_identity_from(&sub_payload, Some("parent-1"), Some("sess-1"), None),
            Some(HookBoardIdentity {
                id: "parent-1/explore-abcdef12".to_string(),
                parent: Some("parent-1".to_string()),
                subagent_missing_type_suffix: None,
            })
        );

        // Subagent payload missing `agent_type` records suffix fallback so Stop
        // can release the real card while renew/move skip ghost-card creation.
        let sub_no_type = json!({
            "session_id": "sess-1",
            "agentId": "abcdef123456",
        });
        let resolved =
            resolve_hook_identity_from(&sub_no_type, Some("parent-1"), None, None).unwrap();
        assert_eq!(resolved.parent.as_deref(), Some("parent-1"));
        assert_eq!(
            resolved.subagent_missing_type_suffix.as_deref(),
            Some("-abcdef12")
        );
        let release = build_release_payload(&resolved);
        assert_eq!(release["release"], true);
        assert_eq!(release["release_match_suffix"], "-abcdef12");
    }

    #[test]
    fn throttle_stamp_bounds_post_tool_renewals_repairs_clock_jump_and_clears_on_stop() {
        let tmp = TemporaryDirectory::new().unwrap();
        let state_dir = tmp.path();
        let id = "session-interactive-1";

        assert!(should_renew_post_tool(state_dir, id, 100_000));
        write_renew_stamp(state_dir, id, 100_000);
        assert!(!should_renew_post_tool(state_dir, id, 100_000 + 30_000));
        assert!(!should_renew_post_tool(
            state_dir,
            id,
            100_000 + POST_TOOL_RENEW_THROTTLE_MS - 1
        ));
        assert!(should_renew_post_tool(
            state_dir,
            id,
            100_000 + POST_TOOL_RENEW_THROTTLE_MS
        ));
        // Future-dated stamp (clock stepped backward) must NOT wedge renewals.
        assert!(should_renew_post_tool(state_dir, id, 50_000));

        clear_renew_stamp(state_dir, id);
        assert!(should_renew_post_tool(state_dir, id, 100_000 + 1_000));
    }

    #[test]
    fn fast_path_skips_all_io_when_daemon_json_is_absent() {
        let tmp = TemporaryDirectory::new().unwrap();
        let state_dir = tmp.path();
        observe_at(
            state_dir,
            &HookEvent::UserPromptSubmit,
            r#"{"session_id":"no-daemon","cwd":"/tmp"}"#,
        );
        observe_at(
            state_dir,
            &HookEvent::PostToolUse,
            r#"{"session_id":"no-daemon","tool_name":"Bash"}"#,
        );
        assert!(!state_dir.join(THROTTLE_DIR_NAME).exists());
    }

    #[test]
    fn payload_builders_preserve_lease_intent_contracts() {
        let id = HookBoardIdentity {
            id: "worker-a".to_string(),
            parent: Some("lead-1".to_string()),
            subagent_missing_type_suffix: None,
        };

        let renew = build_renew_payload(&id, Some("/repo/wt"));
        assert_eq!(renew["id"], "worker-a");
        assert_eq!(renew["active"], true);
        assert_eq!(renew["cwd"], "/repo/wt");
        assert_eq!(renew["parent"], "lead-1");
        assert!(renew.get("release").is_none());

        let release = build_release_payload(&id);
        assert_eq!(release["id"], "worker-a");
        assert_eq!(release["release"], true);
        assert_eq!(release["parent"], "lead-1");
        assert!(release.get("working_on").is_none());
        assert!(release.get("release_match_suffix").is_none());

        let moved = build_cwd_changed_payload(&id, Path::new("/repo/wt-2"));
        assert_eq!(moved["id"], "worker-a");
        assert_eq!(moved["cwd"], "/repo/wt-2");
        assert_eq!(moved["parent"], "lead-1");
        assert!(moved.get("active").is_none());
        assert!(moved.get("release").is_none());
    }
}
