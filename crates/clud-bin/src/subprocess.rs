//! Subprocess launch helpers.
//!
//! On Windows, Rust's `std::process::Command` cannot directly spawn `.cmd` /
//! `.bat` files. Since Rust 1.77 (BatBadBat / CVE-2024-24576) the standard
//! library refuses any batch invocation whose arguments don't round-trip
//! losslessly through cmd.exe's idiosyncratic command-line parser; the visible
//! failure mode is `failed to spawn process: batch file arguments are
//! invalid`. That hits `clud --codex` because npm installs Codex as a `.cmd`
//! shim at `C:\Users\<user>\AppData\Roaming\npm\codex.cmd` (see issue #59).
//!
//! The fix is to rewrite the launch as `cmd.exe /D /S /C "<bat-path>" <args>`
//! so Windows is launching cmd.exe (a real `.exe`) and the batch invocation
//! lives inside a shell command line where we control the quoting.
//! `running-process-core` already provides exactly that wrapper via
//! `CommandSpec::Shell`, which builds `cmd /D /S /C "<command>"` using
//! `raw_arg` and therefore preserves our quoting verbatim.
//!
//! This module is the single place that decides whether a given backend argv
//! needs the Windows batch rewrite. POSIX has no `.cmd` / `.bat` concept;
//! every code path stays argv-based there.

use std::io::IsTerminal;
use std::path::PathBuf;
use std::time::Duration;

use running_process::{
    CommandSpec, NativeProcess, ProcessConfig, ReadStatus, StderrMode, StdinMode, StreamKind,
};

use crate::platform::host;
use crate::platform::subprocess::{self as imp, SuspendedSubprocess};

/// A backend child whose Windows pipe-owning launches use the race-free
/// contained-spawn API.
///
/// `NativeProcess` creates a running child and only then assigns its Job
/// Object. A very short-lived `cmd.exe` can spawn a descendant and exit in
/// that gap, leaving the descendant outside the Job with inherited capture
/// handles. `running_process::spawn` creates the child suspended, assigns the
/// Job, and only then resumes it. We use that path exactly when pipes are
/// load-bearing: clud is capturing internally, or either of its own output
/// streams is a non-terminal (pytest/CI/supervisor capture). Console-attached launches
/// keep `NativeProcess`, preserving their console process-group and Ctrl-C
/// behavior; a terminal handle has no EOF reader for a descendant to strand.
pub struct ManagedSubprocess(ManagedSubprocessInner);

enum ManagedSubprocessInner {
    // Boxed: `NativeProcess` grew to ~350 bytes in running-process 4.9.0, and
    // an unboxed variant here trips `clippy::large_enum_variant` against the
    // much smaller `Suspended` variant. The box keeps the enum small; match
    // arms auto-deref through it unchanged.
    Native(Box<NativeProcess>),
    Suspended(SuspendedSubprocess),
}

impl ManagedSubprocess {
    pub fn start(
        argv: Vec<String>,
        cwd: Option<PathBuf>,
        env: Vec<(String, String)>,
        capture: bool,
        creationflags: Option<u32>,
    ) -> Result<Self, String> {
        Self::start_with_env(argv, cwd, Some(env), capture, creationflags, true)
    }

    /// Headless child whose terminal input is owned by the loop dashboard.
    pub fn start_without_stdin(
        argv: Vec<String>,
        cwd: Option<PathBuf>,
        env: Vec<(String, String)>,
        capture: bool,
        creationflags: Option<u32>,
    ) -> Result<Self, String> {
        Self::start_with_env(argv, cwd, Some(env), capture, creationflags, false)
    }

    pub fn start_inheriting_env(
        argv: Vec<String>,
        cwd: Option<PathBuf>,
        capture: bool,
        creationflags: Option<u32>,
    ) -> Result<Self, String> {
        Self::start_with_env(argv, cwd, None, capture, creationflags, false)
    }

    fn start_with_env(
        argv: Vec<String>,
        cwd: Option<PathBuf>,
        env: Option<Vec<(String, String)>>,
        capture: bool,
        creationflags: Option<u32>,
        inherit_stdin: bool,
    ) -> Result<Self, String> {
        if use_suspended_spawn(
            capture,
            std::io::stdout().is_terminal(),
            std::io::stderr().is_terminal(),
        ) {
            return SuspendedSubprocess::spawn(argv, cwd, env, capture, inherit_stdin)
                .map(ManagedSubprocessInner::Suspended)
                .map(Self)
                .map_err(|error| error.to_string());
        }

        let process = NativeProcess::new(ProcessConfig {
            command: command_spec_for_subprocess(argv),
            cwd,
            env,
            capture,
            stderr_mode: StderrMode::Stdout,
            creationflags,
            create_process_group: false,
            stdin_mode: if inherit_stdin {
                StdinMode::Inherit
            } else {
                StdinMode::Null
            },
            nice: None,
            address_space_limit_bytes: None,
        });
        process.start().map_err(|error| error.to_string())?;
        Ok(Self(ManagedSubprocessInner::Native(Box::new(process))))
    }

    pub fn pid(&self) -> Option<u32> {
        match &self.0 {
            ManagedSubprocessInner::Native(process) => process.pid(),
            ManagedSubprocessInner::Suspended(process) => Some(process.pid()),
        }
    }

    pub fn poll(&self) -> Result<Option<i32>, String> {
        match &self.0 {
            ManagedSubprocessInner::Native(process) => {
                process.poll().map_err(|error| error.to_string())
            }
            ManagedSubprocessInner::Suspended(process) => {
                process.poll().map_err(|error| error.to_string())
            }
        }
    }

    pub fn wait(&self, timeout: Option<Duration>) -> Result<i32, String> {
        match &self.0 {
            ManagedSubprocessInner::Native(process) => match timeout {
                Some(timeout) => process.wait(Some(timeout)),
                None => wait_for_subprocess_exit(process, Duration::from_secs(5)),
            }
            .map_err(|error| error.to_string()),
            ManagedSubprocessInner::Suspended(process) => {
                process.wait(timeout).map_err(|error| error.to_string())
            }
        }
    }

    pub fn kill(&self) -> Result<(), String> {
        match &self.0 {
            ManagedSubprocessInner::Native(process) => {
                process.kill().map_err(|error| error.to_string())
            }
            ManagedSubprocessInner::Suspended(process) => {
                process.kill().map_err(|error| error.to_string())
            }
        }
    }

    pub fn returncode(&self) -> Option<i32> {
        match &self.0 {
            ManagedSubprocessInner::Native(process) => process.returncode(),
            ManagedSubprocessInner::Suspended(process) => process.poll().ok().flatten(),
        }
    }

    pub fn read_stdout(&self, timeout: Option<Duration>) -> ReadStatus<Vec<u8>> {
        match &self.0 {
            ManagedSubprocessInner::Native(process) => {
                process.read_stream(StreamKind::Stdout, timeout)
            }
            ManagedSubprocessInner::Suspended(process) => process.read_stdout(timeout),
        }
    }
}

fn use_suspended_spawn(capture: bool, stdout_terminal: bool, stderr_terminal: bool) -> bool {
    host::WINDOWS && (capture || !stdout_terminal || !stderr_terminal)
}

/// Translate an argv-style launch into the most compatible `CommandSpec` for
/// the current platform.
///
/// On Windows, when `argv[0]` is a `.cmd` / `.bat` script we route through
/// `cmd.exe` (see module docs) by emitting [`CommandSpec::Shell`]. Native
/// executables and every POSIX target stay as plain `Argv` so we keep the
/// well-defined argv contract end-to-end.
pub fn command_spec_for_subprocess(argv: Vec<String>) -> CommandSpec {
    command_spec_for_subprocess_with(argv, imp::batch_shell_command, || which::which("node").ok())
}

fn command_spec_for_subprocess_with(
    argv: Vec<String>,
    batch_shell: impl FnOnce(&[String]) -> Option<String>,
    find_node: impl FnOnce() -> Option<PathBuf>,
) -> CommandSpec {
    let argv = with_real_git_or_gh(argv);
    let argv = unwrap_npm_cmd_shim_argv(argv, find_node);
    if let Some(command) = batch_shell(&argv) {
        return CommandSpec::Shell(command);
    }

    CommandSpec::Argv(argv)
}

fn unwrap_npm_cmd_shim_argv(
    argv: Vec<String>,
    find_node: impl FnOnce() -> Option<PathBuf>,
) -> Vec<String> {
    let Some(program) = argv.first() else {
        return argv;
    };
    let lower = program.to_ascii_lowercase();
    if !(lower.ends_with(".cmd") || lower.ends_with(".bat")) {
        return argv;
    }
    let cmd_path = std::path::Path::new(program);
    if let Some((node, script)) = unwrap_npm_cmd_shim(cmd_path, find_node) {
        let mut rewritten = Vec::with_capacity(argv.len() + 1);
        rewritten.push(node.to_string_lossy().into_owned());
        rewritten.push(script.to_string_lossy().into_owned());
        rewritten.extend(argv.into_iter().skip(1));
        return rewritten;
    }
    argv
}

/// Issue #1486: clud's own `git` / `gh` spawns (GC probes, `worktrees.rs`,
/// grind, `pr_merge_watch` lookups) bypass the session's telemetry alias:
/// no extra process hop and no telemetry line for clud's own maintenance.
/// A bare `git` / `gh` program
/// becomes the session's real target when one is set
/// ([`crate::shim_registry::real_program`]); anything else is untouched.
fn with_real_git_or_gh(mut argv: Vec<String>) -> Vec<String> {
    if let Some(first) = argv.first_mut() {
        if first == "git" || first == "gh" {
            if let Some(real) = crate::shim_registry::real_program(first) {
                *first = real.to_string_lossy().into_owned();
            }
        }
    }
    argv
}

/// Return whether this argv will be launched through `cmd.exe` on Windows.
///
/// Callers use this to distinguish native backend processes from BatBadBat
/// `.cmd` / `.bat` wrappers. The distinction matters during Ctrl+C teardown:
/// sending Ctrl+Break to a batch-wrapper `cmd.exe` can leave the user at the
/// blocking `Terminate batch job (Y/N)?` prompt, while native executables can
/// still use the cooperative break before the hard tree kill.
pub fn argv_is_batch_wrapped(argv: &[String]) -> bool {
    imp::is_batch_wrapper(argv.first().map(String::as_str))
}

/// Prepare an argv list for `NativePtyProcess::new` on Windows.
///
/// `ConPtySlave::spawn` formats argv with Windows CRT `\"` quoting, which
/// `cmd.exe` misparses when `CreateProcessW` implicitly runs `.cmd` / `.bat`
/// targets (causing JSON quotes and `>=3.11` in `--mcp-config` to become
/// redirections and fail with `The system cannot find the path specified.`,
/// #3356). For `.cmd` / `.bat` targets on Windows this:
/// 1. Unwraps standard npm/Node `.cmd` shims directly to `[node, script.js, ...]`
///    so `cmd.exe` is bypassed completely.
/// 2. Falls back to a zero-argument session-temp `.cmd` trampoline using
///    `cmd.exe`-safe quoting (`"` -> `""`, `%` -> `%%`) for non-Node batch
///    wrappers.
pub fn prepare_pty_command(argv: Vec<String>) -> Vec<String> {
    if !argv_is_batch_wrapped(&argv) {
        return argv;
    }
    prepare_batch_pty_command_with(argv, crate::gc::session_tmp::ensure_dir, || {
        which::which("node").ok()
    })
}

fn prepare_batch_pty_command_with(
    argv: Vec<String>,
    dir: impl FnOnce() -> Option<PathBuf>,
    find_node: impl FnOnce() -> Option<PathBuf>,
) -> Vec<String> {
    let Some(program) = argv.first() else {
        return argv;
    };
    let cmd_path = std::path::Path::new(program);
    if let Some((node, script)) = unwrap_npm_cmd_shim(cmd_path, find_node) {
        let mut rewritten = Vec::with_capacity(argv.len() + 1);
        rewritten.push(node.to_string_lossy().into_owned());
        rewritten.push(script.to_string_lossy().into_owned());
        rewritten.extend(argv.into_iter().skip(1));
        return rewritten;
    }
    if let Some(trampoline) = write_batch_trampoline(&argv, dir) {
        return vec![trampoline.to_string_lossy().into_owned()];
    }
    argv
}

/// Inspect a Windows npm/pnpm/yarn `.cmd` shim and resolve `(node_exe, script)`
/// when it delegates directly to a local `.js`/`.mjs`/`.cjs` entrypoint with `%*`.
fn unwrap_npm_cmd_shim(
    cmd_path: &std::path::Path,
    find_node: impl FnOnce() -> Option<PathBuf>,
) -> Option<(PathBuf, PathBuf)> {
    let meta = std::fs::metadata(cmd_path).ok()?;
    if meta.len() > 64 * 1024 {
        return None;
    }
    let body = std::fs::read_to_string(cmd_path).ok()?;
    let lower = body.to_ascii_lowercase();
    if !lower.contains("%*") || !lower.contains("node") {
        return None;
    }
    let cmd_dir = cmd_path.parent()?;
    let script = extract_dp0_js_target(&body, cmd_dir)?;
    let bundled_node = cmd_dir.join("node.exe");
    let node = if bundled_node.is_file() {
        bundled_node
    } else {
        find_node()?
    };
    Some((node, script))
}

fn extract_dp0_js_target(body: &str, cmd_dir: &std::path::Path) -> Option<PathBuf> {
    for line in body.lines() {
        let mut rest = line;
        while let Some(open) = rest.find('"') {
            rest = &rest[open + 1..];
            let Some(close) = rest.find('"') else {
                break;
            };
            let token = &rest[..close];
            rest = &rest[close + 1..];
            let lower = token.to_ascii_lowercase();
            let rel = if let Some(stripped) = lower.strip_prefix("%dp0%\\") {
                &token[token.len() - stripped.len()..]
            } else if let Some(stripped) = lower.strip_prefix("%dp0%/") {
                &token[token.len() - stripped.len()..]
            } else if let Some(stripped) = lower.strip_prefix("%~dp0\\") {
                &token[token.len() - stripped.len()..]
            } else if let Some(stripped) = lower.strip_prefix("%~dp0/") {
                &token[token.len() - stripped.len()..]
            } else if let Some(stripped) = lower.strip_prefix("%~dp0") {
                &token[token.len() - stripped.len()..]
            } else {
                continue;
            };
            let rel_lower = rel.to_ascii_lowercase();
            if !(rel_lower.ends_with(".js")
                || rel_lower.ends_with(".mjs")
                || rel_lower.ends_with(".cjs"))
            {
                continue;
            }
            let mut candidate = cmd_dir.to_path_buf();
            for component in rel.split(['\\', '/']).filter(|part| !part.is_empty()) {
                candidate.push(component);
            }
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn quote_cmd_token(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 4);
    out.push('"');
    for ch in arg.chars() {
        match ch {
            '"' => out.push_str("\"\""),
            '%' => out.push_str("%%"),
            '\r' | '\n' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn write_batch_trampoline(
    argv: &[String],
    dir: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    use std::io::Write;
    let dir = dir()?;
    let call_line = argv
        .iter()
        .map(|arg| quote_cmd_token(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let script = format!("@echo off\r\nchcp 65001 > nul\r\ncall {call_line}\r\n");
    kernal_api::platform::fs::TemporaryFile::builder()
        .prefix("clud-pty-launch-")
        .suffix(".cmd")
        .in_directory(&dir)
        .and_then(|mut file| {
            file.write_all(script.as_bytes())?;
            Ok(file.keep()?)
        })
        .ok()
}

/// Capture independent raw streams using the shared command, environment and
/// invisible-helper policy. Readers run concurrently inside running-process.
/// A deadline failure kills and reaps the child and is never a successful exit.
pub fn capture_separate(argv: Vec<String>, timeout: Duration) -> Result<CapturedOutput, String> {
    capture_separate_with_env(argv, timeout, None)
}

pub(crate) fn capture_separate_with_env(
    argv: Vec<String>,
    timeout: Duration,
    env: Option<Vec<(String, String)>>,
) -> Result<CapturedOutput, String> {
    let process = NativeProcess::new(ProcessConfig {
        command: command_spec_for_subprocess(argv),
        cwd: None,
        env,
        capture: true,
        stderr_mode: StderrMode::Pipe,
        creationflags: crate::win_creation_flags::invisible_helper_creationflags(),
        create_process_group: false,
        stdin_mode: StdinMode::Null,
        nice: None,
        address_space_limit_bytes: None,
    });
    let started = std::time::Instant::now();
    process.start().map_err(|error| error.to_string())?;
    let (exit, error) = match process.wait(Some(timeout)) {
        Ok(exit) => (exit, None),
        Err(error) => {
            let _ = process.kill();
            reap_after_kill(&process, Duration::from_secs(30), "capture_separate");
            (-1, Some(error.to_string()))
        }
    };
    let elapsed = started.elapsed();
    Ok(CapturedOutput {
        exit,
        elapsed,
        stdout: process.drain_stream_raw(StreamKind::Stdout),
        stderr: process.drain_stream_raw(StreamKind::Stderr),
        error,
    })
}

pub struct CapturedOutput {
    pub exit: i32,
    pub elapsed: Duration,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub error: Option<String>,
}

/// Observe a supervised child's exit in bounded intervals without imposing
/// a lifetime on an interactive or daemon-managed process.
pub(crate) fn wait_for_subprocess_exit(
    process: &running_process::NativeProcess,
    interval: std::time::Duration,
) -> Result<i32, running_process::ProcessError> {
    loop {
        match process.wait(Some(interval)) {
            Err(running_process::ProcessError::Timeout) => continue,
            result => return result,
        }
    }
}

/// Wait for a child process's post-exit capture drain under `timeout` (#2159),
/// surfacing timeout/pipe-orphan hangs (#3196) instead of silently discarding `Err`.
pub(crate) fn wait_for_capture_drain(
    process: &running_process::NativeProcess,
    timeout: Duration,
    context: &str,
) -> Option<i32> {
    match process.wait(Some(timeout)) {
        Ok(code) => Some(code),
        Err(running_process::ProcessError::Timeout) => {
            crate::loop_console::diagnostic!(
                "[clud] warning: {context}: post-exit capture drain timed out after {}ms \
                 (a descendant may still hold an inherited pipe handle)",
                timeout.as_millis()
            );
            None
        }
        Err(err) => {
            crate::loop_console::diagnostic!(
                "[clud] warning: {context}: post-exit capture drain wait failed: {err}"
            );
            None
        }
    }
}

/// Reap an already-killed child process under `timeout`, warning on timeout
/// instead of silently discarding the wait result.
pub(crate) fn reap_after_kill(
    process: &running_process::NativeProcess,
    timeout: Duration,
    context: &str,
) {
    if let Err(running_process::ProcessError::Timeout) = process.wait(Some(timeout)) {
        crate::loop_console::diagnostic!(
            "[clud] warning: {context}: post-kill reap timed out after {}ms",
            timeout.as_millis()
        );
    }
}

/// Reap an already-killed [`ManagedSubprocess`] under `timeout`, warning on timeout
/// instead of silently discarding the wait result.
pub(crate) fn reap_managed_after_kill(
    process: &ManagedSubprocess,
    timeout: Duration,
    context: &str,
) {
    if let Err(err) = process.wait(Some(timeout)) {
        crate::loop_console::diagnostic!(
            "[clud] warning: {context}: post-kill reap failed after {}ms: {err}",
            timeout.as_millis()
        );
    }
}

/// Wait for a finite child operation. Timeouts trigger a bounded kill/reap
/// attempt, while the original timeout remains visible to the caller.
pub(crate) fn wait_or_terminate(
    process: &running_process::NativeProcess,
    budget: std::time::Duration,
) -> Result<i32, running_process::ProcessError> {
    let result = process.wait(Some(budget));
    if matches!(result, Err(running_process::ProcessError::Timeout)) {
        let _ = process.kill();
        reap_after_kill(
            process,
            std::time::Duration::from_secs(2),
            "wait_or_terminate",
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{
        argv_is_batch_wrapped, command_spec_for_subprocess, command_spec_for_subprocess_with,
        use_suspended_spawn,
    };

    #[test]
    fn command_spec_for_subprocess_unwraps_npm_cmd_shim_to_direct_node_argv() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let js_dir = dir.path().join("node_modules").join("pkg").join("bin");
        std::fs::create_dir_all(&js_dir).unwrap();
        let script = js_dir.join("cli.js");
        std::fs::write(&script, "console.log('ok');\n").unwrap();
        let shim = dir.path().join("tool.cmd");
        std::fs::write(
            &shim,
            "@ECHO off\r\n\"node\" \"%dp0%\\node_modules\\pkg\\bin\\cli.js\" %*\r\n",
        )
        .unwrap();
        let fake_node = dir.path().join("node.exe");
        std::fs::write(&fake_node, b"").unwrap();

        let spec = command_spec_for_subprocess_with(
            vec![
                shim.to_string_lossy().into_owned(),
                "--mcp-config={\"a\":1}".into(),
            ],
            |_argv| Some("SHOULD_NOT_WRAP".into()),
            || Some(fake_node.clone()),
        );
        // Once unwrapped, `batch_shell` sees `node.exe` (not `.cmd`), so real
        // `imp::batch_shell_command` returns `None`. Simulate that check:
        assert!(matches!(spec, running_process::CommandSpec::Shell(_)));
        let spec_real = command_spec_for_subprocess_with(
            vec![
                shim.to_string_lossy().into_owned(),
                "--mcp-config={\"a\":1}".into(),
            ],
            |argv| {
                let first = argv.first()?.to_ascii_lowercase();
                (first.ends_with(".cmd") || first.ends_with(".bat")).then(|| "cmd /c".into())
            },
            || Some(fake_node.clone()),
        );
        match spec_real {
            running_process::CommandSpec::Argv(args) => {
                assert_eq!(
                    args,
                    vec![
                        fake_node.to_string_lossy().into_owned(),
                        script.to_string_lossy().into_owned(),
                        "--mcp-config={\"a\":1}".into(),
                    ]
                );
            }
            running_process::CommandSpec::Shell(cmd) => {
                panic!("expected npm .cmd shim to unwrap to Argv, got Shell({cmd:?})");
            }
        }
    }

    #[test]
    fn suspended_spawn_selection_matches_the_pipe_ownership_boundary() {
        if crate::platform::host::WINDOWS {
            assert!(use_suspended_spawn(true, true, true));
            assert!(use_suspended_spawn(false, false, false));
            assert!(use_suspended_spawn(false, false, true));
            assert!(use_suspended_spawn(false, true, false));
            assert!(!use_suspended_spawn(false, true, true));
        } else {
            assert!(!use_suspended_spawn(true, false, false));
        }
    }

    #[test]
    fn argv_is_batch_wrapped_false_for_native_and_empty_argv() {
        assert!(!argv_is_batch_wrapped(&["claude.exe".into()]));
        assert!(!argv_is_batch_wrapped(&["claude".into()]));
        assert!(!argv_is_batch_wrapped(&[]));
    }

    #[test]
    fn native_executable_stays_argv() {
        let spec =
            command_spec_for_subprocess(vec!["codex.exe".into(), "exec".into(), "hello".into()]);
        match spec {
            running_process::CommandSpec::Argv(argv) => {
                assert_eq!(argv, vec!["codex.exe", "exec", "hello"]);
            }
            other => panic!("expected Argv for native executable, got {other:?}"),
        }
    }

    #[test]
    fn prepare_batch_pty_unwraps_npm_claude_cmd_shim_to_node_and_cli_js() {
        let fixture = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let cli_js = fixture
            .path()
            .join("node_modules")
            .join("@anthropic-ai")
            .join("claude-code")
            .join("cli.js");
        std::fs::create_dir_all(cli_js.parent().unwrap()).unwrap();
        std::fs::write(&cli_js, "// cli").unwrap();
        let cmd_path = fixture.path().join("claude.cmd");
        std::fs::write(
            &cmd_path,
            concat!(
                "@ECHO off\r\n",
                "GOTO start\r\n",
                ":find_dp0\r\n",
                "SET dp0=%~dp0\r\n",
                "EXIT /b\r\n",
                ":start\r\n",
                "SETLOCAL\r\n",
                "CALL :find_dp0\r\n",
                "IF EXIST \"%dp0%\\node.exe\" (SET \"_prog=%dp0%\\node.exe\") ELSE (SET \"_prog=node\")\r\n",
                "endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"  \"%dp0%\\node_modules\\@anthropic-ai\\claude-code\\cli.js\" %*\r\n",
            ),
        )
        .unwrap();
        let node_path = fixture.path().join("node.exe");
        std::fs::write(&node_path, b"mz").unwrap();

        let argv = vec![
            cmd_path.to_string_lossy().into_owned(),
            "--mcp-config={\"mcpServers\":{}}".into(),
            "--model".into(),
            "deepseek/deepseek-v4.1-flash-1214".into(),
        ];
        let prepared = super::prepare_batch_pty_command_with(
            argv,
            || panic!("trampoline not needed for npm shim"),
            || panic!("bundled node.exe should be used first"),
        );
        assert_eq!(prepared[0], node_path.to_string_lossy());
        assert_eq!(prepared[1], cli_js.to_string_lossy());
        assert_eq!(
            &prepared[2..],
            [
                "--mcp-config={\"mcpServers\":{}}",
                "--model",
                "deepseek/deepseek-v4.1-flash-1214"
            ]
        );
    }

    #[test]
    fn prepare_batch_pty_uses_zero_arg_trampoline_for_generic_cmd_wrapper() {
        let fixture = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let cmd_path = fixture.path().join("custom.cmd");
        std::fs::write(&cmd_path, "@echo off\r\necho %*\r\n").unwrap();

        let argv = vec![
            cmd_path.to_string_lossy().into_owned(),
            "--mcp-config={\"args\":[\">=3.11\",\"%PATH%\"]}".into(),
        ];
        let prepared = super::prepare_batch_pty_command_with(
            argv,
            || Some(fixture.path().to_owned()),
            || None,
        );
        assert_eq!(
            prepared.len(),
            1,
            "trampoline must take zero args so ConPTY CRT quoting never mangles JSON"
        );
        let body = std::fs::read_to_string(&prepared[0]).unwrap();
        assert!(body.contains("chcp 65001 > nul"), "{body}");
        assert!(
            body.contains(
                r#""--mcp-config={""args"":[""">=3.11"",""%%PATH%%""]}""#
                    .replace(r#"""""#, r#""""#)
                    .as_str()
            ),
            "{body}"
        );
    }
}
