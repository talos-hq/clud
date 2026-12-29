//! Materialize the stable, login-level environment used as a daemon session floor.
//!
//! A daemon must not use the shell of whichever client happened to start it as
//! its permanent environment. Session-specific values arrive in the request;
//! this module supplies the refreshable OS/login layer below them.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;
use std::time::Instant;

use running_process::{
    CommandSpec, NativeProcess, ProcessConfig, ReadStatus, StderrMode, StdinMode, StreamKind,
};

use crate::platform::host;
use crate::sync::{Deadline, RwLock};

const REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
const POSIX_LOGIN_ENV_TIMEOUT: Duration = Duration::from_secs(3);
const SNAPSHOT_LOCK_BUDGET: Duration = Duration::from_millis(100);
const SNAPSHOT_HOLD_BUDGET: Duration = Duration::from_millis(250);

type EnvironmentValues = Vec<(String, String)>;

static LOGIN_ENV: OnceLock<LoginEnvironment> = OnceLock::new();

/// A daemon-owned snapshot of the operating system's login environment.
///
/// The snapshot is replaced atomically enough for this use: a session receives
/// one complete clone, while an already-running worker retains the clone it was
/// created with. A refresh therefore cannot alter a live session's child env.
#[derive(Clone)]
pub(super) struct LoginEnvironment {
    values: Arc<RwLock<Arc<EnvironmentValues>>>,
}

impl LoginEnvironment {
    /// Seed immediately with the inherited environment without spawning a
    /// blocking login shell on the daemon readiness critical path.
    fn seeded() -> Self {
        Self {
            values: Arc::new(RwLock::new(Arc::new(std::env::vars().collect()))),
        }
    }

    fn refresh_and_snapshot(&self) -> io::Result<Arc<EnvironmentValues>> {
        if let Ok(fresh) = materialize() {
            let fresh = Arc::new(fresh);
            if let Ok(mut current) = self
                .values
                .write_for(Deadline::after(SNAPSHOT_LOCK_BUDGET), SNAPSHOT_HOLD_BUDGET)
            {
                let previous = std::mem::replace(&mut *current, Arc::clone(&fresh));
                drop(current);
                drop(previous);
            }
            return Ok(fresh);
        }

        self.values
            .read_for(Deadline::after(SNAPSHOT_LOCK_BUDGET), SNAPSHOT_HOLD_BUDGET)
            .map(|current| Arc::clone(&current))
            .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))
    }
}

/// Initialize the one daemon-local login environment and keep it converging
/// while the daemon is alive. Calling this in the daemon entry, rather than the
/// client, makes the baseline independent of the client that won auto-start.
///
/// The initial snapshot is seeded from inherited env immediately so daemon
/// startup never blocks `daemon.json` publication on a login shell. In
/// production (`defer_initial_refresh == false`), the background thread warms
/// the login-shell snapshot asynchronously right away; in
/// `CLUD_DAEMON_TEST_MODE=1` (`defer_initial_refresh == true`), materialization
/// is deferred until `snapshot_for_new_session()` actually admits a worker.
pub(super) fn start_refreshing(shutdown_requested: Arc<AtomicBool>, defer_initial_refresh: bool) {
    let environment = LOGIN_ENV.get_or_init(LoginEnvironment::seeded).clone();
    spawn_refresh_thread(shutdown_requested, defer_initial_refresh, move || {
        let _ = environment.refresh_and_snapshot();
    });
}

fn spawn_refresh_thread(
    shutdown_requested: Arc<AtomicBool>,
    defer_initial_refresh: bool,
    mut refresh_once: impl FnMut() + Send + 'static,
) -> Option<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("clud-login-env-refresh".to_string())
        .spawn(move || {
            if !defer_initial_refresh && !shutdown_requested.load(Ordering::SeqCst) {
                refresh_once();
            }
            while !shutdown_requested.load(Ordering::SeqCst) {
                for _ in 0..REFRESH_INTERVAL.as_secs() {
                    if shutdown_requested.load(Ordering::SeqCst) {
                        return;
                    }
                    thread::sleep(Duration::from_secs(1));
                }
                refresh_once();
            }
        })
        .ok()
}

/// Refresh immediately at session admission, then return the immutable base to
/// persist in that worker's spec. The fallback is intentionally the daemon's
/// inherited env only for direct unit dispatches that do not run `run_daemon`.
pub(super) fn snapshot_for_new_session() -> io::Result<EnvironmentValues> {
    let mut base = match LOGIN_ENV.get() {
        Some(environment) => environment.refresh_and_snapshot()?.as_ref().clone(),
        None => std::env::vars().collect(),
    };

    // These values describe the daemon's own protocol and lifecycle rather
    // than the client shell. Keep them above the login floor, but do not carry
    // arbitrary inherited session exports into every future worker.
    for (key, value) in std::env::vars() {
        if key.starts_with("CLUD_DAEMON_") || key.starts_with("RUNNING_PROCESS_") {
            replace(&mut base, key, value);
        }
    }
    Ok(base)
}

fn materialize() -> io::Result<Vec<(String, String)>> {
    if host::WINDOWS {
        materialize_windows()
    } else {
        materialize_posix()
    }
}

/// Re-run the account's login shell from a deliberately tiny bootstrap env.
///
/// `ProcessConfig::env` uses running-process's `EnvironmentPolicy::Clear`, so
/// session-local exports (virtualenv, shims, tokens, and prior daemon state)
/// cannot leak into the base. Those values are instead supplied by the client
/// overlay when a session is admitted. The static command is important: no
/// caller-controlled text reaches a shell.
fn materialize_posix() -> io::Result<Vec<(String, String)>> {
    let shell = login_shell();
    let config = ProcessConfig {
        command: CommandSpec::Argv(vec![
            shell.clone(),
            "-l".to_string(),
            "-c".to_string(),
            "printf '\\0'; command env -0".to_string(),
        ]),
        cwd: None,
        env: Some(posix_bootstrap_env(&shell)),
        capture: true,
        stderr_mode: StderrMode::Pipe,
        creationflags: None,
        create_process_group: false,
        stdin_mode: StdinMode::Null,
        nice: None,
        address_space_limit_bytes: None,
    };
    let process = NativeProcess::new(config);
    process
        .start()
        .map_err(|error| io::Error::other(format!("start login shell: {error}")))?;

    let deadline = Instant::now() + POSIX_LOGIN_ENV_TIMEOUT;
    let mut stdout = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let _ = process.kill();
            crate::subprocess::reap_after_kill(&process, Duration::from_secs(1), "login_env");
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "login shell environment materialization timed out",
            ));
        }
        match process.read_combined(Some(remaining.min(Duration::from_millis(100)))) {
            ReadStatus::Line(event) if event.stream == StreamKind::Stdout => {
                stdout.extend(event.line);
            }
            ReadStatus::Line(_) | ReadStatus::Timeout => {}
            ReadStatus::Eof => break,
        }
    }
    let exit_code = process
        .wait(Some(Duration::from_secs(1)))
        .map_err(|error| io::Error::other(format!("wait for login shell: {error}")))?;
    if exit_code != 0 {
        return Err(io::Error::other(format!(
            "login shell exited with status {exit_code}"
        )));
    }
    parse_nul_environment(after_login_marker(&stdout)?)
}

/// Login profiles sometimes print a banner. The static command emits one NUL
/// before `env -0`, making that arbitrary stdout unambiguously discardable.
fn after_login_marker(stdout: &[u8]) -> io::Result<&[u8]> {
    let Some(marker) = stdout.iter().position(|byte| *byte == 0) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "login shell did not emit the environment marker",
        ));
    };
    Ok(&stdout[marker + 1..])
}

fn login_shell() -> String {
    let candidate = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
    let path = std::path::Path::new(&candidate);
    if path.is_absolute() && path.is_file() {
        candidate
    } else {
        "/bin/sh".to_string()
    }
}

fn posix_bootstrap_env(shell: &str) -> Vec<(String, String)> {
    let home = crate::home::user_home()
        .or_else(|| std::env::var_os("HOME").map(Into::into))
        .unwrap_or_else(|| std::path::PathBuf::from("/"));
    let mut env = vec![
        ("HOME".to_string(), home.to_string_lossy().into_owned()),
        (
            "PATH".to_string(),
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
        ),
        ("SHELL".to_string(), shell.to_string()),
    ];
    for key in ["USER", "LOGNAME"] {
        if let Ok(value) = std::env::var(key) {
            env.push((key.to_string(), value));
        }
    }
    env
}

/// Parse `env -0` output without treating newlines in a value as record
/// separators. Empty malformed records are ignored, but an output without one
/// usable key is rejected so callers retain the prior known-good snapshot.
fn parse_nul_environment(bytes: &[u8]) -> io::Result<Vec<(String, String)>> {
    let mut entries = Vec::new();
    for record in bytes
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
    {
        let Some(separator) = record.iter().position(|byte| *byte == b'=') else {
            continue;
        };
        let (key, value) = (&record[..separator], &record[separator + 1..]);
        if key.is_empty() {
            continue;
        }
        let key = String::from_utf8(key.to_vec()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "login environment key was not UTF-8",
            )
        })?;
        let value = String::from_utf8(value.to_vec()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "login environment value was not UTF-8",
            )
        })?;
        replace(&mut entries, key, value);
    }
    if entries.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "login shell produced no environment entries",
        ));
    }
    Ok(entries)
}

fn replace(entries: &mut Vec<(String, String)>, key: String, value: String) {
    if let Some((_, existing)) = entries
        .iter_mut()
        .find(|(existing, _)| same_key(existing, &key))
    {
        *existing = value;
    } else {
        entries.push((key, value));
    }
}

fn same_key(left: &str, right: &str) -> bool {
    if host::WINDOWS {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

fn materialize_windows() -> io::Result<Vec<(String, String)>> {
    use crate::platform::login_env::{read_environment_key, EnvironmentKey};

    let mut environment = Vec::new();
    // A normal Windows process has these loader-owned values even when they
    // are absent from the persisted user/machine keys. Seed the full typed
    // Windows loader baseline (`SystemRoot`, `SystemDrive`,
    // `PROCESSOR_ARCHITECTURE`, `PATHEXT`, `ComSpec`, `USERPROFILE`) before
    // reading registry values so `%SystemRoot%` can expand in a machine PATH
    // and PowerShell / cmd children keep loader invariants (#3460, #3552).
    crate::env::seed_windows_loader_baseline(&mut environment);
    let machine = read_environment_key(EnvironmentKey::Machine)?;
    append_registry_values(&mut environment, machine);
    let user = read_environment_key(EnvironmentKey::User)?;
    append_registry_values(&mut environment, user);
    if environment.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Windows registry environment was empty",
        ));
    }
    Ok(environment)
}

/// Merge one registry key's string values (already read, in registry order)
/// into `environment`, expanding `%VAR%` references and appending `PATH`.
fn append_registry_values(environment: &mut Vec<(String, String)>, values: Vec<(String, String)>) {
    for (name, raw) in values {
        let expanded = expand_windows_variables(&raw, environment);
        if name.eq_ignore_ascii_case("PATH") {
            if let Some(existing) = value_of(environment, "PATH") {
                replace(environment, name, format!("{existing};{expanded}"));
            } else {
                replace(environment, name, expanded);
            }
        } else {
            replace(environment, name, expanded);
        }
    }
}

fn value_of<'a>(entries: &'a [(String, String)], key: &str) -> Option<&'a str> {
    entries
        .iter()
        .find(|(existing, _)| same_key(existing, key))
        .map(|(_, value)| value.as_str())
}

fn expand_windows_variables(value: &str, entries: &[(String, String)]) -> String {
    let mut result = String::new();
    let mut remainder = value;
    while let Some(start) = remainder.find('%') {
        result.push_str(&remainder[..start]);
        let after_start = &remainder[start + 1..];
        let Some(end) = after_start.find('%') else {
            result.push('%');
            result.push_str(after_start);
            return result;
        };
        let name = &after_start[..end];
        if name.is_empty() {
            result.push_str("%%");
        } else if let Some(expansion) = value_of(entries, name) {
            result.push_str(expansion);
        } else if let Ok(expansion) = std::env::var(name) {
            result.push_str(&expansion);
        } else {
            result.push('%');
            result.push_str(name);
            result.push('%');
        }
        remainder = &after_start[end + 1..];
    }
    result.push_str(remainder);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nul_delimited_environment_with_newlines_in_values() {
        let parsed = parse_nul_environment(b"PATH=/bin\0MULTI=first\nsecond\0HOME=/home/a\0")
            .expect("valid env");
        assert_eq!(parsed[0], ("PATH".to_string(), "/bin".to_string()));
        assert_eq!(
            parsed[1],
            ("MULTI".to_string(), "first\nsecond".to_string())
        );
        assert_eq!(parsed[2], ("HOME".to_string(), "/home/a".to_string()));
    }

    #[test]
    fn last_value_for_a_key_wins() {
        let parsed = parse_nul_environment(b"PATH=/old\0PATH=/new\0").expect("valid env");
        assert_eq!(parsed, vec![("PATH".to_string(), "/new".to_string())]);
    }

    #[test]
    fn rejects_empty_or_malformed_output() {
        assert!(parse_nul_environment(b"").is_err());
        assert!(parse_nul_environment(b"not-an-entry\0").is_err());
    }

    #[test]
    fn login_marker_discards_profile_banners_without_touching_env_records() {
        if !host::UNIX {
            return;
        }
        let bytes = b"welcome to the shell\n\0PATH=/bin\0";
        assert_eq!(after_login_marker(bytes).unwrap(), b"PATH=/bin\0");
    }

    #[test]
    fn bootstrap_env_is_minimal_and_keeps_the_chosen_shell() {
        if !host::UNIX {
            return;
        }
        let env = posix_bootstrap_env("/bin/bash");
        assert_eq!(
            env.iter().find(|(key, _)| key == "SHELL").unwrap().1,
            "/bin/bash"
        );
        assert!(env.iter().any(|(key, _)| key == "HOME"));
        assert!(env.iter().any(|(key, _)| key == "PATH"));
        assert!(!env.iter().any(|(key, _)| key == "VIRTUAL_ENV"));
    }

    #[test]
    fn refresh_thread_defers_initial_shell_in_test_mode_and_runs_async_in_production() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;

        // Test mode: never invokes refresh_once at startup.
        let shutdown_test = Arc::new(AtomicBool::new(false));
        let calls_test = Arc::new(AtomicUsize::new(0));
        let calls_test_bg = Arc::clone(&calls_test);
        let handle = spawn_refresh_thread(Arc::clone(&shutdown_test), true, move || {
            calls_test_bg.fetch_add(1, Ordering::SeqCst);
        })
        .expect("spawn test-mode refresh thread");
        thread::sleep(Duration::from_millis(30));
        assert_eq!(calls_test.load(Ordering::SeqCst), 0);
        shutdown_test.store(true, Ordering::SeqCst);
        crate::sync::join(
            handle,
            Deadline::after(crate::test_env::scaled(Duration::from_secs(5))),
        )
        .unwrap();
        assert_eq!(calls_test.load(Ordering::SeqCst), 0);

        // Production mode: returns immediately while background thread runs initial refresh.
        let shutdown_prod = Arc::new(AtomicBool::new(false));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let handle = spawn_refresh_thread(Arc::clone(&shutdown_prod), false, move || {
            let _ = entered_tx.send(());
            assert!(
                release_rx.recv_timeout(Duration::from_secs(5)).is_ok(),
                "test must release background refresh closure"
            );
        })
        .expect("spawn prod-mode refresh thread");
        // Reaching here before releasing `release_tx` proves startup did not block.
        entered_rx
            .recv_timeout(crate::test_env::scaled(Duration::from_secs(5)))
            .expect("background thread must run initial refresh");
        shutdown_prod.store(true, Ordering::SeqCst);
        let _ = release_tx.send(());
        crate::sync::join(
            handle,
            Deadline::after(crate::test_env::scaled(Duration::from_secs(5))),
        )
        .unwrap();
    }
}
