use std::path::{Path, PathBuf};

use crate::args::Args;

use super::types::ENV_STATE_DIR;

/// Per-user daemon state dir, used by everything in this module that
/// needs to find the daemon (the args-aware `state_dir` wrapper above,
/// `client::ensure_daemon`, the `clud gc` CLI client).
///
/// Resolution order: `CLUD_DAEMON_STATE_DIR` env var → `~/.clud/state`.
/// Issue #135: pre-merge, the standalone gc_daemon used `~/.clud/state`
/// and the session daemon used `$TMP/clud-daemon`. The merged daemon
/// adopts the persistent location so the registry, info file, lock,
/// and logs all share one directory across reboots.
pub fn default_state_dir() -> std::io::Result<PathBuf> {
    if let Ok(path) = std::env::var(ENV_STATE_DIR) {
        return Ok(PathBuf::from(path));
    }
    let home = crate::home::user_home()
        .ok_or_else(|| std::io::Error::other("no home directory; cannot resolve clud state dir"))?;
    Ok(home.join(".clud").join("state"))
}

/// Per-user quarantine root for `clud trash`.
///
/// Lives next to `data.redb` at `~/.clud/trash/` so the always-on daemon
/// can reap entries across all repos and shells.
pub fn default_trash_dir() -> std::io::Result<PathBuf> {
    let home = crate::home::user_home()
        .ok_or_else(|| std::io::Error::other("no home directory; cannot resolve clud trash dir"))?;
    Ok(home.join(".clud").join("trash"))
}

pub(crate) fn state_dir(args: &Args) -> PathBuf {
    if let Some(path) = &args.daemon_state_dir {
        return path.clone();
    }
    default_state_dir().unwrap_or_else(|_| std::env::temp_dir().join("clud-daemon"))
}

pub(super) fn daemon_info_path(state_dir: &Path) -> PathBuf {
    state_dir.join("daemon.json")
}

/// fs4 advisory bringup lock (issue #138). Serializes concurrent
/// `ensure_daemon` callers so two `clud` startups don't both spawn the
/// daemon.
pub(super) fn daemon_lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join("daemon.lock")
}

pub(super) fn sessions_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("sessions")
}

/// Durable, API-managed logical sessions. This deliberately differs from
/// `sessions_dir`: entries there are snapshots of one worker process, whereas
/// these records survive multiple provider-turn generations.
pub(super) fn api_sessions_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("api-sessions")
}

pub(super) fn api_session_path(state_dir: &Path, session_id: &str) -> PathBuf {
    api_sessions_dir(state_dir).join(format!("{session_id}.json"))
}

pub(super) fn api_session_lock_path(state_dir: &Path, session_id: &str) -> PathBuf {
    api_sessions_dir(state_dir).join(format!("{session_id}.lock"))
}

pub(super) fn api_sessions_create_lock_path(state_dir: &Path) -> PathBuf {
    api_sessions_dir(state_dir).join("create.lock")
}

pub(super) fn api_turn_logs_dir(state_dir: &Path, session_id: &str) -> PathBuf {
    state_dir.join("logs").join("api").join(session_id)
}

pub(super) fn api_turn_log_path(state_dir: &Path, session_id: &str, generation: u64) -> PathBuf {
    api_turn_logs_dir(state_dir, session_id).join(format!("{generation}.jsonl"))
}

pub(super) fn specs_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("specs")
}

pub(super) fn session_snapshot_path(state_dir: &Path, session_id: &str) -> PathBuf {
    sessions_dir(state_dir).join(format!("{session_id}.json"))
}

pub(super) fn logs_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("logs")
}

pub(super) fn daemon_events_path(state_dir: &Path) -> PathBuf {
    state_dir.join("daemon-events.jsonl")
}

pub(super) fn session_log_path(state_dir: &Path, session_id: &str) -> PathBuf {
    logs_dir(state_dir).join(format!("{session_id}.log"))
}

pub(super) fn spec_path(state_dir: &Path, session_id: &str) -> PathBuf {
    specs_dir(state_dir).join(format!("{session_id}.json"))
}
