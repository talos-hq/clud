//! `clud mcp serve [--stdio]` (#2981): stable stdio MCP entrypoint for external
//! hosts (Hermes, Claude Desktop, Cursor, etc.).
//!
//! External hosts point at one stable command (`clud mcp serve --stdio`)
//! instead of pinning a separate Python venv. When a newer live daemon is
//! already running, this entrypoint delegates `mcp serve --stdio` to the
//! running daemon's own pinned binary so the bridge and daemon versions always
//! match without restarting or downgrading the daemon.
//!
//! Stdout is exclusively reserved for MCP JSON-RPC frames on the live path;
//! every diagnostic notice or error goes to stderr.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use running_process::{CommandSpec, NativeProcess, ProcessConfig, StderrMode, StdinMode};

use crate::args::{Args, McpSubcommand};
use crate::command::mcp_config::{bridge_python, unpack_bridge, BRIDGE_MCP_REQUIREMENT};
use crate::daemon::{
    compare_versions_pair, probe_live_daemon_binary, resolve_state_dir, LiveDaemonBinary,
    ENV_STATE_DIR,
};

/// Loop guard preventing a delegated `clud mcp serve` from delegating again.
pub const DELEGATED_ENV: &str = "CLUD_MCP_SERVE_DELEGATED";

/// How `clud mcp serve` executes the Python MCP bridge when running locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeMode {
    /// Sibling `python` inside a PEP 405 virtual environment (`pyvenv.cfg`).
    SiblingVenvPython,
    /// Embedded bridge sources unpacked under `<state_root>/mcp-bridge/<ver>`
    /// and launched through `uv`.
    UvEmbedded,
    /// Sibling `python` beside `clud` when `uv` is unavailable.
    SiblingPythonFallback,
}

impl BridgeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SiblingVenvPython => "sibling_venv_python",
            Self::UvEmbedded => "uv_embedded",
            Self::SiblingPythonFallback => "sibling_python_fallback",
        }
    }
}

/// Inputs to [`resolve_plan`], isolated from host globals for deterministic tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveInput {
    pub current_exe: PathBuf,
    pub current_version: String,
    pub explicit_state_dir: Option<PathBuf>,
    pub state_root: PathBuf,
    pub path_env: String,
    pub live_daemon: Option<LiveDaemonBinary>,
    pub already_delegated: bool,
    pub dry_run: bool,
}

/// Resolved launch plan for `clud mcp serve --stdio`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpServePlan {
    /// A newer live daemon is running and its executable exists on disk:
    /// hand off `mcp serve --stdio` to that binary so bridge == daemon.
    DelegateToDaemon {
        daemon_exe: PathBuf,
        daemon_version: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
    /// Serve the MCP bridge from this binary's matching Python code.
    RunBridge {
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
        mode: BridgeMode,
    },
}

/// Dispatch `clud mcp <subcommand>`.
pub fn run_command(args: &Args, subcommand: &McpSubcommand) -> i32 {
    if !args.passthrough.is_empty() {
        eprintln!("mcp accepts no passthrough arguments");
        return 2;
    }
    match subcommand {
        McpSubcommand::Serve { stdio: _ } => run_serve(args),
    }
}

fn run_serve(args: &Args) -> i32 {
    let Ok(current_exe) = std::env::current_exe() else {
        eprintln!("[clud] mcp serve: cannot resolve the running executable");
        return 1;
    };
    let current_exe = current_exe.canonicalize().unwrap_or(current_exe);
    let state_dir = resolve_state_dir(args);
    let state_root = crate::home::user_home()
        .map(|home| home.join(".clud").join("state"))
        .unwrap_or_else(|| state_dir.clone());
    let versions_root = state_root.join("versions");
    let live_daemon = probe_live_daemon_binary(&state_dir, Some(&versions_root));
    let input = ResolveInput {
        current_exe,
        current_version: env!("CARGO_PKG_VERSION").to_string(),
        explicit_state_dir: args.daemon_state_dir.clone(),
        state_root,
        path_env: std::env::var("PATH").unwrap_or_default(),
        live_daemon,
        already_delegated: std::env::var_os(DELEGATED_ENV).is_some_and(|v| v == "1"),
        dry_run: args.dry_run,
    };
    let plan = match resolve_plan(&input) {
        Ok(plan) => plan,
        Err(error) => {
            eprintln!("[clud] mcp serve: {error}");
            return 1;
        }
    };
    if args.dry_run {
        println!("{}", render_dry_run_json(&input, &plan));
        return 0;
    }
    execute_plan(&plan)
}

/// Resolve whether to delegate to a newer live daemon or run this binary's bridge.
pub fn resolve_plan(input: &ResolveInput) -> Result<McpServePlan, String> {
    if let Some(daemon) = &input.live_daemon {
        if let Some(plan) = check_live_daemon_delegation(input, daemon)? {
            return Ok(plan);
        }
    }
    resolve_local_bridge(input)
}

fn check_live_daemon_delegation(
    input: &ResolveInput,
    daemon: &LiveDaemonBinary,
) -> Result<Option<McpServePlan>, String> {
    let Some(running) = daemon.version.as_deref() else {
        return Ok(None);
    };
    match compare_versions_pair(running, &input.current_version) {
        Some(Ordering::Equal | Ordering::Less) => Ok(None),
        Some(Ordering::Greater) => {
            if !input.already_delegated {
                if let Some(daemon_exe) = daemon
                    .executable
                    .as_ref()
                    .filter(|exe| !same_file(exe, &input.current_exe))
                {
                    return Ok(Some(build_delegation_plan(input, daemon_exe, running)));
                }
            }
            Err(format!(
                "daemon pid {} runs version {running}, newer than this clud {}, and its \
                 executable could not be resolved for delegation; upgrade `clud` on PATH or \
                 point your MCP host at the newer `clud mcp serve --stdio` (do not restart \
                 the daemon from this older clud, which would downgrade it)",
                daemon.pid, input.current_version
            ))
        }
        None => Err(format!(
            "daemon pid {} runs version {running}, which clud {} cannot compare; run \
             `clud daemon restart` to replace it",
            daemon.pid, input.current_version
        )),
    }
}

fn build_delegation_plan(
    input: &ResolveInput,
    daemon_exe: &Path,
    running_version: &str,
) -> McpServePlan {
    let mut args = vec![
        "mcp".to_string(),
        "serve".to_string(),
        "--stdio".to_string(),
    ];
    let mut env = vec![
        (DELEGATED_ENV.to_string(), "1".to_string()),
        (
            "CLUD_BIN".to_string(),
            daemon_exe.to_string_lossy().into_owned(),
        ),
    ];
    if let Some(state_dir) = &input.explicit_state_dir {
        let state = state_dir.to_string_lossy().into_owned();
        args.push("--daemon-state-dir".to_string());
        args.push(state.clone());
        env.push((ENV_STATE_DIR.to_string(), state));
    }
    McpServePlan::DelegateToDaemon {
        daemon_exe: daemon_exe.to_path_buf(),
        daemon_version: running_version.to_string(),
        args,
        env,
    }
}

fn resolve_local_bridge(input: &ResolveInput) -> Result<McpServePlan, String> {
    let exe_dir = input.current_exe.parent().ok_or_else(|| {
        format!(
            "executable {} has no parent dir",
            input.current_exe.display()
        )
    })?;
    let sibling_python = bridge_python(exe_dir);
    if is_venv_bin_dir(exe_dir) {
        if let Some(python) = sibling_python {
            return Ok(python_bridge_plan(
                input,
                &python,
                BridgeMode::SiblingVenvPython,
            ));
        }
    }
    let uv = crate::shim_uv::discover_uv(&input.path_env, &input.state_root).or_else(|| {
        // Someone asked for the bridge by name, so install what it needs.
        (!input.dry_run && sibling_python.is_none())
            .then(|| crate::uv_install::ensure(&input.state_root))
            .flatten()
    });
    if let Some(uv) = uv {
        let package_root = if input.dry_run {
            input
                .state_root
                .join("mcp-bridge")
                .join(&input.current_version)
        } else {
            unpack_bridge(&input.state_root)
                .map_err(|error| format!("cannot unpack bundled MCP bridge: {error}"))?
        };
        return Ok(uv_bridge_plan(input, &uv, &package_root));
    }
    if let Some(python) = sibling_python {
        return Ok(python_bridge_plan(
            input,
            &python,
            BridgeMode::SiblingPythonFallback,
        ));
    }
    Err(format!(
        "no Python venv beside {} and no usable `uv` found to run the bundled MCP bridge; \
         install uv (https://docs.astral.sh/uv/getting-started/installation/) and retry",
        exe_dir.display()
    ))
}

fn is_venv_bin_dir(exe_dir: &Path) -> bool {
    exe_dir
        .parent()
        .is_some_and(|venv_root| venv_root.join("pyvenv.cfg").is_file())
}

fn python_bridge_plan(input: &ResolveInput, python: &Path, mode: BridgeMode) -> McpServePlan {
    let mut env = vec![(
        "CLUD_BIN".to_string(),
        input.current_exe.to_string_lossy().into_owned(),
    )];
    if let Some(state_dir) = &input.explicit_state_dir {
        env.push((
            ENV_STATE_DIR.to_string(),
            state_dir.to_string_lossy().into_owned(),
        ));
    }
    McpServePlan::RunBridge {
        command: python.to_string_lossy().into_owned(),
        args: vec!["-m".to_string(), "clud.mcp_server".to_string()],
        env,
        mode,
    }
}

fn uv_bridge_plan(input: &ResolveInput, uv: &Path, package_root: &Path) -> McpServePlan {
    let mut env = vec![
        (
            "PYTHONPATH".to_string(),
            package_root.to_string_lossy().into_owned(),
        ),
        (
            "CLUD_BIN".to_string(),
            input.current_exe.to_string_lossy().into_owned(),
        ),
    ];
    if let Some(state_dir) = &input.explicit_state_dir {
        env.push((
            ENV_STATE_DIR.to_string(),
            state_dir.to_string_lossy().into_owned(),
        ));
    }
    McpServePlan::RunBridge {
        command: uv.to_string_lossy().into_owned(),
        args: vec![
            "run".to_string(),
            "--no-project".to_string(),
            "--python".to_string(),
            ">=3.11".to_string(),
            "--with".to_string(),
            BRIDGE_MCP_REQUIREMENT.to_string(),
            "python".to_string(),
            "-P".to_string(),
            "-m".to_string(),
            "clud.mcp_server".to_string(),
        ],
        env,
        mode: BridgeMode::UvEmbedded,
    }
}

fn same_file(left: &Path, right: &Path) -> bool {
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => left == right,
    }
}

fn merged_env(overrides: &[(String, String)]) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    for (key, value) in overrides {
        env.retain(|(existing, _)| !existing.eq_ignore_ascii_case(key));
        env.push((key.clone(), value.clone()));
    }
    env
}

fn execute_plan(plan: &McpServePlan) -> i32 {
    let (command, args, overrides) = match plan {
        McpServePlan::DelegateToDaemon {
            daemon_exe,
            daemon_version,
            args,
            env,
        } => {
            eprintln!(
                "[clud] mcp serve: delegating to running daemon {daemon_version} ({})",
                daemon_exe.display()
            );
            (daemon_exe.to_string_lossy().into_owned(), args, env)
        }
        McpServePlan::RunBridge {
            command, args, env, ..
        } => (command.clone(), args, env),
    };
    run_stdio_child(&command, args, merged_env(overrides))
}

fn run_stdio_child(command: &str, args: &[String], env: Vec<(String, String)>) -> i32 {
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(command.to_string());
    argv.extend(args.iter().cloned());
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(argv),
        cwd: None,
        env: Some(env),
        capture: false,
        stderr_mode: StderrMode::Pipe,
        stdin_mode: StdinMode::Inherit,
        create_process_group: false,
        creationflags: crate::win_creation_flags::invisible_helper_creationflags(),
        nice: None,
        address_space_limit_bytes: None,
    });
    if let Err(error) = process.start() {
        eprintln!("[clud] mcp serve: cannot start `{command}`: {error}");
        return 1;
    }
    // The proxied MCP server lives as long as its client; observe its exit
    // in bounded intervals rather than an untimed wait (#3213).
    crate::subprocess::wait_for_subprocess_exit(&process, std::time::Duration::from_secs(1))
        .unwrap_or(1)
}

fn env_json(env: &[(String, String)]) -> serde_json::Map<String, serde_json::Value> {
    env.iter()
        .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
        .collect()
}

/// Render the resolved plan as JSON for `--dry-run`.
pub fn render_dry_run_json(input: &ResolveInput, plan: &McpServePlan) -> serde_json::Value {
    match plan {
        McpServePlan::DelegateToDaemon {
            daemon_exe,
            daemon_version,
            args,
            env,
        } => serde_json::json!({
            "action": "delegate_to_daemon",
            "transport": "stdio",
            "current_version": input.current_version,
            "daemon_version": daemon_version,
            "command": daemon_exe.to_string_lossy(),
            "args": args,
            "env": env_json(env),
        }),
        McpServePlan::RunBridge {
            command,
            args,
            env,
            mode,
        } => serde_json::json!({
            "action": "run_bridge",
            "transport": "stdio",
            "mode": mode.as_str(),
            "current_version": input.current_version,
            "daemon_version": input.live_daemon.as_ref().and_then(|d| d.version.as_deref()),
            "command": command,
            "args": args,
            "env": env_json(env),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::platform::fs::TemporaryDirectory;

    fn fake_uv_dir(dir: &Path) -> String {
        let name = if crate::platform::host::WINDOWS {
            "uv.exe"
        } else {
            "uv"
        };
        let uv = dir.join(name);
        std::fs::write(&uv, b"").unwrap();
        crate::platform::shim_fs::set_mode(&uv, 0o755).unwrap();
        dir.to_string_lossy().into_owned()
    }

    fn python_name() -> &'static str {
        if crate::platform::host::WINDOWS {
            "python.exe"
        } else {
            "python"
        }
    }

    #[test]
    fn newer_live_daemon_delegates_to_daemon_executable() {
        let tmp = TemporaryDirectory::new().unwrap();
        let current_exe = tmp.path().join("old").join("clud");
        let daemon_exe = tmp.path().join("newer").join("clud");
        std::fs::create_dir_all(current_exe.parent().unwrap()).unwrap();
        std::fs::create_dir_all(daemon_exe.parent().unwrap()).unwrap();
        std::fs::write(&current_exe, b"old").unwrap();
        std::fs::write(&daemon_exe, b"new").unwrap();
        let state = tmp.path().join("state");

        let plan = resolve_plan(&ResolveInput {
            current_exe,
            current_version: "2.8.65".into(),
            explicit_state_dir: Some(state.clone()),
            state_root: state.clone(),
            path_env: String::new(),
            live_daemon: Some(LiveDaemonBinary {
                pid: 4242,
                version: Some("2.8.71".into()),
                executable: Some(daemon_exe.clone()),
            }),
            already_delegated: false,
            dry_run: true,
        })
        .expect("delegates to newer daemon");

        match plan {
            McpServePlan::DelegateToDaemon {
                daemon_exe: target,
                daemon_version,
                args,
                env,
            } => {
                assert_eq!(target, daemon_exe);
                assert_eq!(daemon_version, "2.8.71");
                assert_eq!(
                    args,
                    vec![
                        "mcp",
                        "serve",
                        "--stdio",
                        "--daemon-state-dir",
                        &state.to_string_lossy()
                    ]
                );
                assert!(env.contains(&(DELEGATED_ENV.into(), "1".into())));
                assert!(env.contains(&("CLUD_BIN".into(), daemon_exe.to_string_lossy().into())));
            }
            other => panic!("expected delegation, got {other:?}"),
        }
    }

    #[test]
    fn newer_live_daemon_without_executable_fails_with_remediation_without_downgrade() {
        let tmp = TemporaryDirectory::new().unwrap();
        let current_exe = tmp.path().join("clud");
        std::fs::write(&current_exe, b"old").unwrap();

        let err = resolve_plan(&ResolveInput {
            current_exe,
            current_version: "2.8.65".into(),
            explicit_state_dir: None,
            state_root: tmp.path().join("state"),
            path_env: String::new(),
            live_daemon: Some(LiveDaemonBinary {
                pid: 982158,
                version: Some("2.8.71".into()),
                executable: None,
            }),
            already_delegated: false,
            dry_run: false,
        })
        .expect_err("must refuse newer daemon when executable is missing");

        assert!(err.contains("2.8.71"), "{err}");
        assert!(err.contains("2.8.65"), "{err}");
        assert!(err.contains("clud mcp serve --stdio"), "{err}");
        assert!(err.contains("do not restart"), "{err}");
    }

    #[test]
    fn delegation_loop_guard_prevents_recursive_reexec() {
        let tmp = TemporaryDirectory::new().unwrap();
        let current_exe = tmp.path().join("old").join("clud");
        let daemon_exe = tmp.path().join("newer").join("clud");
        std::fs::create_dir_all(current_exe.parent().unwrap()).unwrap();
        std::fs::create_dir_all(daemon_exe.parent().unwrap()).unwrap();
        std::fs::write(&current_exe, b"old").unwrap();
        std::fs::write(&daemon_exe, b"new").unwrap();

        let err = resolve_plan(&ResolveInput {
            current_exe,
            current_version: "2.8.65".into(),
            explicit_state_dir: None,
            state_root: tmp.path().join("state"),
            path_env: String::new(),
            live_daemon: Some(LiveDaemonBinary {
                pid: 99,
                version: Some("2.8.71".into()),
                executable: Some(daemon_exe),
            }),
            already_delegated: true,
            dry_run: false,
        })
        .expect_err("loop guard must stop second delegation");
        assert!(err.contains("2.8.71"), "{err}");
    }

    #[test]
    fn venv_install_prefers_sibling_python_and_pins_clud_bin() {
        let tmp = TemporaryDirectory::new().unwrap();
        let venv = tmp.path().join("venv");
        let bin = venv.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(venv.join("pyvenv.cfg"), b"home = /usr/bin\n").unwrap();
        let current_exe = bin.join("clud");
        let py = bin.join(python_name());
        std::fs::write(&current_exe, b"clud").unwrap();
        std::fs::write(&py, b"py").unwrap();
        let uv_dir = TemporaryDirectory::new().unwrap();

        let plan = resolve_plan(&ResolveInput {
            current_exe: current_exe.clone(),
            current_version: "2.8.71".into(),
            explicit_state_dir: None,
            state_root: tmp.path().join("state"),
            path_env: fake_uv_dir(uv_dir.path()),
            live_daemon: None,
            already_delegated: false,
            dry_run: false,
        })
        .expect("venv bridge plan");

        match plan {
            McpServePlan::RunBridge {
                command,
                args,
                env,
                mode,
            } => {
                assert_eq!(mode, BridgeMode::SiblingVenvPython);
                assert_eq!(command, py.to_string_lossy());
                assert_eq!(args, vec!["-m", "clud.mcp_server"]);
                assert!(env.contains(&("CLUD_BIN".into(), current_exe.to_string_lossy().into())));
            }
            other => panic!("expected RunBridge, got {other:?}"),
        }
    }

    #[test]
    fn native_install_ignores_non_venv_system_python_and_uses_uv_embedded_bridge() {
        let tmp = TemporaryDirectory::new().unwrap();
        // Simulate /usr/bin containing both `clud` and system `python` (no pyvenv.cfg).
        let usr_bin = tmp.path().join("usr").join("bin");
        std::fs::create_dir_all(&usr_bin).unwrap();
        let current_exe = usr_bin.join("clud");
        std::fs::write(&current_exe, b"clud").unwrap();
        std::fs::write(usr_bin.join(python_name()), b"system-py").unwrap();
        let uv_dir = TemporaryDirectory::new().unwrap();
        let state = tmp.path().join("state");

        // Dry-run must NOT create or write files under state.
        let dry = resolve_plan(&ResolveInput {
            current_exe: current_exe.clone(),
            current_version: "2.8.71".into(),
            explicit_state_dir: None,
            state_root: state.clone(),
            path_env: fake_uv_dir(uv_dir.path()),
            live_daemon: None,
            already_delegated: false,
            dry_run: true,
        })
        .expect("dry-run uv bridge");
        assert!(!state.exists(), "dry-run must not write state");
        match dry {
            McpServePlan::RunBridge { mode, .. } => assert_eq!(mode, BridgeMode::UvEmbedded),
            other => panic!("expected UvEmbedded, got {other:?}"),
        }

        // Live run unpacks embedded bridge sources and pins CLUD_BIN.
        let live = resolve_plan(&ResolveInput {
            current_exe: current_exe.clone(),
            current_version: env!("CARGO_PKG_VERSION").into(),
            explicit_state_dir: None,
            state_root: state.clone(),
            path_env: fake_uv_dir(uv_dir.path()),
            live_daemon: None,
            already_delegated: false,
            dry_run: false,
        })
        .expect("live uv bridge");
        match live {
            McpServePlan::RunBridge {
                command,
                args,
                env,
                mode,
            } => {
                assert_eq!(mode, BridgeMode::UvEmbedded);
                assert!(command.contains("uv"), "{command}");
                assert_eq!(&args[args.len() - 2..], ["-m", "clud.mcp_server"]);
                let py_path = env
                    .iter()
                    .find(|(k, _)| k == "PYTHONPATH")
                    .map(|(_, v)| PathBuf::from(v))
                    .expect("PYTHONPATH set");
                assert!(py_path.join("clud").join("mcp_server.py").is_file());
                assert!(env.contains(&("CLUD_BIN".into(), current_exe.to_string_lossy().into())));
            }
            other => panic!("expected UvEmbedded, got {other:?}"),
        }
    }

    #[test]
    fn equal_or_older_daemon_runs_local_bridge_without_delegation() {
        let tmp = TemporaryDirectory::new().unwrap();
        let current_exe = tmp.path().join("new").join("clud");
        let daemon_exe = tmp.path().join("old").join("clud");
        std::fs::create_dir_all(current_exe.parent().unwrap()).unwrap();
        std::fs::create_dir_all(daemon_exe.parent().unwrap()).unwrap();
        std::fs::write(&current_exe, b"new").unwrap();
        std::fs::write(&daemon_exe, b"old").unwrap();
        let uv_dir = TemporaryDirectory::new().unwrap();

        for daemon_ver in ["2.8.71", "2.8.65"] {
            let plan = resolve_plan(&ResolveInput {
                current_exe: current_exe.clone(),
                current_version: "2.8.71".into(),
                explicit_state_dir: None,
                state_root: tmp.path().join("state"),
                path_env: fake_uv_dir(uv_dir.path()),
                live_daemon: Some(LiveDaemonBinary {
                    pid: 55,
                    version: Some(daemon_ver.into()),
                    executable: Some(daemon_exe.clone()),
                }),
                already_delegated: false,
                dry_run: true,
            })
            .expect("runs local bridge");
            assert!(
                matches!(plan, McpServePlan::RunBridge { .. }),
                "daemon {daemon_ver} should not delegate"
            );
        }
    }
}
