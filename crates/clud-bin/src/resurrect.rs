//! Token-addressed terminal session persistence for guaranteed restore (#3286).
//!
//! Binds an opaque per-terminal token (`--resurrect-token <TOKEN>` /
//! `CLUD_RESURRECT_TOKEN`) to the exact harness, provider, model, effort, safe
//! mode, working directory, and backend conversation/session ID in
//! `~/.clud/data.sqlite3` (`terminal_sessions` table).
//!
//! Writes and reads route through the always-on daemon's single-writer registry
//! worker (`daemon/gc_service.rs`) when available, falling back to a direct
//! SQLite WAL open (with `busy_timeout` + `BEGIN IMMEDIATE` jittered retry via
//! `crate::sqlite_open`) when `--no-daemon`, the daemon is unavailable, or
//! `CLUD_DATA_DB` overrides the DB path.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::args::{Args, Command, ResurrectSetHintArgs, ResurrectSubcommand};
use crate::backend::{Backend, HarnessSelection, ModelProvider, ResolvedLaunchTarget};
use crate::gc::{
    default_data_db_path, GcError, Registry, TerminalHint, TerminalSessionBinding, ENV_DATA_DB,
};
use crate::session_history::index::canonical_cwd;

/// Environment variable carrying the active terminal's resurrect token into
/// child agent processes and lifecycle hooks.
pub const ENV_RESURRECT_TOKEN: &str = "CLUD_RESURRECT_TOKEN";

/// Default retention window for `clud resurrect gc` and periodic daemon expiry.
pub const DEFAULT_GC_MAX_AGE_DAYS: u64 = 30;

/// Maximum time the direct SQLite WAL fallback waits on busy contention during
/// a multi-terminal restore storm (20+ panes).
const DIRECT_LOCK_TIMEOUT: Duration = Duration::from_secs(15);

/// Tight timeout for direct SQLite WAL fallback during hook observers so a hook
/// never stalls a running agent turn.
const HOOK_DIRECT_LOCK_TIMEOUT: Duration = Duration::from_millis(150);

/// Result of applying a `--resurrect-token` to launch [`Args`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedResurrect {
    pub token: String,
    pub restored_cwd: Option<PathBuf>,
    pub diagnostic: Option<String>,
    pub restored_conversation_id: Option<String>,
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn resolve_data_db_path(override_path: Option<&Path>) -> Result<PathBuf, GcError> {
    if let Some(path) = override_path {
        return Ok(path.to_path_buf());
    }
    match std::env::var_os(ENV_DATA_DB) {
        Some(v) => Ok(PathBuf::from(v)),
        None => default_data_db_path(),
    }
}

/// Run `op` against `data.sqlite3` via a bounded SQLite WAL open (`RUST-036`
/// `busy_timeout` + `BEGIN IMMEDIATE` jittered busy retry).
pub fn with_locked_registry<T>(
    db_path_override: Option<&Path>,
    op: impl FnOnce(&Registry) -> Result<T, GcError>,
) -> Result<T, GcError> {
    with_locked_registry_timeout(db_path_override, DIRECT_LOCK_TIMEOUT, op)
}

fn with_locked_registry_timeout<T>(
    db_path_override: Option<&Path>,
    timeout: Duration,
    op: impl FnOnce(&Registry) -> Result<T, GcError>,
) -> Result<T, GcError> {
    let db_path = resolve_data_db_path(db_path_override)?;
    let registry = Registry::open_at_with_timeout(&db_path, timeout)?;
    op(&registry)
}

fn should_use_daemon(no_daemon: bool) -> bool {
    !no_daemon && std::env::var_os(ENV_DATA_DB).is_none()
}

/// True only when a daemon IPC failure means no daemon is listening (so a
/// direct SQLite WAL fallback should run instead of surfacing a transient IPC
/// error).
fn is_daemon_unreachable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::AddrNotAvailable
    )
}

fn state_dir_for(explicit: Option<&Path>) -> Option<PathBuf> {
    explicit
        .map(Path::to_path_buf)
        .or_else(|| crate::daemon::default_state_dir().ok())
}

/// Upsert one terminal session binding (daemon first, direct SQLite WAL
/// fallback only when the daemon is unreachable).
pub fn upsert_binding(
    state_dir: Option<&Path>,
    no_daemon: bool,
    binding: &TerminalSessionBinding,
) -> Result<bool, GcError> {
    if should_use_daemon(no_daemon) {
        if let Some(dir) = state_dir_for(state_dir) {
            match crate::daemon::gc_client_upsert_terminal_session(&dir, binding) {
                Ok(inserted) => return Ok(inserted),
                Err(error) if is_daemon_unreachable(&error) => {}
                Err(error) => return Err(GcError::Io(error.to_string())),
            }
        }
    }
    with_locked_registry(None, |reg| reg.upsert_terminal_session(binding))
}

/// Live hook-time update of `token -> conversation_id`.
pub fn update_conversation(
    state_dir: Option<&Path>,
    no_daemon: bool,
    token: &str,
    conversation_id: &str,
    cwd: Option<&str>,
    harness: Option<&str>,
    title: Option<&str>,
) -> Result<bool, GcError> {
    update_conversation_with_timeouts(
        state_dir,
        no_daemon,
        token,
        conversation_id,
        cwd,
        harness,
        title,
        crate::daemon::RESURRECT_IPC_TIMEOUT,
        DIRECT_LOCK_TIMEOUT,
    )
}

#[allow(clippy::too_many_arguments)]
fn update_conversation_with_timeouts(
    state_dir: Option<&Path>,
    no_daemon: bool,
    token: &str,
    conversation_id: &str,
    cwd: Option<&str>,
    harness: Option<&str>,
    title: Option<&str>,
    ipc_timeout: Duration,
    lock_timeout: Duration,
) -> Result<bool, GcError> {
    let stamp = now_unix();
    if should_use_daemon(no_daemon) {
        if let Some(dir) = state_dir_for(state_dir) {
            match crate::daemon::gc_client_update_terminal_conversation(
                &dir,
                token,
                conversation_id,
                cwd,
                harness,
                title,
                Some(stamp),
                ipc_timeout,
            ) {
                Ok(inserted) => return Ok(inserted),
                Err(error) if is_daemon_unreachable(&error) => {}
                Err(error) => return Err(GcError::Io(error.to_string())),
            }
        }
    }
    with_locked_registry_timeout(None, lock_timeout, |reg| {
        reg.update_terminal_session_conversation(token, conversation_id, cwd, harness, title, stamp)
    })
}

/// Fetch one terminal session binding by `token`.
pub fn get_binding(
    state_dir: Option<&Path>,
    no_daemon: bool,
    token: &str,
) -> Result<Option<TerminalSessionBinding>, GcError> {
    if should_use_daemon(no_daemon) {
        if let Some(dir) = state_dir_for(state_dir) {
            match crate::daemon::gc_client_get_terminal_session(&dir, token) {
                Ok(binding) => return Ok(binding),
                Err(error) if is_daemon_unreachable(&error) => {}
                Err(error) => return Err(GcError::Io(error.to_string())),
            }
        }
    }
    with_locked_registry(None, |reg| reg.get_terminal_session(token))
}

/// List all stored terminal session bindings, newest first.
pub fn list_bindings(
    state_dir: Option<&Path>,
    no_daemon: bool,
) -> Result<Vec<TerminalSessionBinding>, GcError> {
    if should_use_daemon(no_daemon) {
        if let Some(dir) = state_dir_for(state_dir) {
            match crate::daemon::gc_client_list_terminal_sessions(&dir) {
                Ok(rows) => return Ok(rows),
                Err(error) if is_daemon_unreachable(&error) => {}
                Err(error) => return Err(GcError::Io(error.to_string())),
            }
        }
    }
    with_locked_registry(None, Registry::list_terminal_sessions)
}

/// Prune stored bindings older than `cutoff_unix`.
pub fn gc_bindings(
    state_dir: Option<&Path>,
    no_daemon: bool,
    cutoff_unix: i64,
) -> Result<usize, GcError> {
    if should_use_daemon(no_daemon) {
        if let Some(dir) = state_dir_for(state_dir) {
            match crate::daemon::gc_client_gc_terminal_sessions(&dir, cutoff_unix) {
                Ok(removed) => return Ok(removed),
                Err(error) if is_daemon_unreachable(&error) => {}
                Err(error) => return Err(GcError::Io(error.to_string())),
            }
        }
    }
    with_locked_registry(None, |reg| reg.gc_terminal_sessions(cutoff_unix))
}

/// Merge terminal/compositor placement hint fields onto an existing binding
/// (daemon first, direct SQLite WAL fallback when the daemon is unreachable).
pub fn update_hint(
    state_dir: Option<&Path>,
    no_daemon: bool,
    token: &str,
    hint: &TerminalHint,
) -> Result<bool, GcError> {
    let stamp = now_unix();
    if should_use_daemon(no_daemon) {
        if let Some(dir) = state_dir_for(state_dir) {
            match crate::daemon::gc_client_update_terminal_hint(&dir, token, hint, Some(stamp)) {
                Ok(updated) => return Ok(updated),
                Err(error) if is_daemon_unreachable(&error) => {}
                Err(error) => return Err(GcError::Io(error.to_string())),
            }
        }
    }
    with_locked_registry(None, |reg| {
        reg.update_terminal_session_hint(token, hint, stamp)
    })
}

/// Merge terminal/compositor placement hints for multiple tokens in a single
/// transaction (daemon first, direct SQLite WAL fallback when unreachable).
pub fn update_hints_batch(
    state_dir: Option<&Path>,
    no_daemon: bool,
    updates: &[(String, TerminalHint)],
) -> Result<usize, GcError> {
    let stamp = now_unix();
    if should_use_daemon(no_daemon) {
        if let Some(dir) = state_dir_for(state_dir) {
            match crate::daemon::gc_client_update_terminal_hints_batch(&dir, updates, Some(stamp)) {
                Ok(updated) => return Ok(updated),
                Err(error) if is_daemon_unreachable(&error) => {}
                Err(error) => return Err(GcError::Io(error.to_string())),
            }
        }
    }
    with_locked_registry(None, |reg| {
        reg.update_terminal_session_hints_batch(updates, stamp)
    })
}

fn trim_non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

pub(crate) fn terminal_hint_from_env_lookup(
    mut get: impl FnMut(&str) -> Option<String>,
) -> Option<TerminalHint> {
    let hint = TerminalHint {
        kitty_window_id: trim_non_empty(get("KITTY_WINDOW_ID")),
        kitty_pid: trim_non_empty(get("KITTY_PID")).and_then(|v| v.parse::<u32>().ok()),
        pane_tag: trim_non_empty(get("KITTY_RESURRECT_TAG")),
        desktop_id: trim_non_empty(get("CLUD_DESKTOP_ID")),
        desktop_name: trim_non_empty(get("CLUD_DESKTOP_NAME")),
        output_name: trim_non_empty(get("CLUD_OUTPUT_NAME")),
        os_window_id: trim_non_empty(get("CLUD_OS_WINDOW_ID")),
        workspace_group: trim_non_empty(get("CLUD_WORKSPACE_GROUP")),
    };
    (!hint.is_empty()).then_some(hint)
}

/// Read terminal & virtual desktop placement hints from the current environment
/// (Kitty + `CLUD_DESKTOP_*` / `CLUD_OUTPUT_NAME` / `CLUD_OS_WINDOW_ID` /
/// `CLUD_WORKSPACE_GROUP`).
#[must_use]
pub fn current_terminal_hint() -> Option<TerminalHint> {
    terminal_hint_from_env_lookup(non_empty_env)
}

/// True when `args` represents an interactive foreground agent launch that
/// should mint/export a resurrect token when none was passed explicitly.
fn should_auto_mint_token(args: &Args) -> bool {
    if args.dry_run || args.prompt.is_some() || args.message.is_some() {
        return false;
    }
    if !matches!(args.command, None | Some(Command::Run)) {
        return false;
    }
    // Avoid clobbering a parent clud session's token from a nested sub-launch
    // unless the caller explicitly passed `--resurrect-token`.
    if non_empty_env("IN_CLUD").is_some() {
        return false;
    }
    true
}

fn harness_name(backend: Backend) -> &'static str {
    match backend {
        Backend::Antigravity => "antigravity",
        Backend::Claude => "claude",
        Backend::Codex => "codex",
        Backend::DeepSeek => "deepseek",
        Backend::OpenCode => "opencode",
    }
}

fn parse_harness(name: &str) -> Option<HarnessSelection> {
    match name.trim().to_ascii_lowercase().as_str() {
        "antigravity" | "agy" => Some(HarnessSelection::Antigravity),
        "claude" => Some(HarnessSelection::Claude),
        "codex" => Some(HarnessSelection::Codex),
        "deepseek" | "dsh" => Some(HarnessSelection::DeepSeek),
        "opencode" => Some(HarnessSelection::OpenCode),
        _ => None,
    }
}

fn parse_provider(name: &str) -> Option<ModelProvider> {
    match name.trim().to_ascii_lowercase().as_str() {
        "claude" => Some(ModelProvider::Claude),
        "codex" => Some(ModelProvider::Codex),
        "deepseek" => Some(ModelProvider::DeepSeek),
        "kimi" => Some(ModelProvider::Kimi),
        "openrouter" => Some(ModelProvider::OpenRouter),
        _ => None,
    }
}

fn args_has_explicit_harness_or_provider(args: &Args) -> bool {
    args.antigravity
        || args.claude
        || args.codex
        || args.deepseek
        || args.kimi
        || args.openrouter
        || args.unified
        || args.provider.is_some()
        || args
            .harness
            .is_some_and(|harness| harness != HarnessSelection::Default)
        || args.mode.is_some()
}

/// Conservative check for whether a recorded backend conversation still exists
/// on disk. Returns `true` when the store directory cannot be inspected (so an
/// unrecognized install layout never drops a valid resume), and `false` only
/// when the harness's known store root exists and does not contain `conv_id`.
#[must_use]
pub fn default_conversation_exists(harness: &str, conv_id: &str, cwd: &Path) -> bool {
    let Some(home) = crate::home::user_home() else {
        return true;
    };
    conversation_exists_under_with_codex_home(
        &home,
        std::env::var_os("CODEX_HOME").as_deref(),
        harness,
        conv_id,
        cwd,
    )
}

fn explicit_harness_from_args(args: &Args) -> Option<HarnessSelection> {
    if args.antigravity {
        return Some(HarnessSelection::Antigravity);
    }
    if let Some(h) = args.harness {
        if h != HarnessSelection::Default {
            return Some(h);
        }
    }
    if args.claude
        || args.deepseek
        || args.kimi
        || args.openrouter
        || args.unified
        || args.mode.is_some()
    {
        return Some(HarnessSelection::Claude);
    }
    if args.codex {
        return Some(HarnessSelection::Codex);
    }
    if let Some(provider) = args.provider {
        return Some(HarnessSelection::for_backend(provider.native_harness()));
    }
    None
}

fn is_safe_conversation_id(conv_id: &str) -> bool {
    !conv_id.is_empty()
        && conv_id != "."
        && conv_id != ".."
        && !conv_id.contains('/')
        && !conv_id.contains('\\')
}

/// Bounded recursive check for Codex rollout files under `<codex_home>/sessions`.
/// Codex writes `<sessions>/YYYY/MM/DD/rollout-<ts>-<id>.jsonl` (or flat
/// `<id>.jsonl`). Returns `true` conservatively if the root directory itself
/// cannot be read.
fn codex_session_file_exists(dir: &Path, conv_id: &str, depth: usize) -> bool {
    const MAX_DEPTH: usize = 4;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return depth == 0;
    };
    let exact_name = format!("{conv_id}.jsonl");
    let suffix = format!("-{conv_id}.jsonl");
    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(name) = entry.file_name().to_str() {
            if (name == exact_name || name.ends_with(&suffix)) && path.is_file() {
                return true;
            }
        }
        if depth < MAX_DEPTH
            && path.is_dir()
            && codex_session_file_exists(&path, conv_id, depth + 1)
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
pub(crate) fn conversation_exists_under(
    home: &Path,
    harness: &str,
    conv_id: &str,
    cwd: &Path,
) -> bool {
    conversation_exists_under_with_codex_home(home, None, harness, conv_id, cwd)
}

pub(crate) fn conversation_exists_under_with_codex_home(
    home: &Path,
    codex_home_env: Option<&std::ffi::OsStr>,
    harness: &str,
    conv_id: &str,
    cwd: &Path,
) -> bool {
    if !is_safe_conversation_id(conv_id) {
        return false;
    }
    match harness.trim().to_ascii_lowercase().as_str() {
        "antigravity" | "agy" => {
            let brain = home.join(".gemini").join("antigravity-cli").join("brain");
            if !brain.is_dir() {
                return true;
            }
            brain.join(conv_id).is_dir()
        }
        "claude" => {
            // Check session-history index first if present, then Claude's project dirs.
            let claude_dir = crate::session_history::import::claude_config_dir(home);
            let projects = claude_dir.join("projects");
            if !projects.is_dir() {
                return true;
            }
            let target_file = format!("{conv_id}.jsonl");
            let Ok(entries) = std::fs::read_dir(&projects) else {
                return true;
            };
            let _ = cwd;
            for entry in entries.flatten() {
                if entry.path().join(&target_file).is_file() {
                    return true;
                }
            }
            false
        }
        "codex" => {
            let sessions = crate::home::codex_home_dir_with(home, codex_home_env).join("sessions");
            if !sessions.is_dir() {
                return true;
            }
            codex_session_file_exists(&sessions, conv_id, 0)
        }
        _ => true,
    }
}

/// Apply an existing [`TerminalSessionBinding`] onto `args` for a restore.
/// Pure and testable via `conversation_exists` injection.
pub fn apply_binding_to_args(
    args: &mut Args,
    binding: &TerminalSessionBinding,
    conversation_exists: impl Fn(&str, &str, &Path) -> bool,
) -> AppliedResurrect {
    let parsed_harness = parse_harness(&binding.harness);
    let caller_harness = explicit_harness_from_args(args);
    let harness_matches = caller_harness.is_none() || caller_harness == parsed_harness;

    if !args_has_explicit_harness_or_provider(args) {
        if let Some(harness) = parsed_harness {
            args.harness = Some(harness);
            if harness == HarnessSelection::Antigravity {
                args.antigravity = true;
            }
        }
        if parsed_harness != Some(HarnessSelection::Antigravity) {
            if let Some(provider_name) = binding.provider.as_deref() {
                if let Some(provider) = parse_provider(provider_name) {
                    args.provider = Some(provider);
                }
            }
        }
    }
    if harness_matches {
        if args.model.is_none() {
            args.model.clone_from(&binding.model);
        }
        if args.effort.is_none() {
            args.effort.clone_from(&binding.effort);
        }
    }
    if !args.safe && !args.unsafe_mode && binding.safe {
        args.safe = true;
    }

    // Restoring via token always supersedes ambiguous `-c` / `--last` flags.
    args.continue_session = false;
    args.last = false;
    args.continue_index = None;

    let cwd_path = Path::new(&binding.cwd);
    let restored_cwd =
        (!binding.cwd.is_empty() && cwd_path.is_dir()).then(|| PathBuf::from(&binding.cwd));

    let mut diagnostic = None;
    let mut restored_conversation_id = None;
    if harness_matches && args.resume.is_none() {
        if let Some(cid) = binding
            .conversation_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            if conversation_exists(&binding.harness, cid, cwd_path) {
                args.resume = Some(Some(cid.to_string()));
                restored_conversation_id = Some(cid.to_string());
            } else {
                args.resume = None;
                diagnostic = Some(format!(
                    "[clud] warning: saved conversation {cid} for resurrect token {} is no longer available; starting a fresh session under the same token",
                    binding.token
                ));
            }
        }
    }

    AppliedResurrect {
        token: binding.token.clone(),
        restored_cwd,
        diagnostic,
        restored_conversation_id,
    }
}

/// Export `CLUD_RESURRECT_TOKEN` into the process environment while `main` is
/// still single-threaded (before `init_foreground_process` spawns background
/// threads). Called once at startup so child processes and hooks inherit the
/// active token without post-thread env mutation.
pub fn export_early_token_env(args: &mut Args) {
    let explicit = match &args.command {
        Some(Command::Resurrect {
            subcommand: Some(ResurrectSubcommand::Restore { token }),
        }) => Some(token.as_str()),
        _ => args.resurrect_token.as_deref(),
    }
    .map(str::trim)
    .filter(|t| !t.is_empty())
    .map(str::to_string);

    let chosen = explicit.or_else(|| {
        should_auto_mint_token(args)
            .then(|| {
                non_empty_env(ENV_RESURRECT_TOKEN)
                    .or_else(|| crate::session_history::new_session_uuid().ok())
            })
            .flatten()
    });

    if let Some(token) = chosen {
        args.resurrect_token = Some(token.clone());
        // SAFETY: Called from `main::run` before `init_foreground_process`
        // spawns any background threads (alongside `UNSAFE_MODE_ENV` and
        // `worktree_consent::ALLOW_ENV`), so mutating process env is sound.
        unsafe {
            std::env::set_var(ENV_RESURRECT_TOKEN, &token);
        }
    }
}

/// Prepare `args` for tokened resurrect before `resolve_launch`.
///
/// - `clud resurrect restore <TOKEN>` is normalized into a foreground restore
///   launch (entering the stored `cwd` when it exists).
/// - `clud --resurrect-token <TOKEN>` looks up `<TOKEN>` in `data.sqlite3` and
///   applies its stored harness, provider, model, effort, safe mode, and exact
///   conversation ID.
pub fn prepare_launch_args(args: &mut Args) {
    let from_restore_subcommand = if let Some(Command::Resurrect {
        subcommand: Some(ResurrectSubcommand::Restore { token }),
    }) = &args.command
    {
        let token = token.clone();
        args.command = None;
        args.resurrect_token = Some(token);
        true
    } else {
        false
    };

    let Some(token) = args
        .resurrect_token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
    else {
        return;
    };

    match get_binding(args.daemon_state_dir.as_deref(), args.no_daemon, &token) {
        Ok(Some(binding)) => {
            let applied = apply_binding_to_args(args, &binding, default_conversation_exists);
            if let Some(msg) = applied.diagnostic {
                eprintln!("{msg}");
            }
            if from_restore_subcommand {
                if let Some(dir) = applied.restored_cwd {
                    if let Err(error) = std::env::set_current_dir(&dir) {
                        eprintln!(
                            "[clud] warning: could not enter stored cwd {}: {error}",
                            dir.display()
                        );
                    }
                }
            }
        }
        Ok(None) => {
            if from_restore_subcommand {
                eprintln!(
                    "[clud] note: no saved binding found for resurrect token {token}; starting a fresh session bound to it"
                );
            }
        }
        Err(error) => {
            eprintln!("[clud] warning: could not read resurrect binding {token}: {error}");
        }
    }
}

/// Active resurrect token for the current launch (`args.resurrect_token` or
/// `CLUD_RESURRECT_TOKEN` env var).
#[must_use]
pub fn active_token(args: &Args) -> Option<String> {
    args.resurrect_token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .or_else(|| non_empty_env(ENV_RESURRECT_TOKEN))
}

/// Inject `CLUD_RESURRECT_TOKEN` into a child environment vector, replacing
/// any existing entry so foreground, daemon, and terminal launches carry the
/// exact active token (#3301).
pub fn apply_token_env(env: &mut Vec<(String, String)>, token: Option<&str>) {
    let Some(token) = token.map(str::trim).filter(|t| !t.is_empty()) else {
        return;
    };
    env.retain(|(key, _)| !key.eq_ignore_ascii_case(ENV_RESURRECT_TOKEN));
    env.push((ENV_RESURRECT_TOKEN.to_string(), token.to_string()));
}

/// Record the launch binding in `data.sqlite3` right before spawning the backend
/// process so a crash or reboot immediately afterwards still knows the exact
/// harness, provider, model, cwd, and any already-selected conversation ID.
pub fn record_launch_binding(
    args: &Args,
    target: ResolvedLaunchTarget,
    cwd: &Path,
    conversation_id: Option<&str>,
    title: Option<&str>,
) {
    if args.dry_run {
        return;
    }
    let Some(token) = active_token(args) else {
        return;
    };
    let stamp = now_unix();
    let provider = (target.effective_harness != Backend::Antigravity)
        .then(|| target.model_provider.as_str().to_string());
    let binding = TerminalSessionBinding {
        token,
        harness: harness_name(target.effective_harness).to_string(),
        provider,
        model: args.model.clone(),
        effort: args.effort.clone(),
        safe: args.safe,
        cwd: canonical_cwd(cwd),
        conversation_id: conversation_id
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .or_else(|| {
                args.resume
                    .as_ref()
                    .and_then(|opt| opt.as_deref())
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
            }),
        title: title.map(str::to_string),
        terminal_hint: current_terminal_hint(),
        created_unix: stamp,
        updated_unix: stamp,
        last_pid: Some(std::process::id()),
    };
    let _ = upsert_binding(args.daemon_state_dir.as_deref(), args.no_daemon, &binding);
}

fn looks_like_codex_transcript_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("/.codex/")
        || lower.contains("\\.codex\\")
        || Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
}

/// Extract `(conversation_id, cwd, harness)` from a raw JSON hook payload
/// emitted by Antigravity, Claude, or Codex.
#[must_use]
pub fn extract_hook_binding(raw_json: &str) -> Option<(String, Option<String>, Option<String>)> {
    extract_hook_binding_with_env(raw_json, None)
}

/// Same as [`extract_hook_binding`], with an optional `CODEX_THREAD_ID`
/// fallback from the hook process environment (#3302).
#[must_use]
pub fn extract_hook_binding_with_env(
    raw_json: &str,
    codex_thread_env: Option<&str>,
) -> Option<(String, Option<String>, Option<String>)> {
    let value: Value = serde_json::from_str(raw_json).ok()?;
    let object = value.as_object()?;
    let codex_env_id = codex_thread_env.map(str::trim).filter(|id| !id.is_empty());
    let conversation_id = object
        .get("conversationId")
        .or_else(|| object.get("session_id"))
        .or_else(|| object.get("sessionId"))
        .or_else(|| object.get("thread_id"))
        .or_else(|| object.get("threadId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .or(codex_env_id)?
        .to_string();

    let cwd = object
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(|c| canonical_cwd(Path::new(c)))
        .or_else(|| {
            object
                .get("workspacePaths")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(|c| canonical_cwd(Path::new(c)))
        });

    let has_codex_turn_id = object
        .get("turn_id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.trim().is_empty());
    let has_codex_transcript = object
        .get("transcript_path")
        .and_then(Value::as_str)
        .is_some_and(looks_like_codex_transcript_path);

    let harness = if crate::antigravity_cli::hooks::is_antigravity_payload(&value)
        || object.contains_key("conversationId")
    {
        Some("antigravity".to_string())
    } else if object.contains_key("thread_id")
        || object.contains_key("threadId")
        || has_codex_turn_id
        || has_codex_transcript
        || codex_env_id == Some(conversation_id.as_str())
    {
        Some("codex".to_string())
    } else {
        None
    };

    Some((conversation_id, cwd, harness))
}

/// Best-effort hook observer called by `clud-cmd-scan` (`PreInvocation`,
/// `UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `Stop`). Never blocks or
/// fails the hook.
pub fn observe_hook(_event: &str, raw_json: &str) {
    let Some(token) = non_empty_env(ENV_RESURRECT_TOKEN) else {
        return;
    };
    let codex_thread = non_empty_env("CODEX_THREAD_ID");
    let Some((conversation_id, cwd, harness)) =
        extract_hook_binding_with_env(raw_json, codex_thread.as_deref())
    else {
        return;
    };
    let state_dir = non_empty_env(crate::daemon::ENV_STATE_DIR).map(PathBuf::from);
    let _ = update_conversation_with_timeouts(
        state_dir.as_deref(),
        false,
        &token,
        &conversation_id,
        cwd.as_deref(),
        harness.as_deref(),
        None,
        crate::daemon::RESURRECT_HOOK_IPC_TIMEOUT,
        HOOK_DIRECT_LOCK_TIMEOUT,
    );
}

/// Best-effort live observer for Codex `thread.started` / session identity
/// events emitted during runtime or daemon-managed turns (#3302).
pub fn observe_codex_thread(
    state_dir: Option<&Path>,
    token: Option<&str>,
    thread_id: &str,
    cwd: Option<&str>,
) {
    let Some(token) = token.map(str::trim).filter(|t| !t.is_empty()) else {
        return;
    };
    let thread_id = thread_id.trim();
    if thread_id.is_empty() {
        return;
    }
    let canonical = cwd
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(|c| canonical_cwd(Path::new(c)));
    let _ = update_conversation_with_timeouts(
        state_dir,
        false,
        token,
        thread_id,
        canonical.as_deref(),
        Some("codex"),
        None,
        crate::daemon::RESURRECT_HOOK_IPC_TIMEOUT,
        HOOK_DIRECT_LOCK_TIMEOUT,
    );
}

/// Best-effort hook observer called by `clud session-hook` (`SessionStart`,
/// `PostCompact`, `SessionEnd`) for Claude-harness sessions.
pub fn observe_session_hook(state_dir: &Path, cwd: &str, session_id: &str, title: Option<&str>) {
    let Some(token) = non_empty_env(ENV_RESURRECT_TOKEN) else {
        return;
    };
    if session_id.trim().is_empty() {
        return;
    }
    let canonical = canonical_cwd(Path::new(cwd));
    let _ = update_conversation_with_timeouts(
        Some(state_dir),
        false,
        &token,
        session_id,
        Some(&canonical),
        Some("claude"),
        title,
        crate::daemon::RESURRECT_HOOK_IPC_TIMEOUT,
        HOOK_DIRECT_LOCK_TIMEOUT,
    );
}

fn run_list(state_dir: Option<&Path>, no_daemon: bool, json: bool) -> i32 {
    let rows = match list_bindings(state_dir, no_daemon) {
        Ok(rows) => rows,
        Err(error) => {
            eprintln!("[clud] resurrect list failed: {error}");
            return 1;
        }
    };
    if json {
        match serde_json::to_string_pretty(&rows) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("[clud] json error: {error}");
                return 1;
            }
        }
        return 0;
    }
    if rows.is_empty() {
        println!("No terminal resurrect bindings recorded.");
        return 0;
    }
    for row in rows {
        let conv = row.conversation_id.as_deref().unwrap_or("-");
        println!("{}\t{}\t{}\t{}", row.token, row.harness, conv, row.cwd);
    }
    0
}

fn push_optional_field(lines: &mut Vec<String>, label: &str, value: Option<&str>) {
    if let Some(v) = value {
        lines.push(format!("{label:<16} {v}"));
    }
}

pub(crate) fn format_show_lines(binding: &TerminalSessionBinding) -> Vec<String> {
    let mut lines = vec![
        format!("token:           {}", binding.token),
        format!("harness:         {}", binding.harness),
        format!(
            "provider:        {}",
            binding.provider.as_deref().unwrap_or("-")
        ),
        format!(
            "model:           {}",
            binding.model.as_deref().unwrap_or("-")
        ),
        format!(
            "effort:          {}",
            binding.effort.as_deref().unwrap_or("-")
        ),
        format!("safe:            {}", binding.safe),
        format!("cwd:             {}", binding.cwd),
        format!(
            "conversation_id: {}",
            binding.conversation_id.as_deref().unwrap_or("-")
        ),
        format!(
            "title:           {}",
            binding.title.as_deref().unwrap_or("-")
        ),
        format!("updated_unix:    {}", binding.updated_unix),
    ];
    if let Some(hint) = binding.terminal_hint.as_ref().filter(|h| !h.is_empty()) {
        push_optional_field(&mut lines, "desktop_id:", hint.desktop_id.as_deref());
        push_optional_field(&mut lines, "desktop_name:", hint.desktop_name.as_deref());
        push_optional_field(&mut lines, "output_name:", hint.output_name.as_deref());
        push_optional_field(&mut lines, "os_window_id:", hint.os_window_id.as_deref());
        push_optional_field(
            &mut lines,
            "workspace_group:",
            hint.workspace_group.as_deref(),
        );
        push_optional_field(
            &mut lines,
            "kitty_window_id:",
            hint.kitty_window_id.as_deref(),
        );
        if let Some(pid) = hint.kitty_pid {
            lines.push(format!("kitty_pid:       {pid}"));
        }
        push_optional_field(&mut lines, "pane_tag:", hint.pane_tag.as_deref());
    }
    lines
}

fn run_show(state_dir: Option<&Path>, no_daemon: bool, token: &str, json: bool) -> i32 {
    let binding = match get_binding(state_dir, no_daemon, token) {
        Ok(Some(binding)) => binding,
        Ok(None) => {
            eprintln!("[clud] resurrect token not found: {token}");
            return 1;
        }
        Err(error) => {
            eprintln!("[clud] resurrect show failed: {error}");
            return 1;
        }
    };
    if json {
        match serde_json::to_string_pretty(&binding) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("[clud] json error: {error}");
                return 1;
            }
        }
        return 0;
    }
    for line in format_show_lines(&binding) {
        println!("{line}");
    }
    0
}

#[derive(Debug, Clone, Deserialize)]
struct BatchHintEntry {
    token: String,
    #[serde(default)]
    kitty_window_id: Option<String>,
    #[serde(default)]
    kitty_pid: Option<u32>,
    #[serde(default)]
    pane_tag: Option<String>,
    #[serde(default)]
    desktop_id: Option<String>,
    #[serde(default)]
    desktop_name: Option<String>,
    #[serde(default)]
    output_name: Option<String>,
    #[serde(default)]
    os_window_id: Option<String>,
    #[serde(default)]
    workspace_group: Option<String>,
}

#[derive(Debug, Serialize)]
struct SetHintSingleOutput<'a> {
    token: &'a str,
    updated: bool,
}

#[derive(Debug, Serialize)]
struct SetHintBatchOutput {
    updated: usize,
    requested: usize,
}

pub(crate) fn parse_batch_hint_json(raw: &str) -> Result<Vec<(String, TerminalHint)>, String> {
    let entries: Vec<BatchHintEntry> =
        serde_json::from_str(raw).map_err(|e| format!("invalid batch hint JSON: {e}"))?;
    let mut updates = Vec::with_capacity(entries.len());
    for entry in entries {
        let token = entry.token.trim().to_string();
        if token.is_empty() {
            continue;
        }
        let hint = TerminalHint {
            kitty_window_id: trim_non_empty(entry.kitty_window_id),
            kitty_pid: entry.kitty_pid,
            pane_tag: trim_non_empty(entry.pane_tag),
            desktop_id: trim_non_empty(entry.desktop_id),
            desktop_name: trim_non_empty(entry.desktop_name),
            output_name: trim_non_empty(entry.output_name),
            os_window_id: trim_non_empty(entry.os_window_id),
            workspace_group: trim_non_empty(entry.workspace_group),
        };
        if !hint.is_empty() {
            updates.push((token, hint));
        }
    }
    Ok(updates)
}

fn read_batch_hint_input(path: &Path) -> Result<String, String> {
    if path == Path::new("-") {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| format!("failed reading batch hint JSON from stdin: {e}"))?;
        Ok(buf)
    } else {
        std::fs::read_to_string(path).map_err(|e| format!("failed reading {}: {e}", path.display()))
    }
}

fn run_set_hint_batch(state_dir: Option<&Path>, no_daemon: bool, path: &Path, json: bool) -> i32 {
    let raw = match read_batch_hint_input(path) {
        Ok(raw) => raw,
        Err(msg) => {
            eprintln!("[clud] resurrect set-hint: {msg}");
            return 1;
        }
    };
    let updates = match parse_batch_hint_json(&raw) {
        Ok(updates) => updates,
        Err(msg) => {
            eprintln!("[clud] resurrect set-hint: {msg}");
            return 1;
        }
    };
    let requested = updates.len();
    let updated = match update_hints_batch(state_dir, no_daemon, &updates) {
        Ok(count) => count,
        Err(error) => {
            eprintln!("[clud] resurrect set-hint failed: {error}");
            return 1;
        }
    };
    if json {
        let out = SetHintBatchOutput { updated, requested };
        match serde_json::to_string_pretty(&out) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("[clud] json error: {error}");
                return 1;
            }
        }
    } else {
        println!("Updated terminal hints for {updated} of {requested} binding(s).");
    }
    0
}

fn run_set_hint(state_dir: Option<&Path>, no_daemon: bool, set_args: ResurrectSetHintArgs) -> i32 {
    if let Some(path) = set_args.batch_json.as_deref() {
        return run_set_hint_batch(state_dir, no_daemon, path, set_args.json);
    }
    let Some(token) = trim_non_empty(set_args.token) else {
        eprintln!("[clud] resurrect set-hint: token is required");
        return 1;
    };
    let hint = TerminalHint {
        kitty_window_id: trim_non_empty(set_args.kitty_window_id),
        kitty_pid: set_args.kitty_pid,
        pane_tag: trim_non_empty(set_args.pane_tag),
        desktop_id: trim_non_empty(set_args.desktop_id),
        desktop_name: trim_non_empty(set_args.desktop_name),
        output_name: trim_non_empty(set_args.output_name),
        os_window_id: trim_non_empty(set_args.os_window_id),
        workspace_group: trim_non_empty(set_args.workspace_group),
    };
    if hint.is_empty() {
        eprintln!("[clud] resurrect set-hint: at least one hint flag is required");
        return 1;
    }
    let updated = match update_hint(state_dir, no_daemon, &token, &hint) {
        Ok(updated) => updated,
        Err(error) => {
            eprintln!("[clud] resurrect set-hint failed: {error}");
            return 1;
        }
    };
    if !updated {
        eprintln!("[clud] resurrect token not found: {token}");
        return 1;
    }
    if set_args.json {
        let out = SetHintSingleOutput {
            token: &token,
            updated,
        };
        match serde_json::to_string_pretty(&out) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("[clud] json error: {error}");
                return 1;
            }
        }
    } else {
        println!("Updated terminal hint for {token}.");
    }
    0
}

fn run_gc(state_dir: Option<&Path>, no_daemon: bool, max_age_days: Option<u64>, json: bool) -> i32 {
    let days = max_age_days.unwrap_or(DEFAULT_GC_MAX_AGE_DAYS);
    let max_age_secs = i64::try_from(days)
        .unwrap_or(i64::MAX)
        .saturating_mul(86_400);
    let cutoff = now_unix().saturating_sub(max_age_secs);
    let removed = match gc_bindings(state_dir, no_daemon, cutoff) {
        Ok(n) => n,
        Err(error) => {
            eprintln!("[clud] resurrect gc failed: {error}");
            return 1;
        }
    };
    if json {
        println!(
            "{}",
            serde_json::json!({
                "removed": removed,
                "max_age_days": days,
                "cutoff_unix": cutoff,
            })
        );
    } else {
        println!("Pruned {removed} terminal resurrect binding(s) older than {days} day(s).");
    }
    0
}

/// Entry point for self-contained `clud resurrect` subcommands (`list`, `show`,
/// `gc`, and bare help). `clud resurrect restore <TOKEN>` is handled in
/// [`prepare_launch_args`] before backend launch resolution.
pub fn run(args: &Args, subcommand: Option<ResurrectSubcommand>) -> i32 {
    let state_dir = args.daemon_state_dir.as_deref();
    let no_daemon = args.no_daemon;
    match subcommand {
        None => {
            println!("Usage: clud resurrect <list|show|restore|set-hint|gc>");
            println!();
            println!("Subcommands:");
            println!(
                "  list [--json]                       List stored terminal resurrect bindings"
            );
            println!("  show <TOKEN> [--json]               Inspect one resurrect binding");
            println!("  restore <TOKEN>                     Restore the session bound to <TOKEN>");
            println!(
                "  set-hint <TOKEN|--batch-json PATH>  Update terminal/desktop placement hints"
            );
            println!(
                "  gc [--max-age-days <N>] [--json]    Prune bindings older than N days (default {DEFAULT_GC_MAX_AGE_DAYS})"
            );
            0
        }
        Some(ResurrectSubcommand::List { json }) => run_list(state_dir, no_daemon, json),
        Some(ResurrectSubcommand::Show { token, json }) => {
            run_show(state_dir, no_daemon, &token, json)
        }
        Some(ResurrectSubcommand::SetHint(set_args)) => {
            run_set_hint(state_dir, no_daemon, *set_args)
        }
        Some(ResurrectSubcommand::Gc { max_age_days, json }) => {
            run_gc(state_dir, no_daemon, max_age_days, json)
        }
        Some(ResurrectSubcommand::Restore { .. }) => 0,
    }
}

#[cfg(test)]
#[path = "resurrect_tests.rs"]
mod tests;
