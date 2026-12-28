//! Subprocess- and PTY-mode runners for a single [`LaunchPlan`].
//!
//! These were inlined in `main.rs` until the file crossed 1k LOC. They
//! contain the per-iteration loop, the stream-json fallback, the
//! Ctrl-C-aware child teardown, and the launch-mode-specific wiring for
//! the OLE drag-drop registration.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use crate::sync::{self, Deadline, Mutex};

use crate::backend::Backend;
use crate::clud_settings;
use crate::command;
use crate::console_setup::enable_console_vt_input;
use crate::cpu_banner;
use crate::launch_log;
use crate::loop_artifacts;
use crate::loop_check::{check_loop_markers_with_output, loop_unconverged_exit};
use crate::process_tree;
use crate::session;
use crate::stage_trace;
use crate::stream_json;
use crate::subprocess;
use crate::verbose_log;
use crate::voice;
use crate::wedge_watchdog;
use crate::win_creation_flags;

#[path = "runner_exit.rs"]
mod runner_exit;
#[path = "runner_terminal.rs"]
mod runner_terminal;
pub use runner_execution::run_plan_pty;

type ByteReceiver = mpsc::Receiver<Vec<u8>>;

/// Merge the drag-drop and console input channels for one PTY iteration.
/// The returned token owns the forwarding threads' input lifetime.
fn merge_extra_rx(
    a: Option<ByteReceiver>,
    b: Option<ByteReceiver>,
) -> (Option<ByteReceiver>, Option<Arc<()>>) {
    match (a, b) {
        (None, None) => (None, None),
        (Some(rx), None) | (None, Some(rx)) => (Some(rx), None),
        (Some(a), Some(b)) => {
            let (tx, rx) = mpsc::channel::<Vec<u8>>();
            let lifetime = Arc::new(());
            for input in [a, b] {
                let tx = tx.clone();
                let lifetime = Arc::downgrade(&lifetime);
                let _ = std::thread::Builder::new()
                    .name("clud-extra-rx-merge".into())
                    .spawn(move || {
                        while lifetime.strong_count() != 0 {
                            match sync::recv(&input, Deadline::after(Duration::from_millis(250))) {
                                Ok(chunk) => {
                                    if tx.send(chunk).is_err() {
                                        break;
                                    }
                                }
                                Err(mpsc::RecvTimeoutError::Timeout) => {}
                                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            }
                        }
                    });
            }
            (Some(rx), Some(lifetime))
        }
    }
}

const SHARED_RX_LEASE_POLL: Duration = Duration::from_millis(50);
const SHARED_RX_JOIN_BUDGET: Duration = Duration::from_millis(250);

struct LeasedInput {
    rx: ByteReceiver,
    pending: Option<Vec<u8>>,
}

type SharedRx = Arc<Mutex<LeasedInput>>;

fn shared_receiver(rx: ByteReceiver) -> SharedRx {
    Arc::new(Mutex::new(LeasedInput { rx, pending: None }))
}

/// Guard for one PTY iteration's lease on a shared receiver.
struct SharedRxLease {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for SharedRxLease {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            match sync::join(thread, Deadline::after(SHARED_RX_JOIN_BUDGET)) {
                Ok(()) | Err(sync::JoinError::TimedOut(_) | sync::JoinError::Panicked(_)) => {}
            }
        }
    }
}

/// Hand the process-wide drag-drop receiver to one PTY iteration (#1360).
fn lease_shared_rx(shared: &SharedRx) -> (ByteReceiver, SharedRxLease) {
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let shared = Arc::clone(shared);
    let thread = std::thread::Builder::new()
        .name("clud-dnd-lease".into())
        .spawn(move || {
            while !thread_stop.load(Ordering::Acquire) {
                let Ok(mut input) =
                    shared.lock_for(Deadline::after(SHARED_RX_LEASE_POLL), SHARED_RX_JOIN_BUDGET)
                else {
                    continue;
                };
                if thread_stop.load(Ordering::Acquire) {
                    break;
                }
                let received = match input.pending.take() {
                    Some(chunk) => Ok(chunk),
                    None => sync::recv(&input.rx, Deadline::after(SHARED_RX_LEASE_POLL)),
                };
                match received {
                    Ok(chunk) => {
                        if thread_stop.load(Ordering::Acquire) {
                            input.pending = Some(chunk);
                            break;
                        }
                        if let Err(error) = tx.send(chunk) {
                            input.pending = Some(error.0);
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
        .ok();
    (rx, SharedRxLease { stop, thread })
}

/// The two keys that force UTF-8 on any Python helper the agent shells
/// out to. Public so the daemon-side drift guard can assert against the
/// same list rather than restating it (#1209).
pub const WINDOWS_STDIO_KEYS: &[&str] = &["PYTHONIOENCODING", "PYTHONUTF8"];

/// Set only by a parsed `clud --unsafe` launch; helpers inherit it from the
/// session rather than interpreting a user's ambient environment themselves.
pub const UNSAFE_MODE_ENV: &str = "CLUD_UNSAFE_MODE";

/// Build the shell policy from the same mode that produced the launch argv.
pub(crate) fn apply_launch_env_policy(
    mut base: Vec<(String, String)>,
    unsafe_mode: bool,
) -> Vec<(String, String)> {
    base.retain(|(key, _)| !key.eq_ignore_ascii_case(UNSAFE_MODE_ENV));
    if unsafe_mode {
        base.push((UNSAFE_MODE_ENV.to_string(), "1".to_string()));
    }
    apply_child_env_policy(base)
}

pub fn unsafe_mode_enabled() -> bool {
    std::env::var(UNSAFE_MODE_ENV).ok().as_deref() == Some("1")
}

/// Every environment key the child-env policy owns, in one list.
///
/// The Windows stdio pair is included on **every** platform on purpose:
/// the daemon/runner drift guard compares the two builders key by key, so
/// a platform-neutral list lets it assert "both builders agree on this
/// key's value" (absent == absent off Windows, `1`/`utf-8` == `1`/`utf-8`
/// on Windows). `PATH` is deliberately absent — `activate_rm` prepends to
/// whatever the base carried rather than owning the value.
pub fn child_env_policy_keys() -> Vec<&'static str> {
    let mut keys = vec![
        "IN_CLUD",
        "CLUD_EXE",
        running_process::ORIGINATOR_ENV_VAR,
        running_process::DAEMON_MARKER_ENV_VAR,
        crate::process_scan::ORIGIN_START_ENV,
    ];
    keys.push(UNSAFE_MODE_ENV);
    keys.extend(crate::gc::session_tmp::OVERRIDDEN_KEYS.iter().copied());
    keys.push(crate::shell::completion_guard::SUPPRESS_KEY);
    keys.push(crate::shell::nounset::BASH_ENV_KEY);
    keys.push(crate::shell::nounset::PREV_KEY);
    keys.push(crate::shell::cmd_gate::GATE_KEY);
    keys.push(crate::rm_tool::ROOTS_ENV);
    keys.push("CLUD_SESSION_ID");
    keys.push(crate::shim_session::RM_SHIM_DIR_KEY);
    keys.push(crate::shim_session::GH_SHIM_TARGET_KEY);
    keys.push(crate::shim_registry::GHD_REAL_GH_KEY);
    keys.push(crate::shim_session::GH_SHIM_ACTIVE_KEY);
    keys.push(crate::shim_session::GH_SHIM_FAIL_FAST_KEY);
    keys.push(crate::shim_session::GH_READ_BROKER_KEY);
    keys.push(crate::shim_session::GIT_SHIM_TARGET_KEY);
    keys.push(crate::shim_registry::ABI_KEY);
    keys.push(crate::shim_session::GIT_TERMINAL_PROMPT_KEY);
    keys.push(crate::shim_session::GIT_ASKPASS_KEY);
    keys.push(crate::shim_session::SOLDR_PORCELAIN_KEY);
    keys.extend(WINDOWS_STDIO_KEYS.iter().copied());
    keys
}

/// Apply every child-env policy layer to `base`: inject tracking vars,
/// and — when `windows_stdio` is set — force UTF-8 for any Python helper
/// the agent shells out to (Codex / Claude tool scripts, MCP servers,
/// install probes …) so output doesn't mojibake against the user's OEM
/// codepage. Paired with the `chcp 65001` prefix in
/// `platform::subprocess::batch_shell_command` (issue #168). Node itself
/// respects the console codepage and needs no dedicated env var.
///
/// Then layers in, in order:
/// - Issue #509: points the backend agent's temp dir at ~/.clud/tmp so its
///   scatter of temp files lands where the daemon can reclaim them. Empty
///   when disabled (CLUD_SESSION_TMP=0) or the dir can't be created, in
///   which case the child keeps the OS temp dir.
/// - Issue #753: keeps Git-Bash completion functions out of the backend's
///   shell snapshot. Without this, every Bash tool call re-sources ~85
///   base64-decoded function definitions (~170 process spawns) before it
///   runs anything. See shell::completion_guard.
/// - Issue #1066: arms `set -u` in every non-interactive bash the backend
///   spawns, so an unset expansion aborts instead of silently becoming
///   empty. `push_or_replace` is what chains rather than duplicates: the
///   module has already stashed any inherited BASH_ENV under
///   CLUD_PREV_BASH_ENV, and the generated file sources it.
/// - Issue #1461: `CLUD_RM_ROOTS`, where `safe-rm` may delete: the launch
///   directory's git checkout and clud's
///   session temp dir. See rm_tool::session_roots_value.
/// - Finally, activates the `rm` shim session (`rm`, `safe-rm`).
///
/// This is now the ONE builder: [`child_env`] calls it with
/// `std::env::vars()`, and `apply_launch_env_policy` also calls it
/// with the daemon+client merged base — the merge #1209 introduced after
/// the Windows stdio pair had drifted into only one of the two builders.
pub fn apply_child_env_policy(base: Vec<(String, String)>) -> Vec<(String, String)> {
    apply_child_env_policy_with(base, crate::platform::host::WINDOWS)
}

/// Test seam — `windows_stdio` is `host::WINDOWS` in production. Passed in
/// rather than read so the Windows UTF-8 layer (the layer that actually
/// drifted) is assertable on a Linux CI lane.
pub fn apply_child_env_policy_with(
    base: Vec<(String, String)>,
    windows_stdio: bool,
) -> Vec<(String, String)> {
    apply_child_env_policy_with_nounset_opt_out(
        base,
        windows_stdio,
        crate::shell::nounset::is_opted_out(),
    )
}

/// Stamp this launcher's identity on a child env: `CLUD_EXE`, the
/// running-process originator, and the origin start time the census uses to
/// tell a live launcher from a recycled pid (#2903).
fn push_launcher_identity(env: &mut Vec<(String, String)>) {
    // Internal hooks and bundled instructions must use this executable, not
    // a second `clud` resolved from PATH (which may be a different uvx copy).
    // The caller strips any inherited value first so a nested launch cannot
    // keep its parent's executable when it is running a different version.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe) = exe.to_str() {
            env.push(("CLUD_EXE".to_string(), exe.to_string()));
        }
    }

    let originator_value = format!("CLUD:{}", std::process::id());
    env.push((
        running_process::ORIGINATOR_ENV_VAR.to_string(),
        originator_value,
    ));
    if let Some(origin_start) = crate::process_identity::origin_start(
        std::process::id(),
        crate::process_identity::self_start_time(),
    ) {
        env.push((
            crate::process_scan::ORIGIN_START_ENV.into(),
            origin_start.to_string(),
        ));
    }
}

/// Test seam for the nounset opt-out, which production obtains from the
/// process environment before the backend child is constructed.
fn apply_child_env_policy_with_nounset_opt_out(
    base: Vec<(String, String)>,
    windows_stdio: bool,
    nounset_opted_out: bool,
) -> Vec<(String, String)> {
    let originator_key = running_process::ORIGINATOR_ENV_VAR;

    let unsafe_mode = base
        .iter()
        .any(|(key, value)| key == UNSAFE_MODE_ENV && value == "1");

    // #3063: strip inherited `RUNNING_PROCESS_IS_DAEMON` so a daemon-spawned
    // `__worker` (whose parent `clud __daemon` carries the daemon marker) does
    // not stamp every ordinary agent subprocess as a declared daemon.
    let mut strip_keys: Vec<&str> = vec![
        "IN_CLUD",
        "CLUD_EXE",
        originator_key,
        running_process::DAEMON_MARKER_ENV_VAR,
        UNSAFE_MODE_ENV,
        crate::process_scan::ORIGIN_START_ENV,
    ];
    if windows_stdio {
        strip_keys.extend(WINDOWS_STDIO_KEYS.iter().copied());
    }

    let mut env: Vec<(String, String)> = base
        .into_iter()
        .filter(|(k, _)| {
            !strip_keys.iter().any(|strip| strip.eq_ignore_ascii_case(k))
                && !crate::soul::is_soul_strip_key(k)
        })
        .collect();

    env.push(("IN_CLUD".to_string(), "1".to_string()));
    if unsafe_mode {
        env.push((UNSAFE_MODE_ENV.to_string(), "1".to_string()));
    }
    // Codex does not provide Claude's session id. Mint one for each clud
    // launch so safe-mktemp and safe-rm share the creation ledger.
    let session = child_session_id(&env);
    push_or_replace(&mut env, "CLUD_SESSION_ID", &session);

    push_launcher_identity(&mut env);

    if windows_stdio {
        env.push(("PYTHONIOENCODING".to_string(), "utf-8".to_string()));
        env.push(("PYTHONUTF8".to_string(), "1".to_string()));
    }

    // Issue #509: point the backend agent's temp dir at ~/.clud/tmp so its
    // scatter of temp files lands where the daemon can reclaim them. Empty
    // when disabled (CLUD_SESSION_TMP=0) or the dir can't be created, in
    // which case the child keeps the OS temp dir.
    for (key, value) in crate::gc::session_tmp::env_overrides() {
        push_or_replace(&mut env, &key, &value);
    }
    // Issue #1485: the agent worktree root, a sibling of ~/.clud/tmp that
    // the mtime sweep never sees. Created idempotently; failure is harmless.
    let _ = crate::gc::worktree_root::ensure_worktree_root();

    // Issue #753: keep Git-Bash completion functions out of the backend's
    // shell snapshot. Without this, every Bash tool call re-sources ~85
    // base64-decoded function definitions (~170 process spawns) before it
    // runs anything. See shell::completion_guard.
    for (key, value) in crate::shell::completion_guard::env_overrides() {
        push_or_replace(&mut env, &key, &value);
    }

    // Issue #1066: arm `set -u` in every non-interactive bash the backend
    // spawns, so an unset expansion aborts instead of silently becoming empty.
    // `push_or_replace` is what chains rather than duplicates: the module has
    // already stashed any inherited BASH_ENV under CLUD_PREV_BASH_ENV, and the
    // generated file sources it. There is no daemon-side copy to keep in step
    // with any more; `daemon::io_helpers::child_env_from` calls this builder.
    // A nested clud process inherits its parent's generated BASH_ENV. The
    // explicit escape hatch must clear that inherited policy; otherwise Bash
    // still sources it even though this launch declined to install nounset.
    // Do not clear a user-owned BASH_ENV: it remains stock shell behavior.
    let nounset_opted_out = nounset_opted_out || unsafe_mode;
    let inherited_clud_nounset = nounset_opted_out
        && env
            .iter()
            .find(|(key, _)| key == crate::shell::nounset::BASH_ENV_KEY)
            .is_some_and(|(_, value)| crate::shell::nounset::is_clud_nounset_script(value));
    if inherited_clud_nounset {
        env.retain(|(key, _)| {
            key != crate::shell::nounset::BASH_ENV_KEY && key != crate::shell::nounset::PREV_KEY
        });
    }
    let nounset_overrides = (!nounset_opted_out)
        .then(crate::shell::nounset::env_overrides)
        .unwrap_or_default();
    for (key, value) in nounset_overrides {
        push_or_replace(&mut env, &key, &value);
    }

    // Issue #1067 step 3: opt-in (`CLUD_CMD_GATE_AUTO=1`) command gate, set
    // only when the wrapper resolves on this env's PATH. See shell::cmd_gate.
    if unsafe_mode {
        env.retain(|(key, _)| key != crate::shell::cmd_gate::GATE_KEY);
    } else {
        for (key, value) in crate::shell::cmd_gate::env_overrides(&env) {
            push_or_replace(&mut env, &key, &value);
        }
    }

    // Issue #1340: the session's deletion roots. The launch directory is the
    // base's `PWD` (the client's shell cwd on the daemon path, where this
    // process's own cwd is the daemon's), else this process's cwd. Always
    // replaced, so a nested launch gets its own checkout's roots.
    let launch_dir = env
        .iter()
        .find(|(key, _)| key == "PWD")
        .map(|(_, value)| std::path::PathBuf::from(value))
        .filter(|path| path.is_absolute() && path.is_dir())
        .or_else(|| std::env::current_dir().ok());
    match launch_dir.and_then(|dir| crate::rm_tool::session_roots_value(&dir)) {
        Some(roots) => push_or_replace(&mut env, crate::rm_tool::ROOTS_ENV, &roots),
        None => env.retain(|(key, _)| key != crate::rm_tool::ROOTS_ENV),
    }

    crate::shim_session::activate_rm(&mut env);
    if nounset_opted_out
        && env
            .iter()
            .any(|(key, _)| key == crate::shim_session::RM_SHIM_DIR_KEY)
    {
        let inherited = env
            .iter()
            .find(|(key, _)| key == crate::shell::nounset::BASH_ENV_KEY)
            .map(|(_, value)| value.clone());
        for (key, value) in crate::shell::nounset::rm_path_overrides(inherited) {
            push_or_replace(&mut env, &key, &value);
        }
    }
    env
}

fn child_session_id(env: &[(String, String)]) -> String {
    env.iter()
        .find(|(key, value)| key == "CLUD_SESSION_ID" && !value.is_empty())
        .map(|(_, value)| value.clone())
        .or_else(|| {
            env.iter()
                .find(|(key, value)| key == crate::grind_facts::SESSION_ENV && !value.is_empty())
                .map(|(_, value)| value.clone())
        })
        .unwrap_or_else(|| {
            use std::sync::atomic::{AtomicU64, Ordering};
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
        })
}

/// Build the child environment for a foreground launch: the parent env
/// plus every policy layer in [`apply_child_env_policy`].
pub fn child_env() -> Vec<(String, String)> {
    apply_child_env_policy(std::env::vars().collect())
}

/// Wrap [`child_env`] with the per-backend shell policy from
/// `~/.clud/settings.json`. When `shell.disable_powershell` resolves true for
/// `backend` (issue #447):
///
/// - Both backends get `CLUD_DISABLE_POWERSHELL=1` so skills / CLAUDE.md
///   content can branch on it.
/// - Claude additionally gets `CLAUDE_CODE_USE_POWERSHELL_TOOL=0` (the
///   undocumented env-var kill-switch extracted from the bundled binary's
///   error strings) plus `CLAUDE_CODE_GIT_BASH_PATH` pointing at the lazily
///   resolved vendored Git Bash (see [`crate::shell::git_bash_resolver`]).
///   The PowerShell-tool toggle is set even if the resolver fails so Claude
///   surfaces a hard error instead of silently falling back to PowerShell.
/// - Codex has no equivalent env-var override (openai/codex#16717 is
///   closed). The Codex side ships as a PreToolUse hook in a follow-up PR;
///   here we just hand it `CLUD_DISABLE_POWERSHELL=1` for advisory use.
///
/// `Backend::Claude` is the case that actually changes behavior today.
pub fn child_env_for_backend(backend: Backend, unsafe_mode: bool) -> Vec<(String, String)> {
    let home = crate::home::user_home();
    child_env_for_backend_at(backend, home.as_deref(), unsafe_mode)
}

/// Test seam — accepts the home dir explicitly so the policy can be exercised
/// against a temp directory without mutating the real `~/.clud/settings.json`.
pub fn child_env_for_backend_at(
    backend: Backend,
    home: Option<&Path>,
    unsafe_mode: bool,
) -> Vec<(String, String)> {
    let mut env = apply_launch_env_policy(std::env::vars().collect(), unsafe_mode);
    let Some(home) = home else {
        return env;
    };

    let disable = match clud_settings::load_shell_disable_powershell_for_backend_at(home, backend) {
        Ok(value) => value,
        Err(_) => return env,
    };
    if !disable {
        return env;
    }

    push_or_replace(&mut env, "CLUD_DISABLE_POWERSHELL", "1");

    if !matches!(backend, Backend::Claude) {
        return env;
    }

    // The PowerShell-tool toggle is set unconditionally — if the resolver
    // below fails, Claude will hard-fail visibly with "Git Bash was not
    // found and the PowerShell tool is disabled" rather than silently
    // resurrecting PowerShell.
    push_or_replace(&mut env, "CLAUDE_CODE_USE_POWERSHELL_TOOL", "0");

    match crate::shell::git_bash_resolver::resolve_or_fetch_git_bash(home) {
        Ok(path) => {
            push_or_replace(
                &mut env,
                "CLAUDE_CODE_GIT_BASH_PATH",
                &path.to_string_lossy(),
            );
        }
        Err(error) => {
            eprintln!(
                "[clud] shell.disable_powershell=true but vendored bash fetch failed: {error}. \
                 Set CLAUDE_CODE_GIT_BASH_PATH to a bash.exe already on disk to recover."
            );
        }
    }

    env
}

fn push_or_replace(env: &mut Vec<(String, String)>, key: &str, value: &str) {
    env.retain(|(k, _)| k != key);
    env.push((key.to_string(), value.to_string()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::platform::fs::TemporaryDirectory;

    #[test]
    fn headless_claude_print_subprocess_discards_statusfile_notice_sink_3395() {
        let dir = TemporaryDirectory::new().unwrap();
        let writer = std::sync::Arc::new(crate::toast::statusline::StatusStateWriter::new(
            crate::toast::statusline::state_path(dir.path(), 77),
        ));
        let mut plan = crate::foreground_runtime::tests::plan(
            crate::backend::ModelProvider::Claude,
            crate::backend::Backend::Claude,
        );
        plan.command = vec!["claude".into(), "-p".into(), "say hi".into()];
        plan.stream_json_progress = false;
        plan.prompt_summary = false;

        let toast_cfg = crate::toast::ToastLaunchCfg {
            enabled: true,
            claude_statusline: true,
        };
        let sink = subprocess_toast_surfaces(&plan, toast_cfg, Some(&writer), true, false, true)
            .notice_sink;
        assert!(
            sink.is_discard(),
            "plain headless `claude -p` must discard StatusFile so alerts fall back to stderr"
        );

        // Non-TTY interactive launch also discards StatusFile.
        plan.command = vec!["claude".into()];
        let non_tty =
            subprocess_toast_surfaces(&plan, toast_cfg, Some(&writer), true, false, false)
                .notice_sink;
        assert!(non_tty.is_discard());

        // Interactive TTY Claude launch with injected statusline keeps StatusFile.
        let interactive =
            subprocess_toast_surfaces(&plan, toast_cfg, Some(&writer), true, false, true)
                .notice_sink;
        assert!(!interactive.is_discard());
    }

    #[test]
    fn child_env_provides_stable_deletion_session_identity() {
        let with_claude = apply_child_env_policy_with_nounset_opt_out(
            vec![(
                crate::grind_facts::SESSION_ENV.into(),
                "claude-session".into(),
            )],
            false,
            true,
        );
        assert_eq!(
            value(&with_claude, "CLUD_SESSION_ID"),
            Some("claude-session")
        );

        let with_codex = apply_child_env_policy_with_nounset_opt_out(Vec::new(), false, true);
        let minted = value(&with_codex, "CLUD_SESSION_ID").unwrap().to_owned();
        assert!(minted.starts_with("clud-"));
        let nested = apply_child_env_policy_with_nounset_opt_out(with_codex, false, true);
        assert_eq!(value(&nested, "CLUD_SESSION_ID"), Some(minted.as_str()));
    }

    fn value<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter()
            .find(|(candidate, _)| candidate == key)
            .map(|(_, value)| value.as_str())
    }

    fn shared_channel() -> (std::sync::mpsc::Sender<Vec<u8>>, SharedRx) {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        (tx, shared_receiver(rx))
    }

    /// #1360: a drop in iteration N > 0 must reach that iteration's child.
    #[test]
    fn dnd_chunks_reach_every_iteration() {
        let timeout = std::time::Duration::from_secs(1);
        let (tx, shared) = shared_channel();

        // Iteration 0.
        let (_other_tx0, other_rx0) = std::sync::mpsc::channel::<Vec<u8>>();
        let (leased, lease) = lease_shared_rx(&shared);
        let (merged, _forwarders) = merge_extra_rx(Some(leased), Some(other_rx0));
        let merged = merged.expect("merged rx");
        tx.send(b"a".to_vec()).expect("send in iteration 0");
        assert_eq!(
            merged.recv_timeout(timeout).expect("iteration 0 chunk"),
            b"a"
        );
        drop(merged);
        drop(lease);

        // The shared receiver must survive iteration 0.
        tx.send(b"b".to_vec())
            .expect("receiver must stay alive after iteration 0 ends");

        // Iteration 1.
        let (_other_tx1, other_rx1) = std::sync::mpsc::channel::<Vec<u8>>();
        let (leased, lease) = lease_shared_rx(&shared);
        let (merged, _forwarders) = merge_extra_rx(Some(leased), Some(other_rx1));
        let merged = merged.expect("merged rx");
        assert_eq!(
            merged.recv_timeout(timeout).expect("iteration 1 chunk"),
            b"b"
        );
        drop(merged);
        drop(lease);
    }

    #[test]
    fn lease_drop_stops_forwarder() {
        let timeout = std::time::Duration::from_secs(1);
        let (tx, shared) = shared_channel();

        let (first_rx, first_lease) = lease_shared_rx(&shared);
        drop(first_lease);
        // Sent after the first lease is gone: a dead forwarder must not
        // swallow it.
        tx.send(b"late".to_vec()).expect("shared receiver alive");
        assert!(first_rx.recv_timeout(timeout / 10).is_err());

        let (second_rx, second_lease) = lease_shared_rx(&shared);
        assert_eq!(second_rx.recv_timeout(timeout).expect("chunk"), b"late");
        drop(second_lease);
    }

    #[test]
    fn child_env_sets_the_rm_roots_from_the_launch_checkout() {
        let repo = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let repo_path = std::fs::canonicalize(repo.path()).unwrap();
        std::fs::create_dir_all(repo_path.join(".git")).unwrap();
        std::fs::create_dir_all(repo_path.join("src")).unwrap();
        let pwd = repo_path.join("src").to_string_lossy().into_owned();
        let env = apply_child_env_policy_with_nounset_opt_out(
            vec![
                ("PWD".to_string(), pwd),
                (
                    crate::rm_tool::ROOTS_ENV.to_string(),
                    "/inherited".to_string(),
                ),
            ],
            false,
            false,
        );
        let values: Vec<&str> = env
            .iter()
            .filter(|(k, _)| k == crate::rm_tool::ROOTS_ENV)
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(values.len(), 1, "replaced, never duplicated");
        let roots: Vec<std::path::PathBuf> = std::env::split_paths(values[0]).collect();
        assert_eq!(
            roots[0], repo_path,
            "the checkout, not the subdir or the parent's value"
        );
    }

    #[test]
    fn child_env_pins_clud_exe_instead_of_inheriting_a_path_poison() {
        let env = apply_child_env_policy_with_nounset_opt_out(
            vec![("CLUD_EXE".to_string(), "poisoned-clud".to_string())],
            false,
            false,
        );
        let expected = std::env::current_exe().unwrap();
        assert_eq!(value(&env, "CLUD_EXE"), expected.to_str());
    }

    /// #1067 step 3 through the real builder and a real PATH lookup: opting
    /// in gates the session only once a `tap` executable is on its PATH.
    #[test]
    fn opted_in_session_is_gated_only_when_tap_is_on_path() {
        let bin = TemporaryDirectory::new().unwrap();
        let path = bin.path().to_str().unwrap().to_string();
        let base = |path: &str| {
            vec![
                ("CLUD_CMD_GATE_AUTO".to_string(), "1".to_string()),
                ("PATH".to_string(), path.to_string()),
            ]
        };
        let env = apply_child_env_policy_with_nounset_opt_out(base(&path), false, true);
        assert_eq!(value(&env, "CLUD_CMD_GATE"), None, "no tap, no gate");

        let tap = bin.path().join(if crate::platform::host::WINDOWS {
            "tap.exe"
        } else {
            "tap"
        });
        std::fs::write(&tap, b"#!/bin/sh\n").unwrap();
        crate::platform::runner::mark_executable_for_test(&tap);
        let env = apply_child_env_policy_with_nounset_opt_out(base(&path), false, true);
        assert_eq!(value(&env, "CLUD_CMD_GATE"), Some("enforce"));

        // Without the opt-in, a tap on PATH changes nothing.
        let env = apply_child_env_policy_with_nounset_opt_out(
            vec![("PATH".to_string(), path.clone())],
            false,
            true,
        );
        assert_eq!(value(&env, "CLUD_CMD_GATE"), None);
    }

    #[test]
    fn nounset_opt_out_strips_an_inherited_clud_shim_at_the_policy_boundary() {
        let tmp = TemporaryDirectory::new().unwrap();
        let inherited = crate::shell::nounset::env_overrides_at(tmp.path(), false, None)
            .into_iter()
            .find(|(key, _)| key == crate::shell::nounset::BASH_ENV_KEY)
            .map(|(_, value)| value)
            .expect("generated BASH_ENV");
        let env = apply_child_env_policy_with_nounset_opt_out(
            vec![
                (crate::shell::nounset::BASH_ENV_KEY.to_string(), inherited),
                (
                    crate::shell::nounset::PREV_KEY.to_string(),
                    "prior.sh".to_string(),
                ),
            ],
            false,
            true,
        );
        assert!(value(&env, crate::shell::nounset::BASH_ENV_KEY).is_none());
        assert!(value(&env, crate::shell::nounset::PREV_KEY).is_none());
    }

    #[test]
    fn nounset_opt_out_preserves_a_user_owned_bash_env() {
        let tmp = TemporaryDirectory::new().unwrap();
        let user_owned = tmp.path().join("user-bash-env.sh");
        std::fs::write(&user_owned, "# user-owned\necho custom\n").unwrap();
        let user_owned = user_owned.display().to_string();
        let env = apply_child_env_policy_with_nounset_opt_out(
            vec![(
                crate::shell::nounset::BASH_ENV_KEY.to_string(),
                user_owned.clone(),
            )],
            false,
            true,
        );
        assert_eq!(
            value(&env, crate::shell::nounset::BASH_ENV_KEY),
            Some(user_owned.as_str())
        );
    }
}

pub fn get_terminal_size() -> (u16, u16) {
    let probe = terminal_size::terminal_size().map(|(w, h)| (w.0, h.0));
    resolve_terminal_size(probe)
}

fn display_verbose_command(command: &[String]) -> String {
    let Some((program, args)) = command.split_first() else {
        return String::new();
    };
    let mut rendered = Vec::with_capacity(command.len());
    rendered.push(display_program_name(program));
    rendered.extend(args.iter().cloned());
    rendered.join(" ")
}

fn display_program_name(program: &str) -> String {
    let tail = program.rsplit(['\\', '/']).next().unwrap_or(program);
    if tail.is_empty() {
        program.to_string()
    } else {
        tail.to_string()
    }
}

/// Translate a `(cols, rows)` probe result into a `(rows, cols)` size to hand
/// to the PTY. `None` means no real terminal — return a safe fallback.
/// 200 cols is wide enough that typical codex/claude output doesn't wrap
/// awkwardly, but stays within the range real terminal emulators actually
/// exercise — passing 32767 to ConPTY pushes layout math into corners that
/// trigger cursor drift in ratatui/Ink-based TUIs (issue #31, T3).
pub fn resolve_terminal_size(probe: Option<(u16, u16)>) -> (u16, u16) {
    match probe {
        Some((cols, rows)) => (rows, cols),
        None => (24, 200),
    }
}

/// Translate the final loop exit code into a `(summary, error)` pair
/// for `LoopSession::on_loop_end`. The mapping mirrors
/// `check_loop_markers`/`loop_unconverged_exit`:
///   - 0 → DONE
///   - 2 → iteration cap exhausted
///   - 3 → BLOCKED marker
///   - 130 → interrupt (Ctrl-C)
///   - anything else → "exit code N" + same as the error string
pub fn summarize_loop_outcome(exit_code: i32) -> (&'static str, Option<String>) {
    match exit_code {
        0 => ("DONE", None),
        2 => (
            "iteration cap exhausted",
            Some("iteration cap exhausted".to_string()),
        ),
        3 => ("BLOCKED", Some("blocked by agent".to_string())),
        130 => ("interrupted", Some("Interrupted by user".to_string())),
        _ => ("exit", Some(format!("exit code {exit_code}"))),
    }
}

/// Resolve subprocess toast surfaces via the canonical toast surface resolver
/// (#3384, #3395): only Claude interactive TTY runs with a live injected
/// `statusLine` use `StatusFile`; headless `-p` / non-TTY / loop / non-Claude
/// runs return `Discard` so notices fall back to `eprint_diagnostic`.
fn subprocess_toast_surfaces(
    plan: &command::LaunchPlan,
    toast_cfg: crate::toast::ToastLaunchCfg,
    status_writer: Option<&std::sync::Arc<crate::toast::statusline::StatusStateWriter>>,
    statusline_injected: bool,
    has_loop_session: bool,
    interactive_tty: bool,
) -> crate::toast::launch::LaunchToastSurfaces {
    crate::toast::launch::resolve_toast_surfaces(&crate::toast::launch::SurfaceInputs {
        harness: plan.effective_harness(),
        launch_mode: crate::backend::LaunchMode::Subprocess,
        toast_cfg,
        detected_tier: crate::toast::tier::ToastTier::Off,
        sixel_header: false,
        alt_screen: false,
        statusline_injected,
        has_loop_console: has_loop_session,
        headless: plan.is_headless_print(),
        interactive_tty,
        hub: None,
        status_writer,
    })
}

struct SubprocessLaunchSetup {
    notice_sink: crate::toast::ToastSink,
    cpu_banner: cpu_banner::BannerWatcher,
    runtime: crate::foreground_runtime::ForegroundRuntime,
    _status_writer: Option<std::sync::Arc<crate::toast::statusline::StatusStateWriter>>,
}

fn prepare_subprocess_launch(
    plan: &command::LaunchPlan,
    has_loop_session: bool,
    cpu_banner_cfg: cpu_banner::CpuBannerCfg,
    toast_cfg: crate::toast::ToastLaunchCfg,
) -> Result<SubprocessLaunchSetup, i32> {
    // Issue #466: CPU-burn banner. Inert when cfg.enabled = false (no thread
    // spawned). Stopped explicitly in `finish_subprocess_launch` under a
    // `cpu_banner_stop` stage on the normal exit path; early returns rely on
    // `Drop`, which performs the same bounded stop (#1172).
    //
    // #1189 & #3395: subprocess mode cannot draw into the terminal the child
    // owns. Interactive Claude launches with an injected status line route
    // toasts to the status file via `resolve_toast_surfaces`; headless/other
    // launches discard toasts so bridge/watchdog alerts stay on stderr.
    let status_writer = crate::toast::launch::statusline_writer(plan, toast_cfg);
    let (runtime, statusline_injected) =
        match runner_execution::start_subprocess_runtime(plan, toast_cfg, status_writer.as_ref()) {
            Ok(started) => started,
            Err(error) => {
                crate::launch_log::record_failure_reason(format_args!(
                    "failed to start provider bridge: {error}"
                ));
                eprintln!("[clud] failed to start provider bridge: {error}");
                return Err(1);
            }
        };
    let surfaces = subprocess_toast_surfaces(
        plan,
        toast_cfg,
        status_writer.as_ref(),
        statusline_injected,
        has_loop_session,
        crate::session::terminals_are_interactive(),
    );
    crate::toast::launch::publish_demo_toast(&surfaces.banner_sink);
    let cpu_banner = cpu_banner::BannerWatcher::spawn(cpu_banner_cfg, surfaces.banner_sink.clone());
    let notice_sink = surfaces.notice_sink;
    runtime.set_toast_sink(notice_sink.clone());
    Ok(SubprocessLaunchSetup {
        notice_sink,
        cpu_banner,
        runtime,
        _status_writer: status_writer,
    })
}

struct SubprocessIterationEnv<'a> {
    plan: &'a command::LaunchPlan,
    runtime: &'a crate::foreground_runtime::ForegroundRuntime,
    job_tracker: Option<&'a crate::job_orphan_reaper::ForegroundJobTracker>,
    interrupted: &'a AtomicBool,
    verbose: bool,
    trace_enabled: bool,
    notice_sink: &'a crate::toast::ToastSink,
}

fn spawn_and_wait_subprocess_iteration(
    env: &SubprocessIterationEnv<'_>,
    iter_num: u32,
    verification_feedback: &runner_loop_verification::VerificationFeedback,
    loop_session: &mut Option<&mut loop_artifacts::LoopSession>,
    console: &mut Option<crate::loop_console::LoopConsole>,
) -> Result<(ProcessOutcome, String), i32> {
    use std::path::PathBuf;

    if console.is_none() {
        *console = match runner_execution::loop_console(
            loop_session.as_deref(),
            iter_num,
            env.plan.iterations,
        ) {
            Ok(console) => console,
            Err(error) => {
                eprintln!("[clud] loop dashboard: {error}");
                return Err(1);
            }
        };
    }
    let batch_wrapped = subprocess::argv_is_batch_wrapped(&env.plan.command);
    // Windows pipe-owning launches use `ManagedSubprocess`'s suspended spawn:
    // the child is assigned to its Job Object before it can run.
    // Console-attached launches and every non-Windows launch retain the
    // existing NativeProcess path and its Ctrl-C process-group behavior.
    let process = match env.runtime.spawn_subprocess(
        runner_loop_verification::worker_command(env.plan, verification_feedback.reason.as_deref()),
        env.plan.cwd.as_ref().map(PathBuf::from),
        env.plan.stream_json_progress || env.plan.prompt_summary || console.is_some(),
        win_creation_flags::user_facing_backend_creationflags(),
        console.is_some(),
    ) {
        Ok(process) => process,
        Err(e) => {
            drop(console.take());
            eprintln!("[clud] failed to execute {}: {}", env.plan.command[0], e);
            if env.verbose {
                verbose_log::log(format_args!("[clud] subprocess: start failed: {e}"));
            }
            if let Some(s) = loop_session.as_deref_mut() {
                s.on_iteration_end(iter_num, 1, Some(format!("failed to start: {e}")));
            }
            return Err(1);
        }
    };
    if env.verbose {
        verbose_log::log("[clud] subprocess: started");
    }
    if let (Some(pid), Some(tracker)) = (process.pid(), env.job_tracker) {
        tracker.register_backend(pid, env.plan.backend.executable_name());
    }
    // Issue #541: wedge watchdog. Fresh per iteration (new pid each time);
    // dropped at the end of this iteration, which joins its background thread
    // promptly (see `WedgeWatchdog::stop`).
    let _wedge_watchdog = wedge_watchdog::WedgeWatchdog::spawn_for_pid_with_toast(
        process.pid(),
        env.plan.backend.executable_name(),
        env.notice_sink.clone(),
    );

    // Captured headless output supports the completion-token fallback.
    let mut captured_output = String::new();
    // Trace both waiting and teardown: descendant-held pipes can wedge either
    // phase on Windows (#1168).
    let wait_started =
        stage_trace::begin(env.trace_enabled, stage_trace::Phase::Launch, "child_wait");
    let exit_code = runner_execution::wait_loop_child(
        &process,
        env.interrupted,
        &mut captured_output,
        batch_wrapped,
        iter_num,
        env.plan,
        console.as_mut(),
    );
    runner_execution::note_iteration_summary(console.as_mut(), &captured_output, iter_num);
    if !runner_execution::loop_continues(&exit_code, env.plan, iter_num, &captured_output) {
        drop(console.take());
    }
    stage_trace::done(
        env.trace_enabled,
        stage_trace::Phase::Launch,
        "child_wait",
        wait_started,
    );
    stage_trace::scoped(
        env.trace_enabled,
        stage_trace::Phase::Launch,
        "child_teardown",
        || {
            drop(_wedge_watchdog);
            if !env.notice_sink.is_discard() {
                env.notice_sink.publish(crate::toast::ToastEvent::Close {
                    key: wedge_watchdog::WEDGE_TOAST_KEY.to_string(),
                });
            }
            drop(process);
        },
    );
    Ok((exit_code, captured_output))
}

enum SubprocessIterationAction {
    Continue(i32),
    Restart,
    Return(i32),
}

fn handle_subprocess_outcome(
    exit_code: ProcessOutcome,
    plan: &command::LaunchPlan,
    runtime: &crate::foreground_runtime::ForegroundRuntime,
    iter_num: u32,
    verbose: bool,
    loop_session: &mut Option<&mut loop_artifacts::LoopSession>,
) -> SubprocessIterationAction {
    match exit_code {
        ProcessOutcome::Exited(code) => {
            if verbose {
                verbose_log::log(format_args!("[clud] subprocess: exited code {code}"));
            }
            if let Some(s) = loop_session.as_deref_mut() {
                s.on_iteration_end(iter_num, code, None);
            }
            if code != 0 && (plan.iterations > 1 || plan.loop_markers.is_some()) {
                eprintln!(
                    "[clud] iteration {} failed with exit code {}",
                    iter_num, code
                );
                note_silent_bridge(runtime, code);
                return SubprocessIterationAction::Return(code);
            }
            SubprocessIterationAction::Continue(code)
        }
        ProcessOutcome::Restart => {
            if let Some(s) = loop_session.as_deref_mut() {
                s.on_iteration_end(
                    iter_num,
                    130,
                    Some("Restarted with operator message".to_owned()),
                );
            }
            runner_execution::clear_restart_markers(plan);
            SubprocessIterationAction::Restart
        }
        ProcessOutcome::Interrupted => {
            if verbose {
                verbose_log::log("[clud] interrupted via Ctrl+C");
            }
            if let Some(s) = loop_session.as_deref_mut() {
                s.on_iteration_end(iter_num, 130, Some("Interrupted by user".to_string()));
            }
            SubprocessIterationAction::Return(130)
        }
        ProcessOutcome::Error => {
            if verbose {
                verbose_log::log("[clud] subprocess: runner error");
            }
            if let Some(s) = loop_session.as_deref_mut() {
                s.on_iteration_end(iter_num, 1, Some("runner error".to_string()));
            }
            SubprocessIterationAction::Return(1)
        }
    }
}

fn finish_subprocess_launch(
    runtime: crate::foreground_runtime::ForegroundRuntime,
    mut cpu_banner: cpu_banner::BannerWatcher,
    last_exit: i32,
    trace_enabled: bool,
) -> i32 {
    note_silent_bridge(&runtime, last_exit);
    stage_trace::scoped(
        trace_enabled,
        stage_trace::Phase::Launch,
        "runtime_drop",
        || drop(runtime),
    );
    // #1172: the #1168 trace isolated a Windows `clud -p` wedge to the window
    // after `runtime_drop`, where this was the only untraced step -- an
    // unbounded join on the banner thread. The stop is bounded now, and it
    // has a breadcrumb so the next stall names it or clears it.
    let outcome = stage_trace::scoped(
        trace_enabled,
        stage_trace::Phase::Launch,
        "cpu_banner_stop",
        || cpu_banner.stop(),
    );
    if outcome == cpu_banner::StopOutcome::Detached {
        stage_trace::trace(
            trace_enabled,
            "launch-stage note cpu_banner_stop detached the sampler thread mid-refresh",
        );
    }
    last_exit
}

pub fn run_plan_subprocess(
    plan: &command::LaunchPlan,
    job_tracker: Option<&crate::job_orphan_reaper::ForegroundJobTracker>,
    verbose: bool,
    interrupted: &AtomicBool,
    mut loop_session: Option<&mut loop_artifacts::LoopSession>,
    cpu_banner_cfg: cpu_banner::CpuBannerCfg,
    toast_cfg: crate::toast::ToastLaunchCfg,
) -> i32 {
    let setup =
        match prepare_subprocess_launch(plan, loop_session.is_some(), cpu_banner_cfg, toast_cfg) {
            Ok(setup) => setup,
            Err(code) => return code,
        };
    let mut last_exit = 0i32;
    let mut verification_feedback = runner_loop_verification::VerificationFeedback::default();
    let trace_enabled = stage_trace::stderr_enabled(verbose);
    let iter_env = SubprocessIterationEnv {
        plan,
        runtime: &setup.runtime,
        job_tracker,
        interrupted,
        verbose,
        trace_enabled,
        notice_sink: &setup.notice_sink,
    };

    let mut iteration = 0;
    // One dashboard for the whole loop: see `runner_execution::loop_continues`.
    let mut console: Option<crate::loop_console::LoopConsole> = None;
    while iteration < plan.iterations {
        // Re-check the interrupted flag at the top of every iteration. A
        // Ctrl+C that fires between the previous child's reap and our next
        // spawn would otherwise be silently swallowed and we'd cheerfully
        // launch another codex run. 130 is the conventional SIGINT exit
        // code and mirrors what `ProcessOutcome::Interrupted` produces.
        if interrupted.load(Ordering::SeqCst) {
            if verbose {
                verbose_log::log("[clud] interrupted via Ctrl+C");
            }
            return 130;
        }

        let iter_num = iteration + 1;
        if plan.iterations > 1 {
            let banner = format!("[clud] iteration {}/{}", iter_num, plan.iterations);
            match console.as_mut() {
                Some(ui) => {
                    ui.set_iteration(iter_num);
                    ui.line(&banner);
                }
                None => eprintln!("{banner}"),
            }
        }
        if let Some(s) = loop_session.as_deref_mut() {
            s.on_iteration_start(iter_num);
        }
        if verbose {
            verbose_log::log(format_args!(
                "[clud] exec (subprocess): {}",
                display_verbose_command(&plan.command)
            ));
        }

        let (exit_code, captured_output) = match spawn_and_wait_subprocess_iteration(
            &iter_env,
            iter_num,
            &verification_feedback,
            &mut loop_session,
            &mut console,
        ) {
            Ok(result) => result,
            Err(code) => return code,
        };
        match handle_subprocess_outcome(
            exit_code,
            plan,
            &setup.runtime,
            iter_num,
            verbose,
            &mut loop_session,
        ) {
            SubprocessIterationAction::Continue(code) => last_exit = code,
            SubprocessIterationAction::Restart => continue,
            SubprocessIterationAction::Return(code) => return code,
        }

        if let Some(code) = runner_execution::finish_subprocess_iteration(
            plan,
            &setup.runtime,
            &mut iteration,
            &captured_output,
            interrupted,
            &mut verification_feedback,
            &mut console,
        ) {
            return code;
        }
    }

    if let Some(code) = loop_unconverged_exit(plan) {
        return code;
    }

    finish_subprocess_launch(setup.runtime, setup.cpu_banner, last_exit, trace_enabled)
}

/// Classify a launch that is exiting non-zero having never asked the bridge for
/// a turn (#998). No-op otherwise, so a reason a nearer failure already raised
/// is never overwritten with silence -- the failures that call
/// `record_failure_reason` today all `return` before reaching these sites.
fn note_silent_bridge(runtime: &crate::foreground_runtime::ForegroundRuntime, exit_code: i32) {
    if let Some(reason) =
        launch_log::silent_bridge_reason(runtime.bridge_turn_requests(), exit_code)
    {
        launch_log::record_failure_reason(reason);
    }
}

/// Outcome of one subprocess-mode iteration. Threaded through both the
/// inherited-stdio path and the stream-json renderer path so the outer loop
/// in `run_plan_subprocess` can stay uniform.
enum ProcessOutcome {
    Exited(i32),
    Interrupted,
    Restart,
    Error,
}

/// Tear down a backend child that has not exited yet because the user
/// just hit Ctrl+C.
///
/// **Goal: sub-100ms return to shell.** The legacy path did a synchronous
/// `kill_tree` + bounded `process.wait(2s)`, which produced the user-
/// reported up-to-4s Ctrl+C lag (kill_tree's sysinfo refresh plus the
/// blocking wait; in the stream-JSON path the post-loop `process.wait(2s)`
/// could add a second 2s window). We now hand the root PID to the always-
/// on daemon over a fire-and-forget IPC, then return immediately and let
/// the kill-on-close Job Object (running-process-core 3.4+) TerminateProcess
/// the direct child as our process exits. `TerminateProcess` is synchronous
/// and silent — no signal, so cmd.exe never gets a chance to print
/// `Terminate batch job (Y/N)?`. If the daemon isn't available we fall
/// back to the old synchronous path (with the cooperative Ctrl+Break +
/// `kill_tree` + bounded wait) so `--no-daemon` users still get cleanup.
fn teardown_interrupted_child(process: &subprocess::ManagedSubprocess, batch_wrapped: bool) {
    if let Some(pid) = process.pid() {
        crate::ctrl_c_track::record_forensics(Some(pid));
        match crate::daemon::default_state_dir() {
            Ok(state_dir) => {
                if crate::daemon::try_handoff_kill_to_daemon(
                    &state_dir,
                    &[pid],
                    Some("ctrl_c_subprocess"),
                ) {
                    // The daemon will kill_tree on a background thread; our
                    // job is just to get out of the way so the user gets
                    // their shell back. The Job Object reaps the direct
                    // child via TerminateProcess as we exit.
                    crate::ctrl_c_track::record_handoff(true, Some("ctrl_c_subprocess"));
                    return;
                }
                crate::ctrl_c_track::record_handoff(false, Some("daemon_unreachable"));
            }
            Err(_) => {
                crate::ctrl_c_track::record_handoff(false, Some("no_state_dir"));
            }
        }
        // Daemon-less fallback: keep the legacy synchronous behavior so
        // `--no-daemon` invocations still leave the process tree clean.
        if process_tree::should_cooperative_break(batch_wrapped) {
            let _ = process_tree::try_break_group(pid);
        }
        if let Some(target) = crate::process_identity::ProcessIdentity::observe_killable(pid) {
            process_tree::kill_verified_tree(target);
        }
    } else {
        crate::ctrl_c_track::record_handoff(false, Some("no_child_pid"));
        crate::ctrl_c_track::record_forensics(None);
    }
    let _ = process.kill();
    // Daemon-less fallback only: bounded wait so the legacy path doesn't
    // race itself. Skipped when we successfully handed off above — that's
    // the whole point of the fast return.
    crate::subprocess::reap_managed_after_kill(
        process,
        std::time::Duration::from_secs(2),
        "runner teardown",
    );
}

/// Inherited-stdio path: poll the child until it exits, kill on Ctrl+C.
/// This is the original `run_plan_subprocess` body, extracted unchanged so
/// the stream-json path can sit alongside it without duplicating the
/// non-streaming control flow.
#[path = "runner_execution.rs"]
mod runner_execution;

#[path = "runner_loop_verification.rs"]
mod runner_loop_verification;
