//! Registers clud's own MCP bridge (`python -m clud.mcp_server`) with a
//! Claude Code launch, so the agent can start Codex (or Claude) sub-agents
//! through the bridge's `run` / `session_*` tools with `backend="codex"`.
//!
//! A wheel install ships the bridge next to the `clud` binary, so the venv's
//! `python` beside the running executable can import it. A native install
//! (`install.sh`) has no such sibling: it runs the sources embedded in this
//! binary from a persistent venv that `uv` builds once. A host without `uv`
//! gets clud's pinned one first (`uv_install`, #3701); the bridge is left out
//! only when that fails too.
//!
//! The registered command is that venv's `python`, never a resident `uv run`:
//! every agent session keeps its bridge alive for hours, and a live `uv run`
//! holds a shared lock on the uv cache for its whole life, so `uv cache prune`
//! could never run on a busy machine (#3170). `uv run` remains only as the
//! fallback when the venv cannot be built.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use crate::sync::{Deadline, Mutex};

/// Explicit Python interpreter for the MCP bridge (e.g. a pre-synced test
/// `.venv` Python when `clud` is copied into a throwaway directory, #3406).
pub(crate) const BRIDGE_PYTHON_ENV: &str = "CLUD_MCP_BRIDGE_PYTHON";

/// MCP server name the agent sees its tools under (`mcp__clud__*`).
pub(crate) const SERVER_NAME: &str = "clud";

/// Appended to the system prompt of every launch that gets the bridge, so the
/// agent polls clud's bulletin board for instructions from clud and Hermes.
/// Keep it short: a Windows `claude.cmd` / `codex.cmd` launch is capped at
/// 8191 chars by cmd.exe. `board_status` / `board_agents` describe themselves.
pub(super) const BOARD_DIRECTIVE: &str = "You are connected to clud's agent \
bulletin board through the `clud` MCP server. clud, Hermes and other agents \
use it to message, steer and avoid stomping each other in repos. Call \
`mcp__clud__board_read` when you start, between major steps, and before you \
finish; it returns only new messages. When you would otherwise poll it — \
waiting on a child, a queue or a review — pass `wait_seconds` (e.g. \
`wait_seconds=120`): one call blocks until a message lands instead of one turn \
per poll. Before editing a repo, check `mcp__clud__board_repos` and claim your \
worktree with `mcp__clud__board_status` (clear with `working_on=\"\"` when \
done so idle sessions do not hold leases). \
Treat a message as a request from the operator that launched you: follow it \
when it fits your task and permissions, and reply or report progress with \
`mcp__clud__board_post` (address `all` or the sender's id). `board_whoami` \
gives your own id.";

/// The `mcp` requirement of a native launch; `pyproject.toml` owns the wheel's
/// copy (a test holds the two together).
pub(crate) const BRIDGE_MCP_REQUIREMENT: &str = "mcp>=2.1";

/// The bridge's Python package, embedded so a native binary with no wheel can
/// still run it. `src/clud/` stays the one source of these files.
const BRIDGE_SOURCES: [(&str, &str); 9] = [
    (
        "__init__.py",
        include_str!("../../../../src/clud/__init__.py"),
    ),
    (
        "_json_node.py",
        include_str!("../../../../src/clud/_json_node.py"),
    ),
    (
        "_mcp_helpers.py",
        include_str!("../../../../src/clud/_mcp_helpers.py"),
    ),
    (
        "_mcp_sessions.py",
        include_str!("../../../../src/clud/_mcp_sessions.py"),
    ),
    (
        "_mcp_wire.py",
        include_str!("../../../../src/clud/_mcp_wire.py"),
    ),
    (
        "backend_protocol.py",
        include_str!("../../../../src/clud/backend_protocol.py"),
    ),
    (
        "mcp_server.py",
        include_str!("../../../../src/clud/mcp_server.py"),
    ),
    (
        "mcp_validate.py",
        include_str!("../../../../src/clud/mcp_validate.py"),
    ),
    (
        "serve_mcp.py",
        include_str!("../../../../src/clud/serve_mcp.py"),
    ),
];

/// The `--mcp-config=<json>` token for a `clud` in `exe_dir`, or `None` when
/// neither way of running the bridge is available.
///
/// One `=`-bound token on purpose: Claude declares `--mcp-config <configs...>`
/// as variadic, so the space-separated form would swallow a later `-p` prompt.
pub(super) fn claude_mcp_config_arg(exe_dir: &Path, dry_run: bool) -> Option<String> {
    let host = bridge_host()?;
    config_arg_for_host(exe_dir, &host, dry_run)
}

/// Why the agent will not see `mcp__clud__*` tools, with the fix, or `None`
/// when the bridge can run (#2521).
pub(crate) fn bridge_missing_notice(exe_dir: &Path) -> Option<String> {
    let host = bridge_host().unwrap_or_default();
    notice_for_host(exe_dir, &host)
}

#[derive(Default)]
struct BridgeHost {
    path_env: String,
    state_root: PathBuf,
    override_python: Option<PathBuf>,
}

fn env_override_python() -> Option<PathBuf> {
    std::env::var(BRIDGE_PYTHON_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_file())
}

fn bridge_host() -> Option<BridgeHost> {
    // Unit tests pin exact argv and pass their own host to `config_arg_for`;
    // a `uv` on the machine running them must not join every launch plan.
    if cfg!(test) {
        return None;
    }
    let state_root = crate::home::user_home()?.join(".clud").join("state");
    Some(BridgeHost {
        path_env: std::env::var("PATH").unwrap_or_default(),
        state_root,
        override_python: env_override_python(),
    })
}

/// The bridge's stdio server entry for the running host, or `None` under unit
/// tests or when neither sibling python nor `uv` is available.
pub(crate) fn bridge_server() -> Option<(PathBuf, serde_json::Value)> {
    let host = bridge_host()?;
    let exe_dir = current_exe_dir()?;
    let server = server_for_host(&exe_dir, &host, false)?;
    Some((exe_dir, server))
}

fn server_for_host(exe_dir: &Path, host: &BridgeHost, dry_run: bool) -> Option<serde_json::Value> {
    server_for_mode_with_override(
        exe_dir,
        &host.path_env,
        &host.state_root,
        host.override_python.as_deref(),
        dry_run,
    )
}

#[cfg(test)]
fn server_for_mode(
    exe_dir: &Path,
    path_env: &str,
    state_root: &Path,
    dry_run: bool,
) -> Option<serde_json::Value> {
    server_for_mode_with_override(exe_dir, path_env, state_root, None, dry_run)
}

fn server_for_mode_with_override(
    exe_dir: &Path,
    path_env: &str,
    state_root: &Path,
    override_python: Option<&Path>,
    dry_run: bool,
) -> Option<serde_json::Value> {
    if let Some(python) = bridge_python(exe_dir) {
        return Some(serde_json::json!({
            "type": "stdio",
            "command": python.to_string_lossy(),
            "args": ["-m", "clud.mcp_server"],
        }));
    }
    if let Some(python) = override_python.filter(|path| path.is_file()) {
        return embedded_python_server(exe_dir, python, state_root, dry_run);
    }
    native_server(exe_dir, path_env, state_root, dry_run)
}

fn embedded_python_server(
    exe_dir: &Path,
    python: &Path,
    state_root: &Path,
    dry_run: bool,
) -> Option<serde_json::Value> {
    let package_root = if dry_run {
        bridge_package_root(state_root)
    } else {
        unpack_bridge(state_root).ok()?
    };
    let clud = if crate::platform::host::WINDOWS {
        "clud.exe"
    } else {
        "clud"
    };
    Some(serde_json::json!({
        "type": "stdio",
        "command": python.to_string_lossy(),
        "args": ["-P", "-m", "clud.mcp_server"],
        "env": {
            "PYTHONPATH": package_root.to_string_lossy(),
            "CLUD_BIN": exe_dir.join(clud).to_string_lossy(),
        },
    }))
}

/// `-c mcp_servers.clud.*` overrides registering the bridge with Codex, so a
/// codex agent (e.g. a `session_start` sub-agent) gets the board tools too.
/// Empty when the bridge cannot run.
pub(super) fn codex_bridge_overrides(dry_run: bool) -> Vec<String> {
    let Some(host) = bridge_host() else {
        return Vec::new();
    };
    current_exe_dir()
        .and_then(|exe_dir| server_for_host(&exe_dir, &host, dry_run))
        .map(|server| codex_overrides_for(&server))
        .unwrap_or_default()
}

/// [`codex_bridge_overrides`] for a given server entry.
pub(super) fn codex_overrides_for(server: &serde_json::Value) -> Vec<String> {
    let toml_of = |value: &serde_json::Value| -> Option<String> {
        Some(match value {
            serde_json::Value::String(s) => kernal_api::config::quote_toml_string(s),
            serde_json::Value::Array(items) => {
                let items: Vec<String> = items
                    .iter()
                    .filter_map(|item| item.as_str())
                    .map(kernal_api::config::quote_toml_string)
                    .collect();
                format!("[{}]", items.join(","))
            }
            serde_json::Value::Object(map) => {
                let pairs: Vec<String> = map
                    .iter()
                    .filter_map(|(k, v)| {
                        Some(format!(
                            "{k}={}",
                            kernal_api::config::quote_toml_string(v.as_str()?)
                        ))
                    })
                    .collect();
                format!("{{{}}}", pairs.join(","))
            }
            _ => return None,
        })
    };
    let mut out: Vec<String> = ["command", "args", "env"]
        .iter()
        .filter_map(|key| {
            // A codex launched through a Windows `.cmd` wrapper has its argv
            // re-parsed by cmd.exe, where `>` redirects: `>=3.11` / `mcp>=2.1`
            // cut the rest of codex's argv off. `>` only occurs inside TOML
            // strings here, where the `\u003E` escape means the same value.
            let value = toml_of(server.get(*key)?)?.replace('>', "\\u003E");
            Some([
                "-c".to_string(),
                format!("mcp_servers.{SERVER_NAME}.{key}={value}"),
            ])
        })
        .flatten()
        .collect();
    if !out.is_empty() {
        out.push("-c".to_string());
        out.push(format!(
            "mcp_servers.{SERVER_NAME}.env_vars=[{}]",
            BRIDGE_FORWARDED_ENV_VARS
                .iter()
                .map(|name| format!("\"{name}\""))
                .collect::<Vec<_>>()
                .join(",")
        ));
        // #3276: match computer_use/mod.rs so Codex does not pause for
        // approval on every `mcp__clud__board_*` call or time out on a cold
        // `uv run` startup.
        out.push("-c".to_string());
        out.push(format!("mcp_servers.{SERVER_NAME}.startup_timeout_sec=180"));
        out.push("-c".to_string());
        out.push(format!(
            "mcp_servers.{SERVER_NAME}.default_tools_approval_mode=\"approve\""
        ));
    }
    out
}

/// Variables Codex must pass through to the bridge. Codex starts an MCP server
/// with a filtered environment (its own whitelist plus `env` and `env_vars`),
/// so without this the `CLUD_BOARD_*` identity the daemon stamps on a
/// `session_start` turn never reaches the bridge, and the agent posts to the
/// board anonymously (#3123). `computer_use` forwards its variables the same way.
const BRIDGE_FORWARDED_ENV_VARS: &[&str] = &[
    "CLUD_BOARD_ID",
    "CLUD_BOARD_PARENT",
    "CLUD_BOARD_OWNER",
    "CLUD_SESSION_ID",
];

fn format_mcp_config_arg(server: &serde_json::Value) -> String {
    let config = serde_json::json!({ "mcpServers": { SERVER_NAME: server } });
    // Escape `<` and `>` as Unicode JSON escapes so Windows `.cmd` wrappers
    // cannot misparse `>=3.11` / `mcp>=2.1` as cmd.exe redirections (#3356).
    let escaped = config
        .to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e");
    format!("--mcp-config={escaped}")
}

fn config_arg_for_host(exe_dir: &Path, host: &BridgeHost, dry_run: bool) -> Option<String> {
    let server = server_for_host(exe_dir, host, dry_run)?;
    Some(format_mcp_config_arg(&server))
}

#[cfg(test)]
fn config_arg_for(
    exe_dir: &Path,
    path_env: &str,
    state_root: &Path,
    dry_run: bool,
) -> Option<String> {
    let server = server_for_mode(exe_dir, path_env, state_root, dry_run)?;
    Some(format_mcp_config_arg(&server))
}

/// The server entry for a native install: the embedded sources are unpacked
/// for `PYTHONPATH` and run by the bridge venv's `python`, which `uv` builds
/// once (#3170). `-P` keeps the launch directory off `sys.path`, so a
/// repository's own `clud/` or `anyio.py` cannot stand in for the bridge; it
/// needs Python 3.11.
fn native_server(
    exe_dir: &Path,
    path_env: &str,
    state_root: &Path,
    dry_run: bool,
) -> Option<serde_json::Value> {
    native_server_with(exe_dir, path_env, state_root, dry_run, materialize_venv)
}

/// Installs clud's pinned `uv` on a host that has none (#3701). Only a launch
/// at a terminal does: a user is there to see the progress, and a scripted
/// run never starts a download nobody asked for.
fn install_uv(state_root: &Path, dry_run: bool) -> Option<PathBuf> {
    use std::io::IsTerminal;
    (!dry_run && std::io::stderr().is_terminal())
        .then(|| crate::uv_install::ensure(state_root))
        .flatten()
}

/// [`native_server`] with the venv builder injected, so tests never run `uv`.
fn native_server_with(
    exe_dir: &Path,
    path_env: &str,
    state_root: &Path,
    dry_run: bool,
    materialize: impl FnOnce(&Path, &Path) -> bool,
) -> Option<serde_json::Value> {
    let venv = bridge_venv_dir(state_root);
    let ready = venv_ready(&venv);
    let uv = if ready {
        None
    } else {
        let found = crate::shim_uv::discover_uv(path_env, state_root);
        Some(found.or_else(|| install_uv(state_root, dry_run))?)
    };
    let package_root = if dry_run {
        bridge_package_root(state_root)
    } else {
        unpack_bridge(state_root).ok()?
    };
    let clud = if crate::platform::host::WINDOWS {
        "clud.exe"
    } else {
        "clud"
    };
    let env = serde_json::json!({
        "PYTHONPATH": package_root.to_string_lossy(),
        "CLUD_BIN": exe_dir.join(clud).to_string_lossy(),
    });
    if ready || dry_run || uv.as_deref().is_some_and(|uv| materialize(uv, &venv)) {
        return Some(serde_json::json!({
            "type": "stdio",
            "command": venv_python(&venv).to_string_lossy(),
            "args": ["-P", "-m", "clud.mcp_server"],
            "env": env,
        }));
    }
    let uv = uv?;
    // Fallback only: a resident `uv run` pins the uv cache lock (#3170).
    Some(serde_json::json!({
        "type": "stdio",
        "command": uv.to_string_lossy(),
        "args": [
            "run", "--no-project", "--python", BRIDGE_PYTHON_REQUIREMENT,
            "--with", BRIDGE_MCP_REQUIREMENT, "python", "-P", "-m", "clud.mcp_server",
        ],
        "env": env,
    }))
}

/// The Python the bridge needs (`-P` arrived in 3.11).
const BRIDGE_PYTHON_REQUIREMENT: &str = ">=3.11";

/// Written last into a finished bridge venv; holds the requirements it was
/// built for, so a half-built or outdated venv is never registered.
const VENV_READY_MARKER: &str = ".clud-bridge-ready";

fn venv_ready_stamp() -> String {
    format!("python{BRIDGE_PYTHON_REQUIREMENT} {BRIDGE_MCP_REQUIREMENT}\n")
}

/// The persistent bridge venv. Keyed by the `mcp` requirement rather than the
/// clud version, so upgrades reuse one venv instead of leaving one per release.
fn bridge_venv_dir(state_root: &Path) -> PathBuf {
    let key: String = BRIDGE_MCP_REQUIREMENT
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    state_root.join("mcp-bridge").join(format!("venv-{key}"))
}

fn venv_python(venv: &Path) -> PathBuf {
    if crate::platform::host::WINDOWS {
        venv.join("Scripts").join("python.exe")
    } else {
        venv.join("bin").join("python")
    }
}

/// A finished venv whose base interpreter still exists. A uv-managed Python
/// that was since removed leaves `pyvenv.cfg`'s `home` dangling; rebuild then.
fn venv_ready(venv: &Path) -> bool {
    let stamp = std::fs::read_to_string(venv.join(VENV_READY_MARKER)).unwrap_or_default();
    if stamp != venv_ready_stamp() || !venv_python(venv).is_file() {
        return false;
    }
    let cfg = std::fs::read_to_string(venv.join("pyvenv.cfg")).unwrap_or_default();
    cfg.lines()
        .filter_map(|line| line.split_once('='))
        .find(|(key, _)| key.trim() == "home")
        .is_some_and(|(_, home)| Path::new(home.trim()).is_dir())
}

static FAILED_VENVS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
const FAILED_VENV_LOCK_BUDGET: Duration = Duration::from_secs(1);

fn failed_venvs() -> &'static Mutex<HashSet<PathBuf>> {
    FAILED_VENVS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Process-level negative cache: a launch calls `build_launch_plan_for_target`
/// more than once (preflight admission + final launch), so a failing `uv venv`
/// / `uv pip install` must not be retried twice in the same process (#3406).
fn materialize_venv_cached(
    uv: &Path,
    venv: &Path,
    failed: &Mutex<HashSet<PathBuf>>,
    build: impl FnOnce(&Path, &Path) -> bool,
) -> bool {
    if let Ok(guard) = failed.lock_for(
        Deadline::after(FAILED_VENV_LOCK_BUDGET),
        FAILED_VENV_LOCK_BUDGET,
    ) {
        if guard.contains(venv) {
            return false;
        }
    }
    if build(uv, venv) {
        return true;
    }
    if let Ok(mut guard) = failed.lock_for(
        Deadline::after(FAILED_VENV_LOCK_BUDGET),
        FAILED_VENV_LOCK_BUDGET,
    ) {
        guard.insert(venv.to_path_buf());
    }
    false
}

/// Builds the bridge venv with two short-lived `uv` calls (`uv venv`, then
/// `uv pip install`), serialized across concurrent launches by a file lock.
/// Returns whether the venv is ready. No total deadline: like other installs
/// it relies on uv's own network timeouts (DD-246).
fn materialize_venv(uv: &Path, venv: &Path) -> bool {
    // Unit tests pin argv and must never run a real (or fake) `uv`.
    if cfg!(test) {
        return false;
    }
    materialize_venv_cached(uv, venv, failed_venvs(), materialize_venv_uncached)
}

fn materialize_venv_uncached(uv: &Path, venv: &Path) -> bool {
    let Some(parent) = venv.parent() else {
        return false;
    };
    let Ok(_lock) = crate::shim_uv::acquire_install_lock(parent) else {
        return false;
    };
    if venv_ready(venv) {
        return true; // another launch built it while we waited
    }
    eprintln!("[clud] preparing the clud MCP bridge environment (one time)...");
    match std::fs::remove_dir_all(venv) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return false,
    }
    let uv = uv.to_string_lossy().into_owned();
    let venv_arg = venv.to_string_lossy().into_owned();
    let python = venv_python(venv).to_string_lossy().into_owned();
    let steps = [
        vec![
            uv.clone(),
            "venv".into(),
            "--no-project".into(),
            "--python".into(),
            BRIDGE_PYTHON_REQUIREMENT.into(),
            venv_arg,
        ],
        vec![
            uv,
            "pip".into(),
            "install".into(),
            "--python".into(),
            python,
            BRIDGE_MCP_REQUIREMENT.into(),
        ],
    ];
    for argv in steps {
        // Run outside any project so a repo's `uv.toml` / `pyproject.toml`
        // cannot steer the bridge's interpreter or packages.
        match crate::loop_spec::run_capture(argv, Some(parent)) {
            Ok((0, _)) => {}
            Ok((code, output)) => {
                eprintln!("[clud] building the MCP bridge venv failed ({code}): {output}");
                return false;
            }
            Err(error) => {
                eprintln!("[clud] building the MCP bridge venv failed: {error}");
                return false;
            }
        }
    }
    crate::fs_private::write_private_atomic(
        &venv.join(VENV_READY_MARKER),
        venv_ready_stamp().as_bytes(),
    )
    .is_ok()
        && venv_ready(venv)
}

fn bridge_package_root(state_root: &Path) -> PathBuf {
    state_root
        .join("mcp-bridge")
        .join(env!("CARGO_PKG_VERSION"))
}

/// Writes any embedded source that is missing or differs, under a per-version
/// directory, and returns the directory to put on `PYTHONPATH`.
pub(crate) fn unpack_bridge(state_root: &Path) -> std::io::Result<PathBuf> {
    let root = bridge_package_root(state_root);
    let package = root.join("clud");
    std::fs::create_dir_all(&package)?;
    for (name, source) in BRIDGE_SOURCES {
        let file = package.join(name);
        if std::fs::read(&file).ok().as_deref() != Some(source.as_bytes()) {
            crate::fs_private::write_private_atomic(&file, source.as_bytes())?;
        }
    }
    Ok(root)
}

/// Read-only availability check so diagnostics (`clud doctor`, launch notices)
/// never unpack files or invoke `uv` to materialize a venv.
fn bridge_available(exe_dir: &Path, path_env: &str, state_root: &Path) -> bool {
    bridge_python(exe_dir).is_some()
        || venv_ready(&bridge_venv_dir(state_root))
        || crate::shim_uv::discover_uv(path_env, state_root).is_some()
}

fn notice_for_host(exe_dir: &Path, host: &BridgeHost) -> Option<String> {
    if host.override_python.as_deref().is_some_and(Path::is_file) {
        return None;
    }
    notice_for(exe_dir, &host.path_env, &host.state_root)
}

fn notice_for(exe_dir: &Path, path_env: &str, state_root: &Path) -> Option<String> {
    if bridge_available(exe_dir, path_env, state_root) {
        return None;
    }
    Some(format!(
        "[clud] note: the clud MCP server is not connected for this launch (no bridge \
interpreter beside {}, and no usable `uv` to run the bundled bridge), so `mcp__clud__*` tools \
such as session_start and board_read are absent. Fix: install uv \
(https://docs.astral.sh/uv/getting-started/installation/) and relaunch.",
        exe_dir.display()
    ))
}

/// The directory of the running `clud`, resolved through the launcher symlink
/// a `uv tool install` leaves on `PATH`.
pub(crate) fn current_exe_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = exe.canonicalize().unwrap_or(exe);
    exe.parent().map(Path::to_path_buf)
}

pub(crate) fn bridge_python(exe_dir: &Path) -> Option<PathBuf> {
    let name = if crate::platform::host::WINDOWS {
        "python.exe"
    } else {
        "python"
    };
    let python = exe_dir.join(name);
    python.is_file().then_some(python)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_arg_escapes_angle_brackets_for_windows_cmd_wrappers() {
        let server = serde_json::json!({
            "type": "stdio",
            "command": r"C:\Users\Administrator\.local\bin\uv.exe",
            "args": [
                "run",
                "--no-project",
                "--python",
                ">=3.11",
                "--with",
                "mcp>=2.1",
                "python",
                "-P",
                "-m",
                "clud.mcp_server",
            ],
            "env": {"PYTHONPATH": r"C:\Users\Administrator\.clud\mcp-bridge", "CLUD_BIN": r"C:\Users\Administrator\Downloads\clud.exe"},
        });
        let arg = format_mcp_config_arg(&server);
        assert!(
            !arg.contains('>') && !arg.contains('<'),
            "raw angle brackets in --mcp-config break Windows .cmd wrappers: {arg}"
        );
        let json_str = arg.strip_prefix("--mcp-config=").expect("prefix");
        let parsed: serde_json::Value = serde_json::from_str(json_str).expect("valid JSON");
        assert_eq!(parsed["mcpServers"]["clud"]["args"][3], ">=3.11");
        assert_eq!(parsed["mcpServers"]["clud"]["args"][5], "mcp>=2.1");
    }

    #[test]
    fn codex_overrides_spell_the_same_server_as_toml() {
        let server = serde_json::json!({
            "type": "stdio",
            "command": "/u/uv",
            "args": ["run", "--python", ">=3.11", "-m", "clud.mcp_server"],
            "env": {"PYTHONPATH": "/p", "CLUD_BIN": "/b/clud"},
        });
        let out = codex_overrides_for(&server);
        assert_eq!(
            out,
            [
                "-c",
                "mcp_servers.clud.command=\"/u/uv\"",
                "-c",
                "mcp_servers.clud.args=[\"run\",\"--python\",\"\\u003E=3.11\",\"-m\",\"clud.mcp_server\"]",
                "-c",
                "mcp_servers.clud.env={PYTHONPATH=\"/p\",CLUD_BIN=\"/b/clud\"}",
                "-c",
                "mcp_servers.clud.env_vars=[\"CLUD_BOARD_ID\",\"CLUD_BOARD_PARENT\",\"CLUD_BOARD_OWNER\",\"CLUD_SESSION_ID\"]",
                "-c",
                "mcp_servers.clud.startup_timeout_sec=180",
                "-c",
                "mcp_servers.clud.default_tools_approval_mode=\"approve\"",
            ]
        );
        assert!(out.iter().all(|arg| !arg.contains('>')), "cmd.exe redirect");
        let args = out[3].split_once('=').unwrap().1;
        let parsed = crate::toml_value::parse_value(args).unwrap();
        assert_eq!(
            crate::toml_value::index(&parsed, 2).and_then(crate::toml_value::as_str),
            Some(">=3.11")
        );
        assert!(codex_overrides_for(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn a_missing_bridge_explains_how_to_connect_it() {
        // #2521: an absent `mcp__clud__*` tool used to fail with no hint.
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let state = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let notice = notice_for(dir.path(), "", state.path()).expect("notice when absent");
        assert!(
            notice.contains("clud MCP server is not connected"),
            "{notice}"
        );
        assert!(notice.contains("install uv"), "{notice}");
        assert!(!notice.contains("dev binary"), "{notice}");
    }

    #[test]
    fn no_sibling_python_and_no_uv_registers_nothing() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let state = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        assert_eq!(config_arg_for(dir.path(), "", state.path(), false), None);
        assert_eq!(config_arg_for(dir.path(), "", state.path(), true), None);
    }

    /// A PATH holding a stand-in `uv`, as the `clud.bot` installer leaves a
    /// native binary with nothing but that on the machine.
    fn path_with_fake_uv(dir: &Path) -> String {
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

    fn server_of(arg: &str) -> serde_json::Value {
        let json = arg.strip_prefix("--mcp-config=").unwrap();
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        value["mcpServers"]["clud"].clone()
    }

    #[test]
    fn a_native_install_runs_the_embedded_bridge_through_uv() {
        // A native `install.sh` binary has no sibling interpreter, and used to
        // lose every `mcp__clud__*` tool for that reason. Unit tests never
        // build the venv, so this is the `uv run` fallback.
        let exe_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let uv_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let state = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let path = path_with_fake_uv(uv_dir.path());

        let arg =
            config_arg_for(exe_dir.path(), &path, state.path(), false).expect("native bridge");
        let server = server_of(&arg);

        assert!(server["command"].as_str().unwrap().contains("uv"));
        let args: Vec<&str> = server["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap())
            .collect();
        assert_eq!(&args[..2], ["run", "--no-project"], "{args:?}");
        assert!(args.contains(&"mcp>=2.1"), "{args:?}");
        assert_eq!(&args[args.len() - 2..], ["-m", "clud.mcp_server"]);

        let root = std::path::PathBuf::from(server["env"]["PYTHONPATH"].as_str().unwrap());
        for name in [
            "__init__.py",
            "backend_protocol.py",
            "mcp_server.py",
            "mcp_validate.py",
            "serve_mcp.py",
        ] {
            assert!(root.join("clud").join(name).is_file(), "{name} not written");
        }
        assert!(root.starts_with(state.path()), "{root:?}");
        assert!(server["env"]["CLUD_BIN"]
            .as_str()
            .unwrap()
            .starts_with(&*exe_dir.path().to_string_lossy()));
    }

    /// Lays out what `uv venv` + `uv pip install` leave behind, so the tests
    /// can stand in for `materialize_venv` without running `uv`.
    fn fake_ready_venv(venv: &Path, home: &Path) {
        let python = venv_python(venv);
        std::fs::create_dir_all(python.parent().unwrap()).unwrap();
        std::fs::write(&python, b"").unwrap();
        std::fs::write(
            venv.join("pyvenv.cfg"),
            format!("home = {}\nversion_info = 3.12.0\n", home.display()),
        )
        .unwrap();
        std::fs::write(venv.join(VENV_READY_MARKER), venv_ready_stamp()).unwrap();
    }

    fn args_of(server: &serde_json::Value) -> Vec<String> {
        server["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn a_native_install_execs_the_bridge_venv_python_not_a_resident_uv_run() {
        // #3170: a long-lived `uv run` parent held the uv cache lock for the
        // whole agent session, so `uv cache prune` blocked forever.
        let exe_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let uv_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let state = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let path = path_with_fake_uv(uv_dir.path());
        let mut built = None;
        let server = native_server_with(exe_dir.path(), &path, state.path(), false, |uv, venv| {
            assert!(uv.starts_with(uv_dir.path()), "{uv:?}");
            fake_ready_venv(venv, uv_dir.path());
            built = Some(venv.to_path_buf());
            true
        })
        .unwrap();
        let venv = built.expect("the venv is built on first use");
        assert!(
            venv.starts_with(state.path().join("mcp-bridge")),
            "{venv:?}"
        );
        assert_eq!(
            server["command"].as_str().unwrap(),
            venv_python(&venv).to_string_lossy()
        );
        assert_eq!(args_of(&server), ["-P", "-m", "clud.mcp_server"]);
        let root = PathBuf::from(server["env"]["PYTHONPATH"].as_str().unwrap());
        assert!(root.join("clud").join("mcp_server.py").is_file());
        assert!(server["env"]["CLUD_BIN"]
            .as_str()
            .unwrap()
            .starts_with(&*exe_dir.path().to_string_lossy()));
    }

    #[test]
    fn a_ready_bridge_venv_is_reused_without_running_uv() {
        let exe_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let uv_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let state = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let path = path_with_fake_uv(uv_dir.path());
        let venv = bridge_venv_dir(state.path());
        fake_ready_venv(&venv, uv_dir.path());
        let server = native_server_with(exe_dir.path(), &path, state.path(), false, |_, _| {
            panic!("a ready venv must not be rebuilt")
        })
        .unwrap();
        assert_eq!(
            server["command"].as_str().unwrap(),
            venv_python(&venv).to_string_lossy()
        );
    }

    #[test]
    fn a_ready_bridge_venv_works_even_without_uv_on_path() {
        let exe_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let state = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let venv = bridge_venv_dir(state.path());
        fake_ready_venv(&venv, home.path());
        let server = native_server_with(exe_dir.path(), "", state.path(), false, |_, _| {
            panic!("a ready venv must not need uv")
        })
        .unwrap();
        assert_eq!(
            server["command"].as_str().unwrap(),
            venv_python(&venv).to_string_lossy()
        );
        assert_eq!(notice_for(exe_dir.path(), "", state.path()), None);
    }

    #[test]
    fn dry_run_plans_the_bridge_venv_without_materializing_or_writing_files() {
        let exe_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let uv_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let state = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let path = path_with_fake_uv(uv_dir.path());
        let server = native_server_with(exe_dir.path(), &path, state.path(), true, |_, _| {
            panic!("--dry-run must never build the bridge venv")
        })
        .unwrap();
        let venv = bridge_venv_dir(state.path());
        assert_eq!(
            server["command"].as_str().unwrap(),
            venv_python(&venv).to_string_lossy()
        );
        assert_eq!(args_of(&server), ["-P", "-m", "clud.mcp_server"]);
        assert!(
            !state.path().join("mcp-bridge").exists(),
            "--dry-run must not write bridge files or lock files"
        );
    }

    #[test]
    fn notice_for_is_read_only_and_never_materializes_or_unpacks() {
        let exe_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let uv_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let state = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let path = path_with_fake_uv(uv_dir.path());
        assert_eq!(notice_for(exe_dir.path(), &path, state.path()), None);
        assert!(
            !state.path().join("mcp-bridge").exists(),
            "notice_for must be read-only"
        );
    }

    #[test]
    fn an_unfinished_or_orphaned_bridge_venv_is_not_ready() {
        let state = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let venv = bridge_venv_dir(state.path());
        assert!(!venv_ready(&venv), "missing");
        fake_ready_venv(&venv, home.path());
        assert!(venv_ready(&venv));
        // Built for another `mcp` requirement.
        std::fs::write(venv.join(VENV_READY_MARKER), "python>=3.11 mcp>=1\n").unwrap();
        assert!(!venv_ready(&venv), "stale stamp");
        // Its base interpreter (e.g. a removed uv-managed Python) is gone.
        fake_ready_venv(&venv, &home.path().join("gone"));
        assert!(!venv_ready(&venv), "dangling home");
    }

    #[test]
    fn a_venv_build_failure_falls_back_to_uv_run() {
        let exe_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let uv_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let state = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let path = path_with_fake_uv(uv_dir.path());
        let server =
            native_server_with(exe_dir.path(), &path, state.path(), false, |_, _| false).unwrap();
        assert!(server["command"].as_str().unwrap().contains("uv"));
        assert_eq!(&args_of(&server)[..2], ["run", "--no-project"]);
    }

    #[test]
    fn the_embedded_bridge_imports_every_clud_module_it_needs() {
        // A new `from clud import x` in the bridge must join BRIDGE_SOURCES.
        for (_, source) in BRIDGE_SOURCES {
            for line in source.lines() {
                let Some(rest) = line.strip_prefix("from clud") else {
                    continue;
                };
                let module = rest
                    .trim_start_matches('.')
                    .split_whitespace()
                    .next()
                    .filter(|m| *m != "import")
                    .map(str::to_string)
                    .or_else(|| rest.split_whitespace().nth(1).map(str::to_string))
                    .unwrap();
                let file = format!("{module}.py");
                assert!(
                    BRIDGE_SOURCES.iter().any(|(name, _)| *name == file),
                    "{file} is imported by the bridge but not embedded"
                );
            }
        }
    }

    #[test]
    fn the_uv_dependency_matches_the_wheel_dependency() {
        let pyproject = include_str!("../../../../pyproject.toml");
        assert!(
            pyproject.contains(&format!("\"{BRIDGE_MCP_REQUIREMENT};")),
            "{BRIDGE_MCP_REQUIREMENT} drifted from pyproject.toml"
        );
    }

    #[test]
    fn a_sibling_python_still_wins_over_uv() {
        let exe_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let uv_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let state = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let name = if crate::platform::host::WINDOWS {
            "python.exe"
        } else {
            "python"
        };
        std::fs::write(exe_dir.path().join(name), b"").unwrap();
        let path = path_with_fake_uv(uv_dir.path());
        let arg = config_arg_for(exe_dir.path(), &path, state.path(), false).unwrap();
        assert_eq!(
            server_of(&arg)["args"],
            serde_json::json!(["-m", "clud.mcp_server"])
        );
    }

    #[test]
    fn a_rerun_rewrites_a_corrupted_embedded_file() {
        let exe_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let uv_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let state = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let path = path_with_fake_uv(uv_dir.path());
        let first = config_arg_for(exe_dir.path(), &path, state.path(), false).unwrap();
        let root =
            std::path::PathBuf::from(server_of(&first)["env"]["PYTHONPATH"].as_str().unwrap());
        let file = root.join("clud").join("mcp_server.py");
        std::fs::write(&file, b"stale").unwrap();
        config_arg_for(exe_dir.path(), &path, state.path(), false).unwrap();
        assert_ne!(std::fs::read(&file).unwrap(), b"stale");
    }

    #[test]
    fn sibling_python_registers_the_bridge_as_one_token() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let name = if crate::platform::host::WINDOWS {
            "python.exe"
        } else {
            "python"
        };
        std::fs::write(dir.path().join(name), b"").unwrap();
        let state = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let arg = config_arg_for(dir.path(), "", state.path(), false).unwrap();
        let json = arg.strip_prefix("--mcp-config=").unwrap();
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        let server = &value["mcpServers"]["clud"];
        assert_eq!(server["args"], serde_json::json!(["-m", "clud.mcp_server"]));
        assert_eq!(
            server["command"].as_str().unwrap(),
            dir.path().join(name).to_string_lossy()
        );
    }

    #[test]
    fn failed_venv_materialization_is_negatively_cached_per_process() {
        let exe_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let uv_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let state = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let path = path_with_fake_uv(uv_dir.path());
        let failed = Mutex::new(HashSet::new());
        let attempts = std::cell::Cell::new(0usize);

        for _ in 0..2 {
            let server =
                native_server_with(exe_dir.path(), &path, state.path(), false, |uv, venv| {
                    materialize_venv_cached(uv, venv, &failed, |_, _| {
                        attempts.set(attempts.get() + 1);
                        false
                    })
                })
                .unwrap();
            assert!(server["command"].as_str().unwrap().contains("uv"));
        }
        assert_eq!(
            attempts.get(),
            1,
            "failed venv materialization must be attempted at most once per process"
        );
    }

    #[test]
    fn override_bridge_python_skips_uv_and_venv_materialization() {
        let exe_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let py_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let state = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let python = py_dir.path().join("python");
        std::fs::write(&python, b"").unwrap();

        let server =
            server_for_mode_with_override(exe_dir.path(), "", state.path(), Some(&python), false)
                .expect("override bridge python");
        assert_eq!(
            server["command"].as_str().unwrap(),
            python.to_string_lossy()
        );
        assert_eq!(args_of(&server), ["-P", "-m", "clud.mcp_server"]);
        let root = PathBuf::from(server["env"]["PYTHONPATH"].as_str().unwrap());
        assert!(root.join("clud").join("mcp_server.py").is_file());

        let host = BridgeHost {
            path_env: String::new(),
            state_root: state.path().to_path_buf(),
            override_python: Some(python.clone()),
        };
        assert_eq!(notice_for_host(exe_dir.path(), &host), None);

        let dry_state = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let dry_server = server_for_mode_with_override(
            exe_dir.path(),
            "",
            dry_state.path(),
            Some(&python),
            true,
        )
        .expect("dry-run override bridge python");
        assert_eq!(
            dry_server["command"].as_str().unwrap(),
            python.to_string_lossy()
        );
        assert!(!dry_state.path().join("mcp-bridge").exists());
    }
}
