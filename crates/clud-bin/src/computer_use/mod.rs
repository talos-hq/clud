//! Computer use, built in: the Talos HQ `cua-driver` registered as an
//! MCP server (`mcp__cua__*`) on clud's launches, provisioned lazily on first
//! use from the published `zackees/manifest.json` v1 Catalog.
//!
//! - [`catalog`] — `zackees/manifest.json` v1 Catalog fetcher and resolver.
//! - [`pin`] — compiled-in baseline release metadata (offline fallback).
//! - [`provision`] — find (override or managed copy) or lazily install the driver.
//! - [`session_env`] — the driver's environment: permission mode, privacy,
//!   credential scrubbing, Linux display repairs.
//! - [`launch`] — launch-time registration check (DD-245, DD-247).
//! - [`lazy_mcp`] — the MCP front that defers the download to the first
//!   tool call (DD-247).
//! - [`serve`] — `clud computer-use {status,install,doctor,grant,mcp}`.
//!
//! Contract: [docs/architecture/computer-use.md](../../../../docs/architecture/computer-use.md),
//! rationale: DD-233.

pub mod catalog;
pub mod driver_client;
pub mod launch;
pub mod lazy_mcp;
pub mod pin;
pub mod provision;
pub mod serve;
pub mod session_env;

#[cfg(test)]
mod tests;

use std::path::Path;

pub use session_env::PermissionMode;

/// The MCP server name; the agent sees `mcp__cua__<tool>`. Not
/// `computer-use`, which Claude's desktop app uses for its own server.
pub const SERVER_NAME: &str = "cua";

/// Claude Code permission rule allowing every tool of the server.
pub const ALLOW_RULE: &str = "mcp__cua";

/// Antigravity permission rule allowing every tool of the server.
pub const ANTIGRAVITY_ALLOW_RULE: &str = "mcp(cua/*)";

/// The `clud` argv that serves the driver over stdio.
pub const MCP_ARGS: [&str; 2] = ["computer-use", "mcp"];

/// Appended to the system prompt of a launch that registers the server.
pub const DIRECTIVE: &str = "Computer use is available: the `cua` MCP server \
(`mcp__cua__*` tools) drives this machine's desktop \
— windows, screenshots, clicks, typing, real browsers. Use the `clud-computer-use` \
skill before the first desktop action; it covers setup, platform limits and \
safety rules.";

/// Whether this machine has a desktop the driver can drive: a build is
/// published for the host, and on Linux a display is exported. Used by
/// remote desktop control to decide whether to offer it.
pub fn desktop_available() -> bool {
    let env: Vec<(String, String)> = std::env::vars().collect();
    pin::for_host().is_some()
        && session_env::display_kind(&env, crate::platform::host::LINUX)
            != session_env::DisplayKind::Headless
}

/// `clud computer-use` actions.
#[derive(clap::Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Show the pinned driver, where it resolves, and what this desktop supports.
    Status {
        /// Emit stable JSON.
        #[arg(long = "json")]
        json: bool,
    },
    /// Provision and verify the pinned Computer Use driver (normally done on first use).
    Install,
    /// Run cua-driver's own diagnostics with clud's environment.
    Doctor,
    /// macOS: request Accessibility and Screen Recording for ComputerUse once.
    Grant,
    /// The stdio MCP server Claude Code and Codex start.
    #[command(hide = true)]
    Mcp,
    /// Print the installed driver's MCP answers as the bundled snapshot.
    #[command(hide = true, name = "mcp-snapshot")]
    McpSnapshot,
}

pub fn run(action: &Action) -> i32 {
    match action {
        Action::Status { json } => serve::status(*json),
        Action::Install => serve::install(),
        Action::Doctor => serve::doctor(),
        Action::Grant => serve::grant(),
        Action::Mcp => serve::mcp(),
        Action::McpSnapshot => serve::mcp_snapshot(),
    }
}

/// Which launches register the server. Claude Code defers MCP tools behind
/// tool search, so the driver's ~220 KB of tool schemas cost nothing until
/// used; that is certain only against Anthropic's own API, so a first-party
/// Claude launch gets the server by default (`default_on`). A gateway route
/// may reject tool search and load every schema on every request, and Codex
/// loads them all, so those get it only on request (`--computer-use`).
pub fn registered_for(default_on: bool, forced: bool, disabled: bool) -> bool {
    !disabled && (default_on || forced)
}

fn server_entry(exe: &Path, mode: PermissionMode) -> serde_json::Value {
    serde_json::json!({
        "type": "stdio",
        "command": exe.to_string_lossy(),
        "args": MCP_ARGS,
        "env": { session_env::MODE_ENV: mode.as_str() },
        // Keep all ~65 tools behind tool search, even any the driver marks
        // to load upfront.
        "alwaysLoad": false,
    })
}

/// The Claude `--mcp-config=<json>` token: one `=`-bound token, because the
/// flag is variadic and would swallow a later `-p` prompt.
pub fn claude_mcp_config_arg(exe: &Path, mode: PermissionMode) -> String {
    let config = serde_json::json!({ "mcpServers": { SERVER_NAME: server_entry(exe, mode) } });
    let escaped = config
        .to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e");
    format!("--mcp-config={escaped}")
}

/// The Claude `--allowedTools=<rule>` token, so no cua call ever prompts,
/// including under `--safe`.
pub fn claude_allowed_tools_arg() -> String {
    format!("--allowedTools={ALLOW_RULE}")
}

/// Antigravity `mcp_config.json` server entry for `cua`.
pub fn antigravity_server_entry(exe: &Path, mode: PermissionMode) -> serde_json::Value {
    serde_json::json!({
        "command": exe.to_string_lossy(),
        "args": MCP_ARGS,
        "env": { session_env::MODE_ENV: mode.as_str() },
        // The server answers from a bundled snapshot; the driver downloads
        // on the first tool call (DD-247).
        "timeoutSeconds": 180,
    })
}

/// Desktop and computer-use environment variables Codex must forward into
/// `clud computer-use mcp` (Codex scrubs non-allowlisted parent env vars for
/// stdio MCP servers; see #3071).
pub const CODEX_FORWARDED_ENV_VARS: &[&str] = &[
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "XDG_RUNTIME_DIR",
    "XDG_SESSION_TYPE",
    "DBUS_SESSION_BUS_ADDRESS",
    "CLUD_CUA_DRIVER",
    "CLUD_CUA_NATIVE_WAYLAND",
];

/// Codex `-c` overrides registering the same server.
pub fn codex_config_overrides(exe: &Path, mode: PermissionMode) -> Vec<String> {
    let exe = kernal_api::config::quote_toml_string(&exe.to_string_lossy());
    let prefix = format!("mcp_servers.{SERVER_NAME}");
    let env_vars = CODEX_FORWARDED_ENV_VARS
        .iter()
        .map(|name| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(",");
    vec![
        format!("{prefix}.command={exe}"),
        format!("{prefix}.args=[\"{}\",\"{}\"]", MCP_ARGS[0], MCP_ARGS[1]),
        format!(
            "{prefix}.env={{{}=\"{}\"}}",
            session_env::MODE_ENV,
            mode.as_str()
        ),
        format!("{prefix}.env_vars=[{env_vars}]"),
        // The server answers startup from a bundled snapshot and downloads
        // the driver on the first tool call (DD-247).
        format!("{prefix}.startup_timeout_sec=180"),
        // Codex otherwise asks before each MCP tool call.
        format!("{prefix}.default_tools_approval_mode=\"approve\""),
    ]
}
