//! Per-`(session_id, tool_use_id)` PreToolUse verdict deduplication (#3274).
//!
//! When Codex runs both the global `~/.codex/hooks.json` `clud-cmd-scan` hook
//! and the session-flag `-c hooks.PreToolUse` `clud-cmd-scan` hook for the
//! exact same tool call, a second invocation with the same `tool_use_id`
//! replays the first invocation's verdict immediately without re-incrementing
//! stateful guards (`reread`, `hop`, `hunt`, `slice`, `gitstate`, `repeat`,
//! `verify_ratio`, `proc_scan`, `cilog`, `imgview`) or re-running Tier B
//! declared hooks.
//!
//! Fail-open: missing `session_id` / `tool_use_id` or any state I/O error
//! bypasses the cache without blocking the call.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use kernal_api::hash::Sha256Hasher as Sha256;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const DIR_NAME: &str = "hook-dedup";
const HASH_DOMAIN: &str = "clud-hook-dedup-v1\0";
const MAX_ENTRIES: usize = 64;
const TTL_SECS: u64 = 120;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CachedVerdict {
    pub exit_code: i32,
    #[serde(default)]
    pub stdout: Option<Value>,
    #[serde(default)]
    pub raw_stdout: Option<String>,
    #[serde(default)]
    pub stderr: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DedupEntry {
    tool_use_id: String,
    cached_at: u64,
    verdict: CachedVerdict,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct DedupLedger {
    entries: Vec<DedupEntry>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn session_file(state_dir: &Path, session_id: &str) -> PathBuf {
    let digest = Sha256::digest(format!("{HASH_DOMAIN}{session_id}").as_bytes());
    state_dir.join(DIR_NAME).join(format!("{digest:x}.json"))
}

fn read_ledger(path: &Path) -> Option<DedupLedger> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub(super) fn lookup_at(
    state_dir: &Path,
    session_id: &str,
    tool_use_id: &str,
    now: u64,
) -> Option<CachedVerdict> {
    if session_id.is_empty() || tool_use_id.is_empty() {
        return None;
    }
    let ledger = read_ledger(&session_file(state_dir, session_id))?;
    ledger
        .entries
        .into_iter()
        .rev()
        .find(|entry| {
            entry.tool_use_id == tool_use_id && now.saturating_sub(entry.cached_at) <= TTL_SECS
        })
        .map(|entry| entry.verdict)
}

pub(super) fn record_at(
    state_dir: &Path,
    session_id: &str,
    tool_use_id: &str,
    verdict: &CachedVerdict,
    now: u64,
) {
    if session_id.is_empty() || tool_use_id.is_empty() {
        return;
    }
    let path = session_file(state_dir, session_id);
    let existing = read_ledger(&path);
    let mut entries = existing
        .as_ref()
        .map(|ledger| ledger.entries.clone())
        .unwrap_or_default();
    entries.retain(|entry| {
        entry.tool_use_id != tool_use_id && now.saturating_sub(entry.cached_at) <= TTL_SECS
    });
    entries.push(DedupEntry {
        tool_use_id: tool_use_id.to_string(),
        cached_at: now,
        verdict: verdict.clone(),
    });
    if entries.len() > MAX_ENTRIES {
        let excess = entries.len() - MAX_ENTRIES;
        entries.drain(0..excess);
    }
    if let Ok(bytes) = serde_json::to_vec(&DedupLedger { entries }) {
        let _ = super::block_bad_cmd_repeat::write_fast(&path, &bytes, existing.is_none());
    }
}

pub(super) fn lookup(session_id: &str, tool_use_id: &str) -> Option<CachedVerdict> {
    let state_dir = crate::daemon::default_state_dir().ok()?;
    lookup_at(&state_dir, session_id, tool_use_id, now_secs())
}

pub(super) fn record(session_id: &str, tool_use_id: &str, verdict: &CachedVerdict) {
    let Ok(state_dir) = crate::daemon::default_state_dir() else {
        return;
    };
    record_at(&state_dir, session_id, tool_use_id, verdict, now_secs());
}

/// Extract `(session_id, tool_use_id)` from a raw PreToolUse JSON payload.
pub(super) fn extract_dedup_ids(raw: &Value) -> Option<(&str, &str)> {
    let session_id = raw
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let tool_use_id = raw
        .get("tool_use_id")
        .or_else(|| raw.get("toolUseId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some((session_id, tool_use_id))
}

/// Partition dedup keys by whether the invocation serves declared Tier B hooks,
/// so Claude Code's `CLUD_HOOK_DISPATCH=1` dual invocation (bare policy pass +
/// compiled `--event PreToolUse` pass) never collides on the same `tool_use_id`.
pub(super) fn scoped_tool_use_id(tool_use_id: &str, serves_declared: bool) -> String {
    let scope = if serves_declared {
        "declared"
    } else {
        "policy"
    };
    format!("{scope}:{tool_use_id}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::platform::fs::TemporaryDirectory;
    use serde_json::json;

    #[test]
    fn duplicate_tool_use_id_replays_cached_verdict_within_ttl() {
        let tmp = TemporaryDirectory::new().unwrap();
        assert_eq!(lookup_at(tmp.path(), "sess-1", "call-1", 1000), None);
        let verdict = CachedVerdict {
            exit_code: 0,
            stdout: None,
            raw_stdout: None,
            stderr: None,
        };
        record_at(tmp.path(), "sess-1", "call-1", &verdict, 1000);
        assert_eq!(
            lookup_at(tmp.path(), "sess-1", "call-1", 1005),
            Some(verdict)
        );
        // Expired entries are ignored.
        assert_eq!(
            lookup_at(tmp.path(), "sess-1", "call-1", 1000 + TTL_SECS + 1),
            None
        );
    }

    #[test]
    fn deny_verdict_is_replayed_with_reason() {
        let tmp = TemporaryDirectory::new().unwrap();
        let deny = CachedVerdict {
            exit_code: 2,
            stdout: Some(json!({"hookSpecificOutput": {"permissionDecision": "deny"}})),
            raw_stdout: None,
            stderr: Some("blocked".to_string()),
        };
        record_at(tmp.path(), "sess-1", "call-2", &deny, 2000);
        assert_eq!(lookup_at(tmp.path(), "sess-1", "call-2", 2001), Some(deny));
    }

    #[test]
    fn ledger_caps_entries_at_max_entries() {
        let tmp = TemporaryDirectory::new().unwrap();
        let allow = CachedVerdict {
            exit_code: 0,
            stdout: None,
            raw_stdout: None,
            stderr: None,
        };
        for i in 0..(MAX_ENTRIES + 10) {
            record_at(tmp.path(), "sess-cap", &format!("call-{i}"), &allow, 3000);
        }
        assert_eq!(lookup_at(tmp.path(), "sess-cap", "call-0", 3001), None);
        assert_eq!(
            lookup_at(
                tmp.path(),
                "sess-cap",
                &format!("call-{}", MAX_ENTRIES + 9),
                3001
            ),
            Some(allow)
        );
    }
}
