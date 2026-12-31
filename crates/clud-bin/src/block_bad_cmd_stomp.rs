//! Pre-edit advisory stomp warning hook (`#3056`).
//!
//! On `PreToolUse` for file-mutating tools (`Write`, `Edit`, `MultiEdit`,
//! `NotebookEdit`, `apply_patch`), resolves target file path(s) to their
//! canonical git worktree and queries
//! `GET /v1/board/agents?cwd=<worktree>&active_only=true` through a short-TTL
//! per-worktree cache (10s) with tight timeouts (150ms connect / 300ms
//! overall). When another unrelated active agent (excluding self and own
//! `parent`) occupies the worktree, returns a single deduplicated advisory
//! `additionalContext` notice — NEVER denies (always exits 0).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kernal_api::hash::Sha256Hasher;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::board_subagent::{short_agent_suffix, subagent_board_id};
use crate::daemon::{
    get_board_agents_for_worktree, resolve_board_location_for_cwd, resolve_board_state_dir,
};

use super::HookPayloadView;

const CACHE_TTL_MS: u64 = 10_000;
const STATE_PRUNE_MAX_AGE: Duration = Duration::from_secs(4 * 60 * 60);
const STATE_PRUNE_MAX_FILES: usize = 256;
const CACHE_DIR_NAME: &str = "board-stomp-cache";
const DEDUP_DIR_NAME: &str = "board-stomp-dedup";

const FILE_MUTATING_TOOLS: &[&str] = &[
    "Write",
    "Edit",
    "MultiEdit",
    "NotebookEdit",
    "apply_patch",
    "write_file",
    "edit_file",
    "write_to_file",
    "replace_file_content",
    "multi_replace_file_content",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct CallerIdentity {
    self_id: String,
    parent_id: Option<String>,
    /// Populated when a subagent payload omits `agent_type` (`-<short8>`), so
    /// we still exclude our own `<parent>/<type>-<short8>` card from peers.
    self_suffix: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CachedPeer {
    id: String,
    #[serde(default)]
    working_on: String,
    #[serde(default)]
    state: crate::daemon::BoardLeaseState,
}

#[derive(Debug, Serialize, Deserialize)]
struct WorktreeCacheEntry {
    fetched_at_ms: u64,
    agents: Vec<CachedPeer>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn sha256_prefix(input: &str) -> String {
    let hex = format!("{:x}", Sha256Hasher::digest(input.as_bytes()));
    hex[..16.min(hex.len())].to_string()
}

fn trimmed_non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn pick_str<'a>(value: &'a Value, snake: &str, camel: &str) -> Option<&'a str> {
    value
        .get(snake)
        .or_else(|| value.get(camel))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn is_file_mutating_tool(tool_name: &str) -> bool {
    FILE_MUTATING_TOOLS.contains(&tool_name)
}

fn first_non_empty_key(input: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        input
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
}

fn extract_apply_patch_paths(input: &Value) -> Vec<String> {
    let text = input
        .as_str()
        .or_else(|| input.get("patch").and_then(Value::as_str))
        .or_else(|| input.get("input").and_then(Value::as_str))
        .unwrap_or("");
    let prefixes = [
        "*** Update File: ",
        "*** Add File: ",
        "*** Delete File: ",
        "*** Move to: ",
    ];
    let mut paths = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = prefixes.iter().find_map(|p| trimmed.strip_prefix(p)) {
            let path = rest.trim();
            if !path.is_empty() {
                paths.push(path.to_string());
            }
        }
    }
    paths
}

/// Extract target file paths from a file-mutating tool's `tool_input`,
/// resolving relative paths against `cwd`.
fn extract_target_paths(tool_name: &str, tool_input: Option<&Value>, cwd: &Path) -> Vec<PathBuf> {
    let raw_paths = match (tool_name, tool_input) {
        ("apply_patch", Some(input)) => extract_apply_patch_paths(input),
        ("NotebookEdit", Some(input)) => {
            first_non_empty_key(input, &["notebook_path", "file_path", "path"])
                .into_iter()
                .collect()
        }
        (_, Some(input)) => {
            first_non_empty_key(input, &["file_path", "path", "Path", "TargetFile"])
                .into_iter()
                .collect()
        }
        (_, None) => Vec::new(),
    };
    if raw_paths.is_empty() {
        return vec![cwd.to_path_buf()];
    }
    raw_paths
        .into_iter()
        .map(|raw| {
            let candidate = PathBuf::from(raw);
            if candidate.is_absolute() {
                candidate
            } else {
                cwd.join(candidate)
            }
        })
        .collect()
}

/// Resolve the directory to probe for worktree ownership from a target path
/// (a file path maps to its parent directory; an existing directory stays as-is).
fn probe_dir_for_target(target: &Path) -> PathBuf {
    if target.is_dir() {
        return target.to_path_buf();
    }
    target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| target.to_path_buf())
}

fn resolve_caller_identity(
    raw_payload: &Value,
    session_id: Option<&str>,
    env_board_id: Option<&str>,
    env_session_id: Option<&str>,
    env_parent: Option<&str>,
) -> CallerIdentity {
    let base_id = trimmed_non_empty(env_board_id).or_else(|| trimmed_non_empty(env_session_id));

    if let Some(agent_id) = pick_str(raw_payload, "agent_id", "agentId") {
        let agent_type = pick_str(raw_payload, "agent_type", "agentType").unwrap_or("");
        let parent = base_id.unwrap_or("");
        let self_id = subagent_board_id(parent, agent_type, agent_id);
        let self_suffix = if agent_type.is_empty() {
            let short = short_agent_suffix(agent_id);
            (!short.is_empty()).then(|| format!("-{short}"))
        } else {
            None
        };
        return CallerIdentity {
            self_id,
            parent_id: (!parent.is_empty()).then(|| parent.to_string()),
            self_suffix,
        };
    }

    let self_id = base_id
        .or_else(|| trimmed_non_empty(session_id))
        .unwrap_or("")
        .to_string();
    let parent_id = trimmed_non_empty(env_parent)
        .filter(|p| *p != self_id.as_str())
        .map(str::to_string);
    CallerIdentity {
        self_id,
        parent_id,
        self_suffix: None,
    }
}

fn is_self_suffix_match(peer_id: &str, caller: &CallerIdentity) -> bool {
    let Some(ref suffix) = caller.self_suffix else {
        return false;
    };
    let scope_matches = match &caller.parent_id {
        Some(parent) => peer_id.starts_with(&format!("{parent}/")),
        // Without a parent, `subagent_board_id("", kind, id)` has no `/`, so
        // never match another parent's `<other>/<kind>-<short>` card.
        None => !peer_id.contains('/'),
    };
    scope_matches && peer_id.ends_with(suffix.as_str())
}

fn filter_conflicting_peers(agents: &[CachedPeer], caller: &CallerIdentity) -> Vec<CachedPeer> {
    let mut out: Vec<CachedPeer> = agents
        .iter()
        .filter(|peer| {
            let active = peer.state.wire().is_empty()
                || peer.state == crate::daemon::BoardLeaseState::Active;
            if !active || peer.id.is_empty() {
                return false;
            }
            if !caller.self_id.is_empty() && peer.id == caller.self_id {
                return false;
            }
            if caller.parent_id.as_deref() == Some(peer.id.as_str()) {
                return false;
            }
            if is_self_suffix_match(&peer.id, caller) {
                return false;
            }
            true
        })
        .cloned()
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out.dedup_by(|a, b| a.id == b.id);
    out
}

fn cache_is_fresh(fetched_at_ms: u64, now: u64) -> bool {
    now >= fetched_at_ms && now - fetched_at_ms < CACHE_TTL_MS
}

fn cache_path(state_dir: &Path, worktree_key: &str) -> PathBuf {
    state_dir
        .join(CACHE_DIR_NAME)
        .join(format!("{}.json", sha256_prefix(worktree_key)))
}

fn dedup_path(state_dir: &Path, self_id: &str, worktree_key: &str) -> PathBuf {
    let key = format!("{self_id}\0{worktree_key}");
    state_dir
        .join(DEDUP_DIR_NAME)
        .join(format!("{}.txt", sha256_prefix(&key)))
}

/// Keep hook cache/dedup directories bounded in file count and age so exited
/// sessions never accumulate unbounded state files on disk.
fn prune_state_dir(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    let mut survivors: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(UNIX_EPOCH);
        let expired = now
            .duration_since(modified)
            .is_ok_and(|age| age > STATE_PRUNE_MAX_AGE);
        if expired {
            let _ = fs::remove_file(&path);
        } else {
            survivors.push((modified, path));
        }
    }
    if survivors.len() > STATE_PRUNE_MAX_FILES {
        survivors.sort_by_key(|(mtime, _)| *mtime);
        let remove_count = survivors.len() - STATE_PRUNE_MAX_FILES;
        for (_, path) in survivors.into_iter().take(remove_count) {
            let _ = fs::remove_file(path);
        }
    }
}

fn load_cached_agents(state_dir: &Path, worktree_key: &str, now: u64) -> Option<Vec<CachedPeer>> {
    let raw = fs::read_to_string(cache_path(state_dir, worktree_key)).ok()?;
    let entry: WorktreeCacheEntry = serde_json::from_str(&raw).ok()?;
    cache_is_fresh(entry.fetched_at_ms, now).then_some(entry.agents)
}

fn store_cached_agents(state_dir: &Path, worktree_key: &str, now: u64, agents: &[CachedPeer]) {
    let entry = WorktreeCacheEntry {
        fetched_at_ms: now,
        agents: agents.to_vec(),
    };
    if let Ok(bytes) = serde_json::to_vec(&entry) {
        let path = cache_path(state_dir, worktree_key);
        let _ = crate::fs_private::write_private_atomic(&path, &bytes);
        if let Some(dir) = path.parent() {
            prune_state_dir(dir);
        }
    }
}

fn parse_agents_response(body: &Value) -> Vec<CachedPeer> {
    body.get("agents")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    let id = v.get("id")?.as_str()?.trim();
                    if id.is_empty() {
                        return None;
                    }
                    Some(CachedPeer {
                        id: id.to_string(),
                        working_on: v
                            .get("working_on")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string(),
                        state: v.get("state").and_then(Value::as_str).map_or(
                            crate::daemon::BoardLeaseState::Active,
                            crate::daemon::BoardLeaseState::from,
                        ),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn format_warning(worktree_display: &str, peers: &[CachedPeer]) -> String {
    let summary: Vec<String> = peers
        .iter()
        .map(|p| {
            if p.working_on.is_empty() {
                format!("`{}`", p.id)
            } else {
                format!("`{}` ({})", p.id, p.working_on)
            }
        })
        .collect();
    format!(
        "[clud board] advisory: active agent(s) already occupy worktree `{worktree_display}`: {}. \
Coordinate via `board_post` or use another worktree before editing.",
        summary.join(", ")
    )
}

fn dedup_warning_for_worktree(
    state_dir: &Path,
    self_id: &str,
    worktree_display: &str,
    worktree_key: &str,
    peers: &[CachedPeer],
) -> Option<String> {
    if peers.is_empty() {
        if !self_id.is_empty() {
            let _ = fs::remove_file(dedup_path(state_dir, self_id, worktree_key));
        }
        return None;
    }
    // Anonymous callers with empty `self_id` must not share a global dedup file
    // or one anonymous session would silence warnings for another.
    if !self_id.is_empty() {
        let path = dedup_path(state_dir, self_id, worktree_key);
        let signature: String = peers
            .iter()
            .map(|p| p.id.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if fs::read_to_string(&path).ok().as_deref() == Some(signature.as_str()) {
            return None;
        }
        let _ = crate::fs_private::write_private_atomic(&path, signature.as_bytes());
        if let Some(dir) = path.parent() {
            prune_state_dir(dir);
        }
    }
    Some(format_warning(worktree_display, peers))
}

/// Evaluate an advisory pre-edit stomp warning for a `PreToolUse` payload.
/// Strictly best-effort: returns `None` when not a file-mutating tool, when no
/// daemon is running, on timeout/error, when no unrelated active peers occupy
/// the target worktree, or when this exact conflict set was already warned.
pub(super) fn advisory_note(raw_payload: &Value, payload: &HookPayloadView) -> Option<String> {
    if !is_file_mutating_tool(&payload.tool_name) {
        return None;
    }
    let state_dir = resolve_board_state_dir(None)?;
    if !state_dir.join("daemon.json").is_file() {
        return None;
    }
    let caller = resolve_caller_identity(
        raw_payload,
        payload.session_id.as_deref(),
        non_empty_env("CLUD_BOARD_ID").as_deref(),
        non_empty_env("CLUD_SESSION_ID").as_deref(),
        non_empty_env("CLUD_BOARD_PARENT").as_deref(),
    );
    let targets = extract_target_paths(
        &payload.tool_name,
        payload.tool_input.as_ref(),
        &payload.cwd,
    );
    let now = now_ms();
    let mut seen_worktrees = BTreeSet::new();
    let mut warnings = Vec::new();

    for target in targets {
        let probe = probe_dir_for_target(&target);
        let loc = resolve_board_location_for_cwd(&probe.to_string_lossy());
        if loc.worktree_key.is_empty() || !seen_worktrees.insert(loc.worktree_key.clone()) {
            continue;
        }
        let agents = match load_cached_agents(&state_dir, &loc.worktree_key, now) {
            Some(cached) => cached,
            None => {
                let Some(body) = get_board_agents_for_worktree(&state_dir, &loc.worktree) else {
                    continue;
                };
                let parsed = parse_agents_response(&body);
                store_cached_agents(&state_dir, &loc.worktree_key, now, &parsed);
                parsed
            }
        };
        let peers = filter_conflicting_peers(&agents, &caller);
        if let Some(msg) = dedup_warning_for_worktree(
            &state_dir,
            &caller.self_id,
            &loc.worktree,
            &loc.worktree_key,
            &peers,
        ) {
            warnings.push(msg);
        }
    }

    (!warnings.is_empty()).then(|| warnings.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::platform::fs::TemporaryDirectory;
    use serde_json::json;

    #[test]
    fn extracts_target_paths_for_edit_write_notebook_and_apply_patch() {
        let cwd = Path::new("/repo");
        assert_eq!(
            extract_target_paths("Edit", Some(&json!({"file_path": "src/main.rs"})), cwd),
            vec![PathBuf::from("/repo/src/main.rs")]
        );
        assert_eq!(
            extract_target_paths(
                "NotebookEdit",
                Some(&json!({"notebook_path": "/abs/nb.ipynb"})),
                cwd
            ),
            vec![PathBuf::from("/abs/nb.ipynb")]
        );
        let patch = "*** Begin Patch\n*** Update File: a/one.rs\n*** Move to: c/moved.rs\n@@\n*** Add File: b/two.rs\n*** End Patch\n";
        assert_eq!(
            extract_target_paths("apply_patch", Some(&json!({"patch": patch})), cwd),
            vec![
                PathBuf::from("/repo/a/one.rs"),
                PathBuf::from("/repo/c/moved.rs"),
                PathBuf::from("/repo/b/two.rs"),
            ]
        );
        // Empty input falls back to cwd.
        assert_eq!(
            extract_target_paths("Write", Some(&json!({})), cwd),
            vec![PathBuf::from("/repo")]
        );
    }

    #[test]
    fn filters_out_self_parent_idle_and_scopes_suffix_exclusion() {
        let caller = resolve_caller_identity(
            &json!({"agent_id": "sub12345678", "agent_type": "Explore"}),
            Some("sess-1"),
            Some("parent-boss"),
            None,
            None,
        );
        let agents = vec![
            CachedPeer {
                id: "parent-boss".into(),
                working_on: "coordinating".into(),
                state: "active".into(),
            },
            CachedPeer {
                id: "parent-boss/explore-sub12345".into(),
                working_on: "self".into(),
                state: "active".into(),
            },
            CachedPeer {
                id: "idle-peer".into(),
                working_on: "done".into(),
                state: "idle".into(),
            },
            CachedPeer {
                id: "unrelated-worker".into(),
                working_on: "editing tests".into(),
                state: "active".into(),
            },
        ];
        let peers = filter_conflicting_peers(&agents, &caller);
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].id, "unrelated-worker");

        // Subagent with missing parent and missing agent_type must NOT exclude
        // another parent's `<other>/<kind>-<short>` subagent.
        let orphan_sub =
            resolve_caller_identity(&json!({"agent_id": "sub12345678"}), None, None, None, None);
        let foreign_sub = vec![
            CachedPeer {
                id: "other-boss/coder-sub12345".into(),
                working_on: "editing".into(),
                state: "active".into(),
            },
            CachedPeer {
                id: "explore-sub12345".into(),
                working_on: "self".into(),
                state: "active".into(),
            },
        ];
        let filtered = filter_conflicting_peers(&foreign_sub, &orphan_sub);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "other-boss/coder-sub12345");
    }

    #[test]
    fn deduplicates_per_worktree_isolates_anonymous_callers_and_resets_on_change() {
        let tmp = TemporaryDirectory::new().unwrap();
        let state_dir = tmp.path();
        let peer_a = vec![CachedPeer {
            id: "worker-a".into(),
            working_on: "editing lib.rs".into(),
            state: "active".into(),
        }];
        let peer_ab = vec![
            peer_a[0].clone(),
            CachedPeer {
                id: "worker-b".into(),
                working_on: String::new(),
                state: "active".into(),
            },
        ];

        // First edit warns.
        let first = dedup_warning_for_worktree(state_dir, "me", "/repo", "/repo", &peer_a);
        assert!(first.as_deref().is_some_and(|s| s.contains("worker-a")));

        // Second edit with identical peer set is deduplicated.
        assert!(dedup_warning_for_worktree(state_dir, "me", "/repo", "/repo", &peer_a).is_none());

        // Anonymous callers (empty self_id) never suppress each other via a shared file.
        assert!(dedup_warning_for_worktree(state_dir, "", "/repo", "/repo", &peer_a).is_some());
        assert!(dedup_warning_for_worktree(state_dir, "", "/repo", "/repo", &peer_a).is_some());

        // New peer joins -> warns once for updated peer set.
        let second = dedup_warning_for_worktree(state_dir, "me", "/repo", "/repo", &peer_ab);
        assert!(second
            .as_deref()
            .is_some_and(|s| s.contains("worker-a") && s.contains("worker-b")));

        // Conflict clears -> removes dedup marker so a later conflict warns again.
        assert!(dedup_warning_for_worktree(state_dir, "me", "/repo", "/repo", &[]).is_none());
        let again = dedup_warning_for_worktree(state_dir, "me", "/repo", "/repo", &peer_a);
        assert!(again.as_deref().is_some_and(|s| s.contains("worker-a")));
    }

    #[test]
    fn cache_freshness_respects_ttl_and_clock_backward_jumps() {
        assert!(cache_is_fresh(100_000, 100_000));
        assert!(cache_is_fresh(100_000, 109_999));
        assert!(!cache_is_fresh(100_000, 110_000));
        // Backward clock jump invalidates cache cleanly.
        assert!(!cache_is_fresh(100_000, 50_000));
    }

    #[test]
    fn non_mutating_tools_and_missing_daemon_return_none() {
        let payload = HookPayloadView {
            tool_name: "Read".into(),
            command: String::new(),
            cwd: PathBuf::from("/tmp"),
            session_id: Some("sess-1".into()),
            agent_id: None,
            agent_type: None,
            transcript_path: None,
            tool_input: Some(json!({"file_path": "/tmp/a.rs"})),
        };
        assert!(advisory_note(&json!({}), &payload).is_none());
    }
}
