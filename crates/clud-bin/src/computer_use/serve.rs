//! `clud computer-use`: the MCP entrypoint and the operator commands.
//!
//! `mcp` speaks MCP on stdout, so nothing here may print to stdout on that
//! path: provisioning progress and errors go to stderr, which Claude Code
//! keeps in its MCP log.

use std::path::{Path, PathBuf};

use std::sync::Arc;
use std::time::Duration;

use crate::subprocess;
use crate::sync::Mutex;

use running_process::{
    CommandSpec, NativeProcess, ProcessConfig, ReadStatus, StderrMode, StdinMode, StreamKind,
};

use super::lazy_mcp;
use super::pin::{self, Artifact};
use super::provision::{self, Driver, Resolution};
use super::session_env::{self, DisplayKind, PermissionMode};
use crate::platform::host;

fn home_and_artifact() -> Result<(PathBuf, &'static Artifact), String> {
    let artifact =
        pin::for_host().ok_or("cua-driver publishes no build for this OS/architecture")?;
    let home = crate::home::user_home().ok_or("home directory unavailable")?;
    Ok((home, artifact))
}

pub(super) fn ensure_driver() -> Result<Driver, String> {
    let (home, artifact) = home_and_artifact()?;
    let inputs = provision::host_inputs(&home, artifact);
    if matches!(provision::resolve(&inputs), Resolution::Missing) {
        eprintln!(
            "[clud] computer use: lazily downloading Computer Use via manifest.json \
             (verified by SHA-256; no total time limit, stops after {} s without data)",
            crate::install_stall::stall_window().as_secs()
        );
    }
    provision::ensure(&inputs)
}

pub(super) fn driver_env(mode: PermissionMode) -> Vec<(String, String)> {
    session_env::child_env(
        std::env::vars().collect(),
        mode,
        host::LINUX,
        &session_env::host_probes(),
    )
}

const DRIVER_SHUTDOWN_BUDGET: Duration = Duration::from_secs(5);
const DRIVER_DOCTOR_BUDGET: Duration = Duration::from_secs(60);
const PERMISSION_PROMPT_BUDGET: Duration = Duration::from_secs(5 * 60);

/// Runs the driver with inherited stdio and returns its exit code.
fn run_driver(
    driver: &Path,
    args: &[&str],
    env: Vec<(String, String)>,
    hidden: bool,
    budget: Option<Duration>,
) -> i32 {
    let mut argv = vec![driver.to_string_lossy().into_owned()];
    argv.extend(args.iter().map(|arg| (*arg).to_string()));
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(argv),
        cwd: None,
        env: Some(env),
        capture: false,
        stderr_mode: StderrMode::Pipe,
        stdin_mode: StdinMode::Inherit,
        create_process_group: false,
        creationflags: if hidden {
            crate::win_creation_flags::invisible_helper_creationflags()
        } else {
            None
        },
        nice: None,
        address_space_limit_bytes: None,
    });
    if let Err(error) = process.start() {
        eprintln!("[clud] computer use: cannot start cua-driver: {error}");
        return 1;
    }
    let result = match budget {
        Some(budget) => subprocess::wait_or_terminate(&process, budget),
        None => subprocess::wait_for_subprocess_exit(&process, Duration::from_secs(5)),
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("[clud] computer use: cua-driver wait failed: {error}");
            1
        }
    }
}

fn mode_from_env() -> PermissionMode {
    PermissionMode::from_env_value(std::env::var(session_env::MODE_ENV).ok().as_deref())
}

/// The stdio MCP server. An installed driver gets stdio directly; a missing
/// one is installed only when a request needs it (DD-247, [`lazy_mcp`]).
pub fn mcp() -> i32 {
    let mode = mode_from_env();
    let (home, artifact) = match home_and_artifact() {
        Ok(found) => found,
        Err(error) => {
            eprintln!("[clud] computer use unavailable: {error}");
            return 1;
        }
    };
    let inputs = provision::host_inputs(&home, artifact);
    let driver = match provision::resolve(&inputs) {
        Resolution::Ready(driver) => driver,
        Resolution::Missing => return serve_lazily(&home, artifact, mode),
        Resolution::BadOverride(path) => {
            eprintln!(
                "[clud] computer use unavailable: {}={} is not an executable file",
                provision::OVERRIDE_ENV,
                path.display()
            );
            return 1;
        }
    };
    if host::MACOS {
        request_tcc_once_in_background(&driver.path);
    }
    run_driver(&driver.path, &["mcp"], driver_env(mode), true, None)
}

fn serve_lazily(home: &Path, artifact: &'static Artifact, mode: PermissionMode) -> i32 {
    let snapshot = match lazy_mcp::Snapshot::bundled() {
        Ok(snapshot) => snapshot,
        Err(error) => {
            eprintln!("[clud] computer use unavailable: {error}");
            return 1;
        }
    };
    let home = home.to_path_buf();
    let hooks = lazy_mcp::Hooks {
        provision: Box::new(move |report| {
            eprintln!(
                "[clud] computer use: first use; downloading Computer Use via manifest.json \
                 (verified by SHA-256; no total time limit, stops after {} s without data)",
                crate::install_stall::stall_window().as_secs()
            );
            let inputs = provision::host_inputs(&home, artifact);
            provision::ensure_reporting(&inputs, report).map(|driver| driver.path)
        }),
        spawn: Box::new(move |path| {
            if host::MACOS {
                request_tcc_once_in_background(path);
            }
            spawn_driver(path, driver_env(mode))
        }),
    };
    let out: lazy_mcp::Out = Arc::new(Mutex::new(Box::new(std::io::stdout())));
    lazy_mcp::serve(std::io::stdin().lock(), out, &snapshot, hooks)
}

/// Starts `cua-driver mcp` with piped stdio for the lazy front's proxy.
fn spawn_driver(driver: &Path, env: Vec<(String, String)>) -> Result<lazy_mcp::DriverLink, String> {
    spawn_driver_with(driver, env, true)
}

/// [`spawn_driver`], relaying the driver's stderr to clud's own only when
/// `echo_stderr`. A remote session's terminal is the user's screen, so there
/// the driver's diagnostics are read and dropped.
pub(super) fn spawn_driver_with(
    driver: &Path,
    env: Vec<(String, String)>,
    echo_stderr: bool,
) -> Result<lazy_mcp::DriverLink, String> {
    let process = Arc::new(NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(vec![driver.to_string_lossy().into_owned(), "mcp".into()]),
        cwd: None,
        env: Some(env),
        capture: true,
        stderr_mode: StderrMode::Pipe,
        stdin_mode: StdinMode::Piped,
        create_process_group: false,
        creationflags: crate::win_creation_flags::invisible_helper_creationflags(),
        nice: None,
        address_space_limit_bytes: None,
    }));
    process.start().map_err(|error| error.to_string())?;
    let stderr = Arc::clone(&process);
    std::thread::spawn(move || loop {
        match next_line(&stderr, StreamKind::Stderr, lazy_mcp::DRIVER_POLL) {
            ReadStatus::Line(line) => {
                if echo_stderr {
                    eprintln!("{}", String::from_utf8_lossy(&line));
                }
            }
            ReadStatus::Timeout => {}
            ReadStatus::Eof => break,
        }
    });
    let (writer, reader, finisher, exiter) = (
        Arc::clone(&process),
        Arc::clone(&process),
        Arc::clone(&process),
        process,
    );
    Ok(lazy_mcp::DriverLink {
        send: Box::new(move |line| {
            writer
                .write_stdin_streaming(line)
                .map_err(std::io::Error::other)
        }),
        recv: Box::new(move |budget| next_line(&reader, StreamKind::Stdout, budget)),
        finish: Box::new(move || finish_driver(&finisher)),
        // The driver is the server; when it exits, so does clud's front.
        on_exit: Box::new(move || std::process::exit(finish_driver(&exiter))),
    })
}

fn finish_driver(process: &NativeProcess) -> i32 {
    let _ = process.close_stdin();
    match subprocess::wait_or_terminate(process, DRIVER_SHUTDOWN_BUDGET) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("[clud] computer use: cua-driver shutdown failed: {error}");
            1
        }
    }
}

/// Free the captured copy after reading so a long session does not accumulate
/// screenshots. Keep timeout distinct from EOF.
fn next_line(process: &NativeProcess, stream: StreamKind, budget: Duration) -> ReadStatus<Vec<u8>> {
    match process.read_stream(stream, Some(budget)) {
        ReadStatus::Line(mut line) => {
            process.clear_captured_stream(stream);
            while matches!(line.last(), Some(b'\n' | b'\r')) {
                line.pop();
            }
            ReadStatus::Line(line)
        }
        status => status,
    }
}

/// Hidden `clud computer-use mcp-snapshot`: prints the installed driver's MCP
/// answers as the bundled snapshot document (regeneration path, DD-247).
pub fn mcp_snapshot() -> i32 {
    let captured = ensure_driver()
        .and_then(|driver| spawn_driver(&driver.path, driver_env(PermissionMode::Standard)))
        .and_then(|mut link| {
            let snapshot = lazy_mcp::capture_snapshot(&mut link);
            drop(link.send);
            let _ = (link.finish)();
            snapshot
        });
    match captured.and_then(|snapshot| {
        serde_json::to_string_pretty(&snapshot.to_document()).map_err(|error| error.to_string())
    }) {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(error) => {
            eprintln!("computer use: {error}");
            1
        }
    }
}

pub fn install() -> i32 {
    let (home, artifact) = match home_and_artifact() {
        Ok(found) => found,
        Err(error) => {
            eprintln!("computer use: {error}");
            return 1;
        }
    };
    let inputs = provision::host_inputs(&home, artifact);
    match provision::install_latest(&inputs) {
        Ok((driver, version)) => {
            println!(
                "cua-driver {version} ready at {} ({})",
                driver.path.display(),
                source_label(&driver)
            );
            0
        }
        Err(error) => {
            eprintln!("computer use: {error}");
            1
        }
    }
}

pub fn doctor() -> i32 {
    match ensure_driver() {
        Ok(driver) => run_driver(
            &driver.path,
            &["doctor"],
            driver_env(PermissionMode::Standard),
            false,
            Some(DRIVER_DOCTOR_BUDGET),
        ),
        Err(error) => {
            eprintln!("computer use: {error}");
            1
        }
    }
}

fn tcc_marker(home: &Path) -> PathBuf {
    home.join(".clud")
        .join("state")
        .join("computer-use")
        .join("tcc-grant-requested-com.taloshq.computer-use")
}

/// macOS cannot grant Accessibility or Screen Recording silently; the user
/// approves once. clud asks once per machine — the marker is written before
/// the request, so a declined or interrupted dialog is never re-raised.
/// `clud computer-use grant` asks again on demand.
fn request_tcc_once_in_background(driver: &Path) {
    let Some(home) = crate::home::user_home() else {
        return;
    };
    let marker = tcc_marker(&home);
    if marker.exists() || write_marker(&marker).is_err() {
        return;
    }
    let driver = driver.to_path_buf();
    std::thread::spawn(move || {
        let env = driver_env(PermissionMode::Standard);
        run_grant(&driver, env, StdinMode::Null)
    });
}

fn write_marker(marker: &Path) -> std::io::Result<()> {
    if let Some(parent) = marker.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(marker, format!("cua-driver {}\n", pin::VERSION))
}

fn run_grant(driver: &Path, env: Vec<(String, String)>, stdin: StdinMode) -> i32 {
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(vec![
            driver.to_string_lossy().into_owned(),
            "permissions".into(),
            "grant".into(),
        ]),
        cwd: None,
        env: Some(env),
        // The background request must not write into the MCP stdout channel.
        capture: matches!(stdin, StdinMode::Null),
        stderr_mode: StderrMode::Pipe,
        stdin_mode: stdin,
        create_process_group: false,
        creationflags: None,
        nice: None,
        address_space_limit_bytes: None,
    });
    if process.start().is_err() {
        return 1;
    }
    match subprocess::wait_or_terminate(&process, PERMISSION_PROMPT_BUDGET) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("[clud] computer use: permission grant wait failed: {error}");
            1
        }
    }
}

pub fn grant() -> i32 {
    if !host::MACOS {
        println!(
            "computer use needs no OS permission grant on this OS; Linux and Windows \
             desktops are reachable without one (see `clud computer-use status`)."
        );
        return 0;
    }
    let driver = match ensure_driver() {
        Ok(driver) => driver,
        Err(error) => {
            eprintln!("computer use: {error}");
            return 1;
        }
    };
    if let Some(home) = crate::home::user_home() {
        let _ = write_marker(&tcc_marker(&home));
    }
    run_grant(
        &driver.path,
        driver_env(PermissionMode::Standard),
        StdinMode::Inherit,
    )
}

fn source_label(driver: &Driver) -> &'static str {
    match driver.source {
        provision::Source::Override => "CLUD_CUA_DRIVER override",
        provision::Source::Managed => "clud managed",
    }
}

/// What `status` reports; serialized as-is for `--json`.
#[derive(Debug, serde::Serialize)]
pub struct Status {
    pub pinned_version: &'static str,
    pub installed_version: Option<String>,
    pub manifest_url: &'static str,
    pub target: Option<&'static str>,
    pub driver: Option<String>,
    pub source: Option<provision::Source>,
    pub problem: Option<String>,
    pub display: DisplayKind,
    pub xauthority_repaired: Option<String>,
    pub native_wayland: bool,
    pub default_permission_mode: PermissionMode,
    pub safe_permission_mode: PermissionMode,
    pub notes: Vec<String>,
}

pub fn collect_status() -> Status {
    let env: Vec<(String, String)> = std::env::vars().collect();
    let display = session_env::display_kind(&env, host::LINUX);
    let probes = session_env::host_probes();
    let child = session_env::child_env(env.clone(), PermissionMode::Standard, host::LINUX, &probes);
    let repaired = session_env::repaired_xauthority(&env, probes.exists, probes.list_runtime_dir);
    let native_wayland = child
        .iter()
        .any(|(key, value)| key == "CUA_DRIVER_RS_ENABLE_WAYLAND" && value == "1");
    let mut status = Status {
        pinned_version: pin::VERSION,
        installed_version: None,
        manifest_url: super::catalog::ONLINE_URL,
        target: pin::for_host().map(|artifact| artifact.target),
        driver: None,
        source: None,
        problem: None,
        display,
        xauthority_repaired: repaired.map(|path| path.display().to_string()),
        native_wayland,
        default_permission_mode: PermissionMode::for_launch(false),
        safe_permission_mode: PermissionMode::for_launch(true),
        notes: display_notes(display),
    };
    fill_resolution(&mut status);
    status
}

fn fill_resolution(status: &mut Status) {
    let (home, artifact) = match home_and_artifact() {
        Ok(found) => found,
        Err(error) => {
            status.problem = Some(error);
            return;
        }
    };
    match provision::resolve(&provision::host_inputs(&home, artifact)) {
        Resolution::Ready(driver) => {
            status.driver = Some(driver.path.display().to_string());
            status.source = Some(driver.source);
            status.installed_version = provision::read_active_record(&home)
                .filter(|record| record.target == artifact.target)
                .map(|record| record.version)
                .or_else(|| Some(pin::VERSION.to_string()));
        }
        Resolution::BadOverride(path) => {
            status.problem = Some(format!(
                "{}={} is not an executable file",
                provision::OVERRIDE_ENV,
                path.display()
            ));
        }
        Resolution::Missing => {
            status.problem = Some("not installed yet; first use downloads it".into());
        }
    }
}

/// The platform caveats an agent must know before relying on a route.
pub fn display_notes(display: DisplayKind) -> Vec<String> {
    let note = |text: &str| text.to_string();
    match display {
        DisplayKind::X11 => vec![note("X11: windows, screenshots and input all work.")],
        DisplayKind::Wayland { xwayland } => {
            let mut notes = vec![note(
                "Wayland: native windows are listed and read through the compositor and \
                 AT-SPI; pixel input into another app's window is refused by most \
                 compositors, and screenshots may need a one-time portal approval.",
            )];
            notes.push(if xwayland {
                note("XWayland apps behave as on X11 (full window capture and input).")
            } else {
                note("No DISPLAY: XWayland apps are not reachable.")
            });
            notes.push(note(
                "Browser work is most reliable through the browser_* tools (CDP), which do \
                 not depend on the display server.",
            ));
            notes
        }
        DisplayKind::Headless => vec![note(
            "No display: only browser_* tools on a driver-owned browser can work; start \
             Xvfb and export DISPLAY for desktop apps.",
        )],
        DisplayKind::Native if host::MACOS => vec![note(
            "macOS: Accessibility and Screen Recording must be approved once for \
             ComputerUse (System Settings > Privacy & Security); run `clud computer-use grant`.",
        )],
        DisplayKind::Native => vec![note(
            "Windows: works in an interactive desktop session, not in Session 0 (services/SSH).",
        )],
    }
}

pub fn status(json: bool) -> i32 {
    let status = collect_status();
    if json {
        match serde_json::to_string_pretty(&status) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("computer use: {error}");
                return 1;
            }
        }
        return 0;
    }
    print_status(&status);
    0
}

fn print_status(status: &Status) {
    println!(
        "cua-driver baseline: {} ({}) | manifest: {}",
        status.pinned_version,
        status.target.unwrap_or("unsupported host"),
        status.manifest_url,
    );
    match (&status.driver, status.source) {
        (Some(path), Some(source)) => println!(
            "driver: {path} ({source:?}, version {})",
            status
                .installed_version
                .as_deref()
                .unwrap_or(status.pinned_version)
        ),
        _ => println!(
            "driver: {}",
            status.problem.as_deref().unwrap_or("unavailable")
        ),
    }
    println!("display: {:?}", status.display);
    if let Some(path) = &status.xauthority_repaired {
        println!("xauthority: inherited path is stale; the driver uses {path}");
    }
    if status.native_wayland {
        println!("wayland: native backend on (CLUD_CUA_NATIVE_WAYLAND=0 turns it off)");
    }
    println!(
        "permission mode: {} by default, {} under --safe; Claude never prompts for mcp__cua__*",
        status.default_permission_mode.as_str(),
        status.safe_permission_mode.as_str()
    );
    for note in &status.notes {
        println!("note: {note}");
    }
}
