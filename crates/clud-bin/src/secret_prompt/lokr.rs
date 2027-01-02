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
    Embedded,
}

impl Source {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Fixture => "test fixture",
            Self::Embedded => "linked in-process",
        }
    }
}

/// The version string reported by the linked `lokr` crate (#3103).
pub(crate) fn embedded_version() -> String {
    if let kernal_api::json::Value::Object(map) = ::lokr::protocol::Outgoing::Hello.to_json() {
        if let Some(kernal_api::json::Value::String(version)) = map.get("version") {
            if !version.is_empty() {
                return version.clone();
            }
        }
    }
    "embedded".into()
}

/// One-line description of the linked prompt engine for dry-run and install summaries.
pub(crate) fn preview() -> String {
    format!("linked lokr {} (in-process)", embedded_version())
}

/// Read a secret from the OS keyring through the linked `lokr` library (#3103).
// Consumed by `platform/unix/provider_auth.rs`; Windows uses Credential Manager directly.
#[allow(dead_code)]
pub(crate) fn vault_get(
    service: &str,
    account: &str,
) -> Result<Option<zeroize::Zeroizing<String>>, ::lokr::vault::VaultError> {
    ::lokr::vault::get(service, account)
}

/// Store a secret in the OS keyring through the linked `lokr` library (#3103).
#[allow(dead_code)]
pub(crate) fn vault_set(
    service: &str,
    account: &str,
    secret: &str,
) -> Result<(), ::lokr::vault::VaultError> {
    ::lokr::vault::set(service, account, secret)
}

/// Delete a secret from the OS keyring through the linked `lokr` library (#3103).
#[allow(dead_code)]
pub(crate) fn vault_delete(service: &str, account: &str) -> Result<(), ::lokr::vault::VaultError> {
    ::lokr::vault::delete(service, account)
}

/// Execute the linked `lokr` library for internal `clud secrets-lokr ...` invocations (#3103).
pub fn run_embedded(args: &[String]) -> i32 {
    let command = args.first().map(String::as_str).unwrap_or("");
    if matches!(command, "--version" | "-V") {
        println!("lokr {}", embedded_version());
        return 0;
    }
    if command == "--dry-run" {
        println!(
            "{{\"status\":\"ok\",\"version\":\"{}\",\"interactive\":false}}",
            embedded_version()
        );
        return 0;
    }
    if command == "request" && args.get(1).map(String::as_str) == Some("--session") {
        let rest = &args[1..];
        return if ::lokr::session::wants_stdio(rest) {
            match ::lokr::session::Channel::adopt_stdio() {
                Some(channel) => ::lokr::session::run(channel),
                None => ::lokr::session::UNAVAILABLE,
            }
        } else {
            match ::lokr::session::parse_args(rest) {
                Ok((read, write)) => match ::lokr::session::Channel::adopt(read, write) {
                    Some(channel) => ::lokr::session::run(channel),
                    None => {
                        eprintln!("lokr: --session needs an open descriptor (default fd 3)");
                        ::lokr::session::UNAVAILABLE
                    }
                },
                Err(_) => {
                    eprintln!(
                        "usage: lokr request --session [--fd N | --fd READ,WRITE | --fd stdio]"
                    );
                    2
                }
            }
        };
    }
    if command == "request" {
        let status = match ::lokr::request::Request::parse(args.iter().skip(1).cloned().collect()) {
            Ok(request) => {
                ::lokr::request::execute(&request, &mut ::lokr::request_ui::SystemPrompt)
            }
            Err(_) => ::lokr::request::Status::Failed,
        };
        println!("{}", status.as_str());
        return status.code();
    }
    match command {
        "scan" => {
            let catalog = ::lokr::scan();
            println!("{}", ::lokr::to_json(&::lokr::catalog_json(&catalog)));
            0
        }
        "list" => {
            let catalog = ::lokr::scan();
            let query = args.get(1).map(String::as_str);
            for entry in ::lokr::filter(&catalog, query) {
                println!("{}\t{}", entry.name, entry.location);
            }
            0
        }
        "mcp" => crate::secrets_catalog::serve(),
        "daemon" => crate::secrets_catalog::daemon(),
        _ => {
            eprintln!("usage: clud secrets-lokr <request|scan|list|mcp|daemon|--version>");
            2
        }
    }
}

/// Resolve the prompt engine: a test fixture under `CLUD_TEST_LOKR_BINARY`,
/// or `clud` itself via the linked `lokr` library (#3103).
pub(super) fn locate() -> Result<(PathBuf, Source), Failure> {
    if super::test_mode() {
        return std::env::var_os("CLUD_TEST_LOKR_BINARY")
            .map(|path| (PathBuf::from(path), Source::Fixture))
            .ok_or(Failure::Unavailable);
    }
    if super::real_ui_disabled() {
        return Err(Failure::Unavailable);
    }
    let exe = std::env::current_exe().map_err(|_| Failure::Unavailable)?;
    Ok((exe, Source::Embedded))
}

/// Command prefix that runs the linked `lokr` (or test fixture) with subcommand arguments.
pub(super) fn command_prefix() -> Result<Vec<String>, Failure> {
    let (binary, source) = locate()?;
    let mut prefix = vec![binary.to_string_lossy().into_owned()];
    if source == Source::Embedded {
        prefix.push("secrets-lokr".into());
    }
    Ok(prefix)
}

fn argv(options: &Options, mut prefix: Vec<String>) -> Result<Vec<String>, Failure> {
    prefix.extend([
        "request".into(),
        "--title".into(),
        options.title.clone(),
        "--message".into(),
        options.label.clone(),
    ]);
    let mut args = prefix;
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

/// The linked `lokr` library always supports `--elevation`.
fn elevation_supported() -> bool {
    true
}

/// Post an OSC 9 desktop notification on the controlling terminal when a
/// prompt is about to open, if real UI is enabled. Uses ST (`ESC \`) rather
/// than raw BEL (`\x07`) so background terminals do not trigger compositor
/// attention / focus steals (#3545).
fn announce(options: &Options) {
    announce_with(
        options,
        super::test_mode(),
        super::real_ui_disabled(),
        ring_terminal,
    );
}

fn announce_with(
    options: &Options,
    test_mode: bool,
    real_ui_disabled: bool,
    emit: impl FnOnce(&str),
) {
    if test_mode || real_ui_disabled {
        return;
    }
    emit(&options.title);
}

/// Post an OSC 9 notification on the controlling terminal, if there is one,
/// without emitting ASCII BEL (`\x07`) (#3545).
fn ring_terminal(title: &str) {
    if let Ok(mut tty) = std::fs::OpenOptions::new().write(true).open("/dev/tty") {
        let _ = write_terminal_notice(title, &mut tty);
    }
}

fn write_terminal_notice(title: &str, writer: &mut impl std::io::Write) -> std::io::Result<()> {
    let title: String = title.chars().filter(|c| !c.is_control()).collect();
    write!(writer, "\x1b]9;{title}\x1b\\")?;
    writer.flush()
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

/// Post a desktop notification and an OSC 9 terminal notice (spec R5). Best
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
        command: CommandSpec::Argv(argv(options, command_prefix()?)?),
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
    // lokr reads the controlling terminal, never the agent's stdin. A lokr that
    // is already gone fails this write; its exit status below says why.
    let _ = process.write_stdin(b"");
    let started = Instant::now();
    let result = match process.wait(Some(timeout)) {
        Ok(code) => exit_result(code),
        Err(_) if started.elapsed() >= timeout => {
            let _ = process.kill();
            Err(Failure::TimedOut)
        }
        Err(_) => Err(Failure::PromptCrashed),
    };
    if matches!(result, Err(Failure::Unavailable | Failure::PromptCrashed)) {
        if let Some(line) = prompt_diagnostic(&process.captured_stderr()) {
            eprintln!("{line}");
        }
    }
    result
}

/// What a finished `lokr request` means. lokr exits 1 after a failed delivery
/// (or three format mismatches) and 5 when it could not show any prompt; any
/// other status, such as a signal or an abort code, is a crashed prompt.
fn exit_result(code: i32) -> Result<(), Failure> {
    match code {
        0 => Ok(()),
        3 => Err(Failure::Cancelled),
        1 => Err(Failure::Sink),
        ::lokr::session::UNAVAILABLE => Err(Failure::Unavailable),
        _ => Err(Failure::PromptCrashed),
    }
}

/// The one line of lokr's stderr that is safe to repeat: why its window did
/// not open, or the source location of a panic. Everything else, a panic's
/// message included, could quote typed input and is dropped.
fn prompt_diagnostic(stderr: &[Vec<u8>]) -> Option<String> {
    const MAX_CHARS: usize = 300;
    stderr.iter().find_map(|line| {
        let line = String::from_utf8_lossy(line);
        let line = line.trim();
        if line.starts_with("lokr: the window did not open: ") {
            let clean = line.chars().filter(|c| !c.is_control());
            return Some(clean.take(MAX_CHARS).collect());
        }
        let location = line
            .strip_prefix("thread '")?
            .split_once("panicked at ")?
            .1
            .strip_suffix(':')?;
        let file_line_column = location.rsplitn(3, ':').collect::<Vec<_>>();
        let [column, row, file] = file_line_column[..] else {
            return None;
        };
        let number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        (number(column) && number(row) && file.ends_with(".rs"))
            .then(|| format!("lokr: the prompt panicked at {location}"))
    })
}

/// Delegate the catalog to a test fixture when `CLUD_TEST_LOKR_BINARY` is set,
/// or run via the linked `lokr` library (#3103).
pub(crate) fn catalog(command: &str) -> i32 {
    let Ok(mut cmd) = command_prefix() else {
        eprintln!("lokr is unavailable in this environment");
        return 1;
    };
    cmd.push(command.into());
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(cmd),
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
    fn a_failed_sink_is_reported_as_a_sink_failure() {
        assert_eq!(
            exit_result(::lokr::request::Status::Failed.code()),
            Err(Failure::Sink)
        );
        assert_eq!(exit_result(::lokr::request::Status::Stored.code()), Ok(()));
        assert_eq!(
            exit_result(::lokr::request::Status::Cancelled.code()),
            Err(Failure::Cancelled)
        );
    }

    #[test]
    fn a_prompt_that_cannot_open_is_not_a_sink_failure() {
        assert_eq!(
            exit_result(::lokr::request::Status::Unavailable.code()),
            Err(Failure::Unavailable)
        );
    }

    #[test]
    fn a_crashed_prompt_is_not_a_sink_failure() {
        // A Windows fast-fail abort, a Unix signal and a Rust panic.
        for code in [0xC000_0409_u32 as i32, -6, 134, 101] {
            assert_eq!(exit_result(code), Err(Failure::PromptCrashed), "{code}");
        }
    }

    #[test]
    fn only_backend_text_from_the_prompt_is_repeated() {
        let diagnostic = |lines: &[&str]| {
            let lines: Vec<Vec<u8>> = lines.iter().map(|l| l.as_bytes().to_vec()).collect();
            prompt_diagnostic(&lines)
        };
        assert_eq!(
            diagnostic(&["noise", "lokr: the window did not open: no display\x07"]),
            Some("lokr: the window did not open: no display".into())
        );
        assert_eq!(
            diagnostic(&[
                "thread 'main' (12) panicked at src/platform_win/gfx_window.rs:253:43:",
                "byte index 9 is out of bounds of `typed-secret`",
            ]),
            Some("lokr: the prompt panicked at src/platform_win/gfx_window.rs:253:43".into())
        );
        for line in [
            "typed-secret",
            "thread 'main' panicked at 'typed-secret', src/lib.rs:1:2",
            "thread 'main' panicked at typed-secret:",
        ] {
            assert_eq!(diagnostic(&[line]), None, "{line}");
        }
    }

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
        let args = argv(&options, vec!["clud".into(), "secrets-lokr".into()]).unwrap();
        let sink = args.iter().position(|arg| arg == "--to-command").unwrap();
        assert_eq!(args[sink + 2], "secret");
        assert_eq!(args[sink + 3], "--internal-vault-stdin");
        assert_eq!(&args[args.len() - 2..], ["--vault", "openrouter"]);
    }

    #[test]
    fn linked_lokr_reports_semantic_version_and_supports_elevation() {
        let version = embedded_version();
        let parts: Vec<u64> = version
            .split('.')
            .take(3)
            .filter_map(|p| p.parse::<u64>().ok())
            .collect();
        assert_eq!(
            parts.len(),
            3,
            "expected linked lokr semver X.Y.Z, got {version:?}"
        );
        // #3328: lokr 0.1.6+ brings kernal-api 0.1.50 clipboard paste support
        // (Ctrl/Cmd+V, Shift+Insert, and right-click Paste context menu).
        assert!(
            (parts[0], parts[1], parts[2]) >= (0, 1, 6),
            "expected linked lokr >= 0.1.6 for clipboard paste support, got {version:?}"
        );
        assert!(elevation_supported());
        assert!(preview().contains(&version));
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
    fn unit_test_locate_fails_closed_as_unavailable_without_opening_ui() {
        assert_eq!(locate(), Err(Failure::Unavailable));
    }

    #[test]
    fn announce_is_noop_when_real_ui_disabled_3545() {
        assert!(super::super::real_ui_disabled());
        let options = Options::try_parse_from([
            "secret",
            "--title",
            "Deploy token for fixture.example",
            "--message",
            "Authenticate fixture deployment; find token in fixture settings",
            "--to-file",
            "unused",
        ])
        .unwrap();
        for (test_mode, real_ui_disabled) in [(false, true), (true, false), (true, true)] {
            let mut emitted = false;
            announce_with(&options, test_mode, real_ui_disabled, |_| emitted = true);
            assert!(
                !emitted,
                "announce() must be a no-op when test_mode={test_mode} real_ui_disabled={real_ui_disabled}"
            );
        }
        let mut emitted = None;
        announce_with(&options, false, false, |title| {
            emitted = Some(title.to_owned());
        });
        assert_eq!(
            emitted.as_deref(),
            Some("Deploy token for fixture.example"),
            "announce() should still notify when interactive UI is enabled"
        );
    }

    #[test]
    fn ring_terminal_emits_osc9_without_bel_3545() {
        let mut buf = Vec::new();
        write_terminal_notice("Deploy token\x07\x1b[31m", &mut buf).unwrap();
        let rendered = String::from_utf8(buf).unwrap();
        assert!(
            !rendered.contains('\x07'),
            "terminal notice must not emit ASCII BEL: {rendered:?}"
        );
        assert_eq!(rendered, "\x1b]9;Deploy token[31m\x1b\\");
    }
}
