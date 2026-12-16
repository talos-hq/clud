//! Execution of declared `.clud/hooks.json` hooks (zackees/clud#967 Phase 2).
//!
//! This is "Tier B" in #966's terms: the repo's own hooks, run by clud rather
//! than by the harness. The whole point of moving them here is the rooting
//! contract:
//!
//! - **cwd is the declaring repo's root**, always, whatever the session cwd is.
//! - **`CLUD_PROJECT_DIR` names that same root**, uniformly across frontends —
//!   `$CLAUDE_PROJECT_DIR` is Claude-only and points at the *session* root, so
//!   it cannot root a sub-repo's hook.
//!
//! Together those obsolete both the broken `git rev-parse
//! --show-superproject-working-tree || ...` prefix and the cwd-drift class of
//! failure it was trying to paper over.
//!
//! ## Exit-code contract
//!
//! Mirrors the harness's, because these are the same scripts users already
//! wrote for it:
//!
//! | child exit | meaning |
//! | --- | --- |
//! | 0 | fine, continue to the next hook |
//! | 2 | block: stop, and relay the child's own output as the reason |
//! | other | the hook itself is broken — warn, continue |
//! | timeout | warn, continue |
//!
//! The last two rows fail **open** deliberately. A guard that cannot run is a
//! bug in the guard; converting it into a wall that blocks every tool call is
//! how a session wedges, which is the exact outcome this whole feature exists
//! to prevent.

use std::path::{Path, PathBuf};
use std::time::Duration;

use running_process::{
    CommandSpec, NativeProcess, ProcessConfig, ProcessError, ReadStatus, StderrMode, StdinMode,
};

use crate::clud_hooks::HookEntry;

/// Env var naming the root a hook is rooted at. Uniform across frontends,
/// unlike `$CLAUDE_PROJECT_DIR`.
pub const CLUD_PROJECT_DIR_ENV: &str = "CLUD_PROJECT_DIR";

/// What running an event's hooks decided.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookRunOutcome {
    /// Set when a hook exited 2. Carries the child's own words.
    pub deny_reason: Option<String>,
    /// Raw stdout of the denying hook, when it emitted any — a hook may
    /// speak the harness's JSON protocol, which the caller should relay
    /// verbatim rather than re-wrap.
    pub deny_stdout: Option<String>,
    /// Diagnostics for the hook log; never fatal.
    pub log_messages: Vec<String>,
    /// One line per hook that failed without blocking (could not start,
    /// timed out, exited non-2), for the agent's context (#1739): the
    /// harness never shows it the stderr of a hook that let the call through.
    pub notices: Vec<String>,
}

/// Run every `entry` in order, rooted at `repo_root`, feeding each the hook
/// `payload` on stdin.
///
/// Stops at the first hook that blocks. `payload` is the raw JSON the harness
/// handed clud, forwarded unchanged so a hook sees exactly what it would have
/// seen had the harness invoked it directly.
pub fn run_hooks(entries: &[&HookEntry], repo_root: &Path, payload: &str) -> HookRunOutcome {
    let mut outcome = HookRunOutcome::default();
    for entry in entries {
        match run_one(entry, repo_root, payload) {
            Ok(result) => {
                outcome.log_messages.extend(result.log_messages);
                outcome.notices.extend(result.notice);
                if result.blocked {
                    outcome.deny_reason = Some(result.reason);
                    outcome.deny_stdout = result.stdout;
                    return outcome;
                }
            }
            Err(error) => {
                // Could not even start it. Same reasoning as a non-2 exit:
                // a broken guard must not become a wall.
                let message = format!(
                    "clud_hook_spawn_failed command={:?} error={error}",
                    entry.command
                );
                eprintln!(
                    "[clud] warning: hook {:?} could not run: {error}",
                    entry.command
                );
                outcome.log_messages.push(message);
                outcome.notices.push(failure_notice(
                    entry,
                    &format!("could not run ({error})"),
                    "",
                ));
            }
        }
    }
    outcome
}

struct OneResult {
    blocked: bool,
    reason: String,
    stdout: Option<String>,
    log_messages: Vec<String>,
    notice: Option<String>,
}

/// Whether writing the payload failed only because the hook had already gone.
///
/// Matched on `io::ErrorKind`, not on the rendered message: the text is a
/// platform string (`Broken pipe (os error 32)` on Linux, a different one on
/// Windows) and matching it would silently stop working on the platform where
/// it was never tested.
fn is_broken_pipe(error: &ProcessError) -> bool {
    matches!(error, ProcessError::Io(io) if io.kind() == std::io::ErrorKind::BrokenPipe)
}

fn run_one(entry: &HookEntry, repo_root: &Path, payload: &str) -> Result<OneResult, String> {
    let config = ProcessConfig {
        // A hook command is a *shell* command line — that is the shape both
        // frontends accept and the shape users have already written, quoting
        // and all. Wrapping it in an argv would hand the shell one opaque
        // argument with its quotes intact.
        command: CommandSpec::Shell(entry.command.clone()),
        cwd: Some(repo_root.to_path_buf()),
        env: Some(hook_env(repo_root)),
        capture: true,
        // Kept separate: stdout may carry the harness's JSON protocol, while
        // stderr is the human-facing reason. Merging them would corrupt both.
        stderr_mode: StderrMode::Pipe,
        creationflags: crate::win_creation_flags::invisible_helper_creationflags(),
        create_process_group: false,
        stdin_mode: StdinMode::Piped,
        nice: None,
        address_space_limit_bytes: None,
    };
    let process = NativeProcess::new(config);
    process
        .start()
        .map_err(|error| format!("failed to start: {error}"))?;

    // `write_stdin` closes the pipe afterwards, which is the EOF a hook
    // blocking in `json.load(sys.stdin)` is waiting for.
    if let Err(error) = process.write_stdin(payload.as_bytes()) {
        // A hook that exits without reading its input -- `exit 2`, or any
        // script that decides before reading -- leaves nothing on the other
        // end of the pipe, and the write fails with EPIPE. That is the hook
        // declining the payload, not a failure to run it: the process started,
        // it made a decision, and its exit code is that decision.
        //
        // Treating it as a run failure discarded that code. A hook whose
        // `exit 2` should have blocked was reported as "could not run"
        // whenever it exited before this write landed -- a race the hook
        // always wins when it never reads stdin at all, and one that showed up
        // as a test failing 2 of 6 local runs while passing in isolation.
        if !is_broken_pipe(&error) {
            return Err(format!("failed to write payload to stdin: {error}"));
        }
    }

    // One deadline covers draining and waiting, so a hung hook is killed
    // after `timeout_secs`, not twice that (#1908).
    let deadline = std::time::Instant::now() + Duration::from_secs(entry.timeout_secs);
    let mut stdout = String::new();
    let mut stderr = String::new();
    drain(&process, &mut stdout, &mut stderr, deadline);

    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    let exit_code = match process.wait(Some(remaining)) {
        Ok(code) => code,
        Err(error) => {
            let _ = process.kill();
            let what = format!("timed out after {}s", entry.timeout_secs);
            return Ok(OneResult {
                blocked: false,
                reason: String::new(),
                stdout: None,
                log_messages: vec![format!(
                    "clud_hook_timeout command={:?} after={}s error={error}",
                    entry.command, entry.timeout_secs
                )],
                notice: Some(failure_notice(entry, &what, &stderr)),
            });
        }
    };

    // Exit is not end of output: the last lines can reach the capture queue
    // after the exit code on a loaded machine, and `drain` stops at exit.
    // `wait` ran running-process's bounded capture drain, so the queues are
    // complete now (#2159).
    for line in process.drain_stream(running_process::StreamKind::Stdout) {
        stdout.push_str(&line_of(&line));
    }
    for line in process.drain_stream(running_process::StreamKind::Stderr) {
        stderr.push_str(&line_of(&line));
    }

    Ok(interpret_exit_status(entry, exit_code, stdout, stderr))
}

fn interpret_exit_status(
    entry: &HookEntry,
    exit_code: i32,
    stdout: String,
    stderr: String,
) -> OneResult {
    let mut log_messages = vec![format!(
        "clud_hook_ran command={:?} exit={exit_code}",
        entry.command
    )];
    if exit_code == 0 {
        if let Some(reason) = exit_zero_json_block_reason(&stdout) {
            log_messages.push(format!(
                "clud_hook_blocked_json command={:?}",
                entry.command
            ));
            return OneResult {
                blocked: true,
                reason,
                stdout: (!stdout.trim().is_empty()).then_some(stdout),
                log_messages,
                notice: None,
            };
        }
        return OneResult {
            blocked: false,
            reason: String::new(),
            stdout: None,
            log_messages,
            notice: None,
        };
    }
    if exit_code != BLOCKING_EXIT_CODE {
        // Same posture as the harness: only 2 blocks. Anything else is the
        // hook being broken, and is surfaced without stopping the call.
        eprintln!(
            "[clud] warning: hook {:?} exited {exit_code} (only exit 2 blocks); continuing.{}",
            entry.command,
            trailing_detail(&stderr)
        );
        return OneResult {
            blocked: false,
            reason: String::new(),
            stdout: None,
            log_messages,
            notice: Some(failure_notice(
                entry,
                &format!("exited {exit_code}"),
                &stderr,
            )),
        };
    }

    log_messages.push(format!("clud_hook_blocked command={:?}", entry.command));
    let reason = blocking_reason(entry, &stderr, &stdout);
    OneResult {
        blocked: true,
        reason,
        stdout: (!stdout.trim().is_empty()).then_some(stdout),
        log_messages,
        notice: None,
    }
}

/// The harness's blocking exit code.
const BLOCKING_EXIT_CODE: i32 = 2;

/// Detect structured exit-0 JSON block/deny responses from project hooks
/// (`{"decision": "block", "reason": "..."}` or
/// `{"hookSpecificOutput": {"permissionDecision": "deny", "permissionDecisionReason": "..."}}`).
fn exit_zero_json_block_reason(stdout: &str) -> Option<String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    if parsed
        .get("decision")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|decision| decision.eq_ignore_ascii_case("block"))
    {
        let reason = parsed
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or("blocked by project hook");
        return Some(reason.to_string());
    }
    let specific = parsed.get("hookSpecificOutput")?;
    if specific
        .get("permissionDecision")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|decision| decision.eq_ignore_ascii_case("deny"))
    {
        let reason = specific
            .get("permissionDecisionReason")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or("denied by project hook");
        return Some(reason.to_string());
    }
    None
}

fn blocking_reason(entry: &HookEntry, stderr: &str, stdout: &str) -> String {
    // A blocking hook's message is conventionally on stderr; fall back to
    // stdout, then to naming the command, so the model never gets a bare
    // "blocked" with nothing to act on.
    for candidate in [stderr, stdout] {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    format!(
        "Blocked by the project hook {:?} (declared in .clud/hooks.json), which exited {BLOCKING_EXIT_CODE} without explaining why.",
        entry.command
    )
}

/// Longest stderr line a notice quotes, so one runaway line cannot flood the
/// agent's context.
const NOTICE_LINE_CHARS: usize = 300;

/// The agent-facing line for a hook that failed without blocking (#1739).
///
/// Quotes the first and the last non-empty stderr lines: tools such as uv put
/// a generic headline first and the actual cause (`there is no version of
/// pkg==1.2.3`) last, and the harness's own rendering keeps only the first.
fn failure_notice(entry: &HookEntry, what: &str, stderr: &str) -> String {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let clip = |line: &str| line.chars().take(NOTICE_LINE_CHARS).collect::<String>();
    let detail = match lines.as_slice() {
        [] => String::new(),
        [only] => format!(": {}", clip(only)),
        [first, .., last] => format!(": {} ... {}", clip(first), clip(last)),
    };
    format!(
        "project hook {:?} {what} and did not block the call{detail}",
        entry.command
    )
}

fn trailing_detail(stderr: &str) -> String {
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        format!(" Output: {trimmed}")
    }
}

fn drain(
    process: &NativeProcess,
    stdout: &mut String,
    stderr: &mut String,
    deadline: std::time::Instant,
) {
    loop {
        match process.read_stream(
            running_process::StreamKind::Stdout,
            Some(Duration::from_millis(50)),
        ) {
            ReadStatus::Line(bytes) => stdout.push_str(&line_of(&bytes)),
            ReadStatus::Eof => break,
            ReadStatus::Timeout => {
                if process.returncode().is_some() || std::time::Instant::now() >= deadline {
                    break;
                }
            }
        }
    }
    loop {
        match process.read_stream(
            running_process::StreamKind::Stderr,
            Some(Duration::from_millis(50)),
        ) {
            ReadStatus::Line(bytes) => stderr.push_str(&line_of(&bytes)),
            ReadStatus::Eof => break,
            ReadStatus::Timeout => {
                if process.returncode().is_some() || std::time::Instant::now() >= deadline {
                    break;
                }
            }
        }
    }
}

fn line_of(raw: &[u8]) -> String {
    let mut line = String::from_utf8_lossy(raw).into_owned();
    line.push('\n');
    line
}

/// The child's environment: the current one **plus** `CLUD_PROJECT_DIR`.
///
/// `ProcessConfig.env` replaces rather than overlays, so this has to start
/// from the real environment — handing a hook an env with no `PATH` would
/// break every one of them.
fn hook_env(repo_root: &Path) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(key, _)| !key.eq_ignore_ascii_case(CLUD_PROJECT_DIR_ENV))
        .collect();
    env.push((
        CLUD_PROJECT_DIR_ENV.to_string(),
        repo_root.to_string_lossy().into_owned(),
    ));
    env
}

/// Resolve the root a declared hook should run at.
///
/// Prefers the harness's own answer when it exports one — `CLAUDE_PROJECT_DIR`
/// is the session root and is immune to cwd drift — and otherwise walks up
/// from `start`. Phase 3 replaces this with the typed root registry, where the
/// answer depends on which repo owns the touched path.
#[must_use]
pub fn resolve_root(start: &Path) -> Option<PathBuf> {
    if let Some(root) = std::env::var_os("CLAUDE_PROJECT_DIR") {
        let root = PathBuf::from(root);
        if root.is_dir() {
            return Some(root);
        }
    }
    crate::block_bad_cmd::nearest_repo_root_public(start)
}

#[cfg(test)]
#[path = "clud_hooks_run_tests.rs"]
mod clud_hooks_run_tests;
