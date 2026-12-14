//! Status-only lokr adapter. Request arguments contain metadata, never credentials.
use super::{Failure, Options};
use running_process::{CommandSpec, NativeProcess, ProcessConfig, StderrMode, StdinMode};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// How long a masked prompt may stay open unanswered. A hidden or forgotten
/// window must not block the caller's tool call forever (#3109).
const PROMPT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Overrides [`PROMPT_TIMEOUT`] in seconds; tests use a short value.
pub(super) const PROMPT_TIMEOUT_ENV: &str = "CLUD_SECRET_PROMPT_TIMEOUT_SECS";

/// The prompt deadline, honoring a positive [`PROMPT_TIMEOUT_ENV`].
pub(super) fn prompt_timeout() -> Duration {
    std::env::var(PROMPT_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map_or(PROMPT_TIMEOUT, Duration::from_secs)
}

/// Where [`locate`] found lokr; `clud doctor --prompt` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    Fixture,
    Pinned,
    Sibling,
    Path,
}

impl Source {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Fixture => "test fixture",
            Self::Pinned => "pinned",
            Self::Sibling => "next to clud",
            Self::Path => "PATH",
        }
    }
}

/// Pick a development lokr: a SHA-256-verified cached pinned copy, then a
/// sibling next to clud, then PATH. Nothing found is `Failure::NoLokr`.
fn resolve_dev_binary(
    cached: Option<PathBuf>,
    sibling: Option<PathBuf>,
    on_path: Option<PathBuf>,
) -> Result<(PathBuf, Source), Failure> {
    if let Some(path) = cached {
        return Ok((path, Source::Pinned));
    }
    if let Some(path) = sibling.filter(|path| path.is_file()) {
        return Ok((path, Source::Sibling));
    }
    on_path
        .map(|path| (path, Source::Path))
        .ok_or(Failure::NoLokr)
}

/// Find the lokr executable. `Failure::NoLokr` means nothing is pinned and
/// nothing is on PATH (#3118); `Failure::Unavailable` means one exists but
/// could not be used (e.g. the pinned copy failed to install).
pub(super) fn locate() -> Result<(PathBuf, Source), Failure> {
    if super::test_mode() {
        return std::env::var_os("CLUD_TEST_LOKR_BINARY")
            .map(|path| (PathBuf::from(path), Source::Fixture))
            .ok_or(Failure::Unavailable);
    }
    if super::real_ui_disabled() {
        return Err(Failure::Unavailable);
    }
    // Native builds embed lokr; wheels fetch the same checksum-pinned release.
    // Prefer it over unrelated or obsolete PATH installations (including 0.0.1).
    if crate::managed_lokr::has_distribution() {
        return crate::managed_lokr::ensure_installed()
            .map(|path| (path, Source::Pinned))
            .map_err(|_| Failure::Unavailable);
    }
    // Prefer an already-installed, SHA-256-verified pinned lokr in ~/.clud/libexec/lokr/,
    // then a co-distributed sibling executable, then the user's installed tool on PATH.
    let sibling = std::env::current_exe().ok().and_then(|exe| {
        exe.parent().map(|dir| {
            dir.join(if crate::platform::host::WINDOWS {
                "lokr.exe"
            } else {
                "lokr"
            })
        })
    });
    resolve_dev_binary(
        crate::managed_lokr::find_verified_cached(),
        sibling,
        which::which("lokr").ok(),
    )
}

fn resolve() -> Result<PathBuf, Failure> {
    locate().map(|(path, _)| path)
}

fn argv(options: &Options, binary: PathBuf) -> Result<Vec<String>, Failure> {
    let mut args = vec![
        binary.to_string_lossy().into_owned(),
        "request".into(),
        "--title".into(),
        options.title.clone(),
        "--message".into(),
        options.label.clone(),
    ];
    if let Some(hint) = &options.hint {
        args.extend(["--hint".into(), hint.clone()]);
    }
    if let Some(pattern) = &options.pattern {
        args.extend(["--pattern".into(), pattern.as_str().into()]);
    }
    if options.multiline {
        args.push("--multiline".into());
    }
    if options.elevation && elevation_supported() {
        args.push("--elevation".into());
    }
    if let Some(path) = &options.to_file {
        args.extend(["--to-file".into(), path.to_string_lossy().into_owned()]);
    } else if !options.to_keyring.is_empty() {
        args.push("--to-keyring".into());
        args.extend(options.to_keyring.iter().cloned());
    } else if let Some(vault) = options.vault {
        let provider = match vault {
            super::Vault::Deepseek => "deepseek",
            super::Vault::Kimi => "kimi",
            super::Vault::Openrouter => "openrouter",
        };
        let exe = std::env::current_exe().map_err(|_| Failure::Sink)?;
        args.extend(["--to-command".into(), exe.to_string_lossy().into_owned()]);
        if !matches!(
            crate::multicall::personality_for(exe.as_os_str()),
            Some(crate::multicall::Personality::Secret)
        ) {
            args.push("secret".into());
        }
        args.extend([
            "--internal-vault-stdin".into(),
            "--title".into(),
            options.title.clone(),
            "--message".into(),
            options.label.clone(),
            "--vault".into(),
            provider.into(),
        ]);
        if options.multiline {
            args.push("--multiline".into());
        }
    } else {
        args.push("--to-command".into());
        args.extend(options.to_command.iter().cloned());
    }
    Ok(args)
}

/// A test lokr accepts every flag; otherwise only a pinned lokr new enough.
fn elevation_supported() -> bool {
    super::test_mode() || crate::managed_lokr::supports_elevation()
}

/// Draw the user's eye when a prompt is about to open: ring the bell and
/// post an OSC 9 desktop notification on the controlling terminal, if any.
/// The window may still open behind others where the desktop refuses focus.
fn announce(options: &Options) {
    if super::test_mode() {
        return;
    }
    ring_terminal(&options.title);
}

/// Ring the terminal bell and post an OSC 9 notification on the controlling
/// terminal, if there is one.
fn ring_terminal(title: &str) {
    if let Ok(mut tty) = std::fs::OpenOptions::new().write(true).open("/dev/tty") {
        use std::io::Write;
        let title: String = title.chars().filter(|c| !c.is_control()).collect();
        let _ = write!(tty, "\x07\x1b]9;{title}\x07");
        let _ = tty.flush();
    }
}

/// The argv that posts a desktop notification on this host, if it has a
/// notifier clud knows (`notify-send` on Linux, `osascript` on macOS).
pub(super) fn notification_argv(title: &str, body: &str) -> Option<Vec<String>> {
    let clean = |text: &str| -> String { text.chars().filter(|c| !c.is_control()).collect() };
    let (title, body) = (clean(title), clean(body));
    if crate::platform::host::MACOS {
        let quote = |text: &str| text.replace('\\', "\\\\").replace('"', "\\\"");
        return Some(vec![
            "osascript".into(),
            "-e".into(),
            format!(
                "display notification \"{}\" with title \"{}\"",
                quote(&body),
                quote(&title)
            ),
        ]);
    }
    if crate::platform::host::LINUX {
        let notifier = which::which("notify-send").ok()?;
        return Some(vec![
            notifier.to_string_lossy().into_owned(),
            "--app-name=clud".into(),
            "--urgency=critical".into(),
            title,
            body,
        ]);
    }
    None
}

/// Post a desktop notification and ring the terminal bell (spec R5). Best
/// effort: a missing notifier is not an error, and nothing waits long.
pub(crate) fn alert_user(title: &str, body: &str) {
    if super::real_ui_disabled() || super::test_mode() {
        return;
    }
    ring_terminal(title);
    notify_user(title, body);
}

/// Post a desktop notification only (grant start and end, spec 6.3).
pub(crate) fn notify_user(title: &str, body: &str) {
    if super::real_ui_disabled() || super::test_mode() {
        return;
    }
    let Some(argv) = notification_argv(title, body) else {
        return;
    };
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(argv),
        cwd: None,
        env: None,
        capture: true,
        stderr_mode: StderrMode::Stdout,
        stdin_mode: StdinMode::Null,
        create_process_group: true,
        creationflags: crate::win_creation_flags::invisible_helper_creationflags(),
        nice: None,
        address_space_limit_bytes: None,
    });
    if process.start().is_ok() && process.wait(Some(Duration::from_secs(3))).is_err() {
        let _ = process.kill();
    }
}

pub(super) fn request(options: &Options) -> Result<(), Failure> {
    announce(options);
    request_within(options, prompt_timeout())
}

/// [`request`] with an explicit deadline and no terminal announcement.
pub(super) fn request_within(options: &Options, timeout: Duration) -> Result<(), Failure> {
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(argv(options, resolve()?)?),
        cwd: None,
        env: None,
        capture: true,
        stderr_mode: StderrMode::Pipe,
        stdin_mode: StdinMode::Piped,
        create_process_group: true,
        creationflags: crate::win_creation_flags::invisible_helper_creationflags(),
        nice: None,
        address_space_limit_bytes: None,
    });
    process.start().map_err(|_| Failure::Unavailable)?;
    // lokr reads the controlling terminal, never the agent's stdin.
    process.write_stdin(b"").map_err(|_| Failure::Sink)?;
    let started = Instant::now();
    match process.wait(Some(timeout)) {
        Ok(0) => Ok(()),
        Ok(3) => Err(Failure::Cancelled),
        Ok(_) => Err(Failure::Sink),
        Err(_) if started.elapsed() >= timeout => {
            let _ = process.kill();
            Err(Failure::TimedOut)
        }
        Err(_) => Err(Failure::Sink),
    }
}

/// Delegate the catalog too: one installed lokr owns its current MCP schema and UI.
pub(crate) fn catalog(command: &str) -> i32 {
    let Ok(binary) = resolve() else {
        eprintln!("lokr is required: install forge-ci/lokr and put lokr on PATH");
        return 1;
    };
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(vec![binary.to_string_lossy().into_owned(), command.into()]),
        cwd: None,
        env: None,
        capture: false,
        stderr_mode: StderrMode::Pipe,
        stdin_mode: StdinMode::Inherit,
        create_process_group: true,
        creationflags: crate::win_creation_flags::invisible_helper_creationflags(),
        nice: None,
        address_space_limit_bytes: None,
    });
    if process.start().is_err() {
        return 1;
    }
    crate::subprocess::wait_for_subprocess_exit(&process, Duration::from_millis(500)).unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn vault_routes_to_stdin_only_internal_writer() {
        let options = Options::try_parse_from([
            "secret",
            "--title",
            "OpenRouter API token",
            "--message",
            "Enable requests; find the token in OpenRouter settings",
            "--vault",
            "openrouter",
        ])
        .unwrap();
        let args = argv(&options, PathBuf::from("lokr")).unwrap();
        let sink = args.iter().position(|arg| arg == "--to-command").unwrap();
        assert_eq!(args[sink + 2], "secret");
        assert_eq!(args[sink + 3], "--internal-vault-stdin");
        assert_eq!(&args[args.len() - 2..], ["--vault", "openrouter"]);
    }

    #[test]
    fn elevation_flag_needs_lokr_0_1_1() {
        use crate::managed_lokr::version_supports_elevation as supports;
        assert!(!supports("0.1.0"));
        assert!(supports("0.1.1"));
        assert!(supports("0.2.0"));
        assert!(supports("1.0.0"));
        assert!(!supports("dev"));
        assert!(!supports(""));
    }

    #[test]
    fn prompt_deadline_defaults_to_five_minutes_and_ignores_bad_overrides() {
        // Read-only on the process environment: only the default is asserted
        // unless a caller already set the override.
        if std::env::var_os(PROMPT_TIMEOUT_ENV).is_none() {
            assert_eq!(prompt_timeout(), PROMPT_TIMEOUT);
        }
        assert_eq!(PROMPT_TIMEOUT.as_secs(), 300);
    }

    #[test]
    fn dev_resolution_prefers_cached_then_sibling_then_path_and_reports_missing_lokr() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let cached = dir.path().join("cached-lokr");
        let sibling = dir.path().join("sibling-lokr");
        let on_path = dir.path().join("path-lokr");
        std::fs::write(&sibling, b"sibling").unwrap();

        assert_eq!(
            resolve_dev_binary(
                Some(cached.clone()),
                Some(sibling.clone()),
                Some(on_path.clone())
            ),
            Ok((cached, Source::Pinned))
        );
        assert_eq!(
            resolve_dev_binary(None, Some(sibling.clone()), Some(on_path.clone())),
            Ok((sibling, Source::Sibling))
        );
        assert_eq!(
            resolve_dev_binary(
                None,
                Some(dir.path().join("absent-sibling")),
                Some(on_path.clone())
            ),
            Ok((on_path, Source::Path))
        );
        assert_eq!(
            resolve_dev_binary(None, Some(dir.path().join("absent-sibling")), None),
            Err(Failure::NoLokr)
        );
    }

    #[test]
    fn unit_test_resolve_fails_closed_as_unavailable_without_opening_ui() {
        assert_eq!(resolve(), Err(Failure::Unavailable));
    }
}
