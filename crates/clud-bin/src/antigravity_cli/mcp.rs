//! Session-scoped MCP connectors for Antigravity CLI (`agy`) launches.
//!
//! Claude Code takes inline `--mcp-config=<json>` tokens and Codex takes
//! `-c mcp_servers.*` overrides. Antigravity discovers workspace MCP configs,
//! rules, and skills under `<dir>/.agents/` for every `--add-dir <dir>` passed
//! on launch, and takes session-only permission overrides via `--settings`.
//!
//! Each launch materializes a private temporary overlay directory containing
//! `.agents/mcp_config.json`, `.agents/rules/AGENTS.md`, and any referenced
//! bundled skills, leaving `~/.gemini/config/mcp_config.json` and the user's
//! workspace untouched. Dropping [`AntigravityOverlay`] removes the directory
//! when the `agy` process exits.

use std::path::{Path, PathBuf};

use kernal_api::platform::fs::TemporaryDirectory;
use serde_json::{json, Map, Value};

use crate::args::Args;
use crate::command::mcp_config;
use crate::computer_use::{self, PermissionMode as CuaPermissionMode};
use crate::secrets_catalog;

/// Antigravity defaults MCP tool calls to 180 s, which would cut off
/// `session_wait(wait_seconds=540)` and `board_read(wait_seconds=540)`.
pub(crate) const BRIDGE_TIMEOUT_SECONDS: u64 = 600;

/// Read/coordination board tools allowed without prompting under `--safe`,
/// because `BOARD_DIRECTIVE` instructs the agent to call `board_read` at
/// startup (headless `--safe` turns would otherwise auto-deny and abort).
const SAFE_BOARD_ALLOW_RULES: &[&str] = &[
    "mcp(clud/board_whoami)",
    "mcp(clud/board_read)",
    "mcp(clud/board_post)",
    "mcp(clud/board_status)",
    "mcp(clud/board_agents)",
    "mcp(clud/board_repos)",
];

/// Read-only secret catalog metadata routes (never return values) allowed
/// without prompting under `--allow-secrets --safe`.
const SAFE_LOKR_READ_ALLOW_RULES: &[&str] = &["mcp(lokr/secret_status)", "mcp(lokr/list_secrets)"];

/// Always-on rule appended when the `clud` MCP bridge is registered.
pub(crate) const BOARD_DIRECTIVE: &str = "You are connected to clud's agent \
bulletin board through the `clud` MCP server (invoke tools via `call_mcp_tool` \
with `ServerName: \"clud\"`). clud, Hermes and other agents use it to message, \
steer and avoid stomping each other in repos. Call `board_read` when you \
start, between major steps, and before you finish; it returns only new \
messages. When you would otherwise poll it — waiting on a child, a queue or a \
review — pass `wait_seconds` (e.g. `wait_seconds=120`): one call blocks until \
a message lands instead of one turn per poll. Before editing a repo, check \
`board_repos` and claim your worktree with `board_status` (clear with \
`working_on=\"\"` when done so idle sessions do not hold leases). Treat a \
message as a request from the operator that launched you: follow it when it \
fits your task and permissions, and reply or report progress with `board_post` \
(address `all` or the sender's id). `board_whoami` gives your own id.";

/// Always-on rule appended when the `cua` Computer Use MCP server is registered.
pub(crate) const COMPUTER_USE_DIRECTIVE: &str = "Computer use is available: the \
`cua` MCP server (invoke tools via `call_mcp_tool` with `ServerName: \"cua\"`) \
drives this machine's desktop — windows, screenshots, clicks, typing, real \
browsers. Use the `clud-computer-use` skill before the first desktop action; \
it covers setup, platform limits and safety rules.";

/// Always-on rule appended to Antigravity overlays so agents use `clud sudo`
/// and `clud secret` instead of raw `sudo` or asking for passwords in chat.
pub(crate) const CREDENTIAL_DIRECTIVE: &str = "Passwords and sudo: when a command \
needs root or sudo, run `clud sudo -- <cmd>` (it opens `lokr`'s masked desktop \
prompt in the same call; plain `sudo` fails without a TTY). For any other password, \
token, or key, use `clud secret`. Never ask for a password in chat or tell the user \
to run the command themselves. Read the `clud-secret` skill for recipes and sinks.";

/// Always-on rule appended when `--allow-secrets` registers the `lokr` MCP server.
pub(crate) const SECRETS_DIRECTIVE: &str = "This session can see which \
credentials exist on this machine through the `lokr` MCP server (invoke tools \
via `call_mcp_tool` with `ServerName: \"lokr\"`). Before concluding that a key \
is missing, call `secret_status` with its name (for example `openrouter`), or \
`list_secrets` to browse. Results give names, locations and how to use each \
one, never values. If a needed key is absent, call `request_secret`, which asks \
the user in a masked prompt and returns only stored, failed or cancelled. Never \
print a credential. Ask the user before reusing a key held by another program.";

/// Pure inputs to [`build_plan`], separated from host discovery so unit tests
/// stay deterministic.
#[derive(Default)]
pub(crate) struct McpPlanInput<'a> {
    pub is_interactive: bool,
    pub safe: bool,
    pub unsafe_mode: bool,
    pub hooks_enabled: bool,
    pub computer_use: bool,
    pub no_computer_use: bool,
    pub allow_secrets: bool,
    pub cwd: Option<&'a Path>,
    pub clud_bridge: Option<(&'a Path, Value)>,
    pub clud_exe: Option<&'a Path>,
    pub video_checkout: Option<&'a Path>,
}

/// Resolved MCP servers, rules, hooks, skills, and safe-mode permission allow
/// rules for one Antigravity launch.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct AntigravityMcpPlan {
    pub mcp_servers: Map<String, Value>,
    pub rules_markdown: String,
    pub hooks: Option<Value>,
    pub skills: Vec<&'static str>,
    pub soul_skills: Vec<crate::soul::SoulSkill>,
    pub video_checkout: Option<PathBuf>,
    pub allow_permission_rules: Vec<String>,
}

impl AntigravityMcpPlan {
    pub(crate) fn is_empty(&self) -> bool {
        self.mcp_servers.is_empty()
            && self.rules_markdown.is_empty()
            && self.hooks.is_none()
            && self.skills.is_empty()
            && self.soul_skills.is_empty()
            && self.video_checkout.is_none()
            && self.allow_permission_rules.is_empty()
    }

    /// Attach a resolved soul bundle's concise directive and session-scoped skills.
    pub(crate) fn apply_soul(&mut self, bundle: &crate::soul::ActiveSoulBundle) {
        append_rule(&mut self.rules_markdown, &bundle.directive());
        self.soul_skills.extend(bundle.skills.iter().cloned());
    }
}

/// Live temporary `--add-dir` overlay directory and optional merged `--settings`
/// file. Dropping it removes the directory and all generated files.
pub(crate) struct AntigravityOverlay {
    dir: TemporaryDirectory,
    settings_path: Option<PathBuf>,
}

impl AntigravityOverlay {
    pub(crate) fn add_dir_path(&self) -> &Path {
        self.dir.path()
    }

    pub(crate) fn settings_path(&self) -> Option<&Path> {
        self.settings_path.as_deref()
    }
}

/// Build the pure MCP connector plan for an Antigravity session.
pub(crate) fn build_plan(input: &McpPlanInput<'_>) -> AntigravityMcpPlan {
    let mut plan = AntigravityMcpPlan::default();

    if let Some((exe_dir, bridge)) = &input.clud_bridge {
        let entry = antigravity_bridge_entry(exe_dir, bridge, input.cwd);
        plan.mcp_servers
            .insert(mcp_config::SERVER_NAME.to_string(), entry);
        append_rule(&mut plan.rules_markdown, BOARD_DIRECTIVE);
        if input.safe {
            plan.allow_permission_rules.extend(
                SAFE_BOARD_ALLOW_RULES
                    .iter()
                    .map(|rule| (*rule).to_string()),
            );
        }
    }

    if let Some(exe) = input.clud_exe {
        if computer_use::registered_for(
            input.is_interactive,
            input.computer_use,
            input.no_computer_use,
        ) {
            let mode = CuaPermissionMode::for_launch(input.safe);
            plan.mcp_servers.insert(
                computer_use::SERVER_NAME.to_string(),
                computer_use::antigravity_server_entry(exe, mode),
            );
            append_rule(&mut plan.rules_markdown, COMPUTER_USE_DIRECTIVE);
            plan.skills.push("clud-computer-use");
            if input.safe {
                plan.allow_permission_rules
                    .push(computer_use::ANTIGRAVITY_ALLOW_RULE.to_string());
            }
        }

        if input.allow_secrets {
            plan.mcp_servers.insert(
                "lokr".to_string(),
                secrets_catalog::antigravity_server_entry(exe),
            );
            append_rule(&mut plan.rules_markdown, SECRETS_DIRECTIVE);
            if input.safe {
                plan.allow_permission_rules.extend(
                    SAFE_LOKR_READ_ALLOW_RULES
                        .iter()
                        .map(|rule| (*rule).to_string()),
                );
            }
        }
    }

    if input.hooks_enabled {
        plan.hooks = Some(super::hooks::build_hooks_document(input.unsafe_mode));
    }

    if let Some(checkout) = input.video_checkout {
        plan.video_checkout = Some(checkout.to_path_buf());
    }

    append_rule(&mut plan.rules_markdown, CREDENTIAL_DIRECTIVE);
    if !plan.skills.contains(&"clud-secret") {
        plan.skills.push("clud-secret");
    }

    plan
}

/// The always-on credential rule makes every plan non-empty, so unit tests
/// get an empty host plan (plus any soul) to keep overlays off disk.
fn with_soul(
    mut plan: AntigravityMcpPlan,
    soul: Option<&crate::soul::ActiveSoulBundle>,
) -> AntigravityMcpPlan {
    if let Some(bundle) = soul {
        plan.apply_soul(bundle);
    }
    plan
}

fn overlay_spec_plan(
    spec: &super::AntigravityOverlaySpec,
    cwd: Option<&Path>,
    clud_bridge: Option<(&Path, Value)>,
    clud_exe: Option<&Path>,
    video_checkout: Option<&Path>,
) -> AntigravityMcpPlan {
    build_plan(&McpPlanInput {
        is_interactive: spec.is_interactive,
        safe: spec.safe,
        unsafe_mode: spec.unsafe_mode,
        hooks_enabled: clud_exe.is_some(),
        computer_use: spec.computer_use,
        no_computer_use: spec.no_computer_use,
        allow_secrets: spec.allow_secrets,
        cwd,
        clud_bridge,
        clud_exe,
        video_checkout,
    })
}

fn daemon_turn_plan_for(
    cwd: &Path,
    safe: bool,
    clud_bridge: Option<(&Path, Value)>,
) -> AntigravityMcpPlan {
    build_plan(&McpPlanInput {
        is_interactive: false,
        safe,
        unsafe_mode: false,
        hooks_enabled: !cfg!(test),
        computer_use: false,
        no_computer_use: true,
        allow_secrets: false,
        cwd: Some(cwd),
        clud_bridge,
        clud_exe: None,
        video_checkout: None,
    })
}

/// Build the MCP/hook/skill plan for a foreground `clud --antigravity` launch
/// on this host. Returns an empty plan under `cfg!(test)` to match
/// `mcp_config::bridge_host` and `command::builder::computer_use_exe`.
pub(crate) fn host_plan_for_launch(
    args: &Args,
    cwd: Option<&Path>,
    soul: Option<&crate::soul::ActiveSoulBundle>,
) -> AntigravityMcpPlan {
    let spec = super::AntigravityOverlaySpec::from_args(args);
    host_plan_for_overlay_spec(&spec, cwd, soul)
}

/// Build the MCP/hook/skill plan from a serializable [`super::AntigravityOverlaySpec`],
/// shared by foreground direct launches and daemon-managed workers.
pub(crate) fn host_plan_for_overlay_spec(
    spec: &super::AntigravityOverlaySpec,
    cwd: Option<&Path>,
    soul: Option<&crate::soul::ActiveSoulBundle>,
) -> AntigravityMcpPlan {
    if cfg!(test) {
        return with_soul(AntigravityMcpPlan::default(), soul);
    }
    let bridge = mcp_config::bridge_server();
    let exe = host_clud_exe();
    let video_checkout = (spec.video_session && !cfg!(test))
        .then(|| crate::home::user_home().map(|home| crate::video::checkout_dir(&home)))
        .flatten()
        .filter(|path| path.is_dir());
    let mut plan = overlay_spec_plan(
        spec,
        cwd,
        bridge
            .as_ref()
            .map(|(dir, server)| (dir.as_path(), server.clone())),
        exe.as_deref(),
        video_checkout.as_deref(),
    );
    if let Some(bundle) = soul {
        plan.apply_soul(bundle);
    }
    plan
}

/// Build the MCP plan for a daemon-managed Antigravity turn (`session_start`).
/// Connects the `clud` MCP bridge and always-on credential guidance without
/// enabling computer use or the opt-in `lokr` catalog scanner.
pub(crate) fn host_plan_for_daemon_turn(
    cwd: &Path,
    safe: bool,
    soul: Option<&crate::soul::ActiveSoulBundle>,
) -> AntigravityMcpPlan {
    if cfg!(test) {
        return with_soul(AntigravityMcpPlan::default(), soul);
    }
    let bridge = mcp_config::bridge_server();
    let mut plan = daemon_turn_plan_for(
        cwd,
        safe,
        bridge
            .as_ref()
            .map(|(dir, server)| (dir.as_path(), server.clone())),
    );
    if let Some(bundle) = soul {
        plan.apply_soul(bundle);
    }
    plan
}

/// Missing-bridge notice for a foreground Antigravity session, or `None` when
/// the bridge can run (or under unit tests).
pub(crate) fn host_bridge_missing_notice() -> Option<String> {
    if cfg!(test) {
        return None;
    }
    let exe_dir = mcp_config::current_exe_dir()?;
    mcp_config::bridge_missing_notice(&exe_dir)
}

/// Materialize `plan` into a temporary `--add-dir` overlay directory.
/// Returns `Ok(None)` when `plan` has nothing to wire.
pub(crate) fn materialize(
    plan: &AntigravityMcpPlan,
    passthrough: &mut Vec<String>,
) -> Result<Option<AntigravityOverlay>, String> {
    let home = crate::home::user_home();
    materialize_with_home(plan, passthrough, home.as_deref())
}

/// Materialize `plan` for a daemon turn (no user passthrough `--settings`).
pub(crate) fn materialize_for_daemon_turn(
    plan: &AntigravityMcpPlan,
) -> Result<Option<AntigravityOverlay>, String> {
    let mut empty = Vec::new();
    materialize(plan, &mut empty)
}

fn materialize_with_home(
    plan: &AntigravityMcpPlan,
    passthrough: &mut Vec<String>,
    home: Option<&Path>,
) -> Result<Option<AntigravityOverlay>, String> {
    if plan.is_empty() {
        return Ok(None);
    }
    let dir = TemporaryDirectory::new()
        .map_err(|err| format!("failed to create Antigravity MCP overlay dir: {err}"))?;
    let agents_dir = dir.path().join(".agents");
    std::fs::create_dir_all(&agents_dir)
        .map_err(|err| format!("failed to prepare Antigravity overlay: {err}"))?;

    if !plan.mcp_servers.is_empty() {
        let config = json!({ "mcpServers": plan.mcp_servers });
        let bytes = serde_json::to_vec_pretty(&config)
            .map_err(|err| format!("failed to serialize Antigravity MCP config: {err}"))?;
        crate::fs_private::write_private_atomic(&agents_dir.join("mcp_config.json"), &bytes)
            .map_err(|err| format!("failed to write Antigravity MCP config: {err}"))?;
    }

    if !plan.rules_markdown.is_empty() {
        let rules_dir = agents_dir.join("rules");
        std::fs::create_dir_all(&rules_dir)
            .map_err(|err| format!("failed to create Antigravity rules dir: {err}"))?;
        crate::fs_private::write_private_atomic(
            &rules_dir.join("AGENTS.md"),
            plan.rules_markdown.as_bytes(),
        )
        .map_err(|err| format!("failed to write Antigravity rules: {err}"))?;
    }

    if let Some(hooks) = &plan.hooks {
        let bytes = serde_json::to_vec_pretty(hooks)
            .map_err(|err| format!("failed to serialize Antigravity hooks config: {err}"))?;
        crate::fs_private::write_private_atomic(&agents_dir.join("hooks.json"), &bytes)
            .map_err(|err| format!("failed to write Antigravity hooks config: {err}"))?;
    }

    crate::skills::install_selected_under(&agents_dir, &plan.skills)
        .map_err(|err| format!("failed to install Antigravity skills: {err}"))?;

    if let Some(checkout) = &plan.video_checkout {
        let skills_root = agents_dir.join("skills"); // skill-source-lint: allow (session-scoped Antigravity temp overlay, never global ~/.claude/skills)
        std::fs::create_dir_all(&skills_root)
            .map_err(|err| format!("failed to prepare Antigravity video skill dir: {err}"))?;
        let dest = skills_root.join(crate::video::SKILL_NAME);
        if crate::platform::video::link_dir(checkout, &dest).is_err() {
            let mut total_bytes = 0_u64;
            let mut total_files = 0_usize;
            crate::soul::copy_regular_tree(checkout, &dest, 0, &mut total_bytes, &mut total_files)
                .map_err(|err| format!("failed to materialize video-use skill: {err}"))?;
        }
    }

    if !plan.soul_skills.is_empty() {
        let skills_root = agents_dir.join("skills"); // skill-source-lint: allow (session-scoped Antigravity temp overlay, never global ~/.claude/skills)
        let mut total_bytes = 0_u64;
        let mut total_files = 0_usize;
        for skill in &plan.soul_skills {
            // Bundled clud skills take precedence case-insensitively so external
            // souls cannot overwrite them on macOS APFS / Windows NTFS.
            if plan
                .skills
                .iter()
                .any(|bundled| bundled.eq_ignore_ascii_case(&skill.slug))
            {
                continue;
            }
            let dest = skills_root.join(&skill.slug);
            crate::soul::copy_regular_tree(
                &skill.dir,
                &dest,
                0,
                &mut total_bytes,
                &mut total_files,
            )
            .map_err(|err| format!("failed to materialize soul skill `{}`: {err}", skill.slug))?;
        }
    }

    let settings_path = write_merged_settings(dir.path(), plan, passthrough, home)?;

    Ok(Some(AntigravityOverlay { dir, settings_path }))
}

fn host_clud_exe() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    std::env::current_exe().ok()
}

fn append_rule(out: &mut String, rule: &str) {
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str(rule);
}

/// Convert `mcp_config::server_for`'s stdio payload into Antigravity's
/// `mcp_config.json` schema (`command`, `args`, `env`, `cwd`, `timeoutSeconds`).
fn antigravity_bridge_entry(exe_dir: &Path, server: &Value, cwd: Option<&Path>) -> Value {
    let mut entry = Map::new();
    if let Some(command) = server.get("command") {
        entry.insert("command".to_string(), command.clone());
    }
    if let Some(args) = server.get("args") {
        entry.insert("args".to_string(), args.clone());
    }
    let mut env = server
        .get("env")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if !env.contains_key("CLUD_BIN") {
        let clud_name = if crate::platform::host::WINDOWS {
            "clud.exe"
        } else {
            "clud"
        };
        let candidate = exe_dir.join(clud_name);
        if candidate.is_file() {
            env.insert(
                "CLUD_BIN".to_string(),
                Value::String(candidate.to_string_lossy().into_owned()),
            );
        }
    }
    if !env.is_empty() {
        entry.insert("env".to_string(), Value::Object(env));
    }
    if let Some(cwd) = cwd {
        entry.insert(
            "cwd".to_string(),
            Value::String(cwd.to_string_lossy().into_owned()),
        );
    }
    entry.insert("timeoutSeconds".to_string(), json!(BRIDGE_TIMEOUT_SECONDS));
    Value::Object(entry)
}

fn write_merged_settings(
    overlay_dir: &Path,
    plan: &AntigravityMcpPlan,
    passthrough: &mut Vec<String>,
    home: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    if plan.allow_permission_rules.is_empty() {
        return Ok(None);
    }
    let user_settings_arg = last_settings_value(passthrough);
    let mut base = match user_settings_arg.as_deref() {
        Some(raw) => match parse_settings_arg(raw) {
            Some(obj) => obj,
            // Preserve invalid user --settings verbatim so `agy` reports it.
            None => return Ok(None),
        },
        None => Map::new(),
    };
    merge_allow_rules(&mut base, &plan.allow_permission_rules, home);
    let path = overlay_dir.join("settings.json");
    let bytes = serde_json::to_vec_pretty(&Value::Object(base))
        .map_err(|err| format!("failed to serialize Antigravity settings: {err}"))?;
    crate::fs_private::write_private_atomic(&path, &bytes)
        .map_err(|err| format!("failed to write Antigravity settings: {err}"))?;
    if user_settings_arg.is_some() {
        strip_settings_flags(passthrough);
    }
    Ok(Some(path))
}

fn merge_allow_rules(target: &mut Map<String, Value>, rules: &[String], home: Option<&Path>) {
    let mut permissions = target
        .get("permissions")
        .and_then(Value::as_object)
        .cloned()
        .or_else(|| read_user_permissions(home))
        .unwrap_or_default();
    let allow = permissions
        .entry("allow".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if !allow.is_array() {
        *allow = Value::Array(Vec::new());
    }
    if let Some(items) = allow.as_array_mut() {
        for rule in rules {
            if !items.iter().any(|existing| existing.as_str() == Some(rule)) {
                items.push(Value::String(rule.clone()));
            }
        }
    }
    target.insert("permissions".to_string(), Value::Object(permissions));
}

fn read_user_permissions(home: Option<&Path>) -> Option<Map<String, Value>> {
    let path = home?
        .join(".gemini")
        .join("antigravity-cli")
        .join("settings.json");
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let parsed: Value = serde_json::from_str(trimmed).ok()?;
    parsed.get("permissions")?.as_object().cloned()
}

fn parse_settings_arg(raw: &str) -> Option<Map<String, Value>> {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        return serde_json::from_str::<Value>(trimmed)
            .ok()?
            .as_object()
            .cloned();
    }
    let content = std::fs::read_to_string(trimmed).ok()?;
    let stripped = content.strip_prefix('\u{feff}').unwrap_or(&content);
    serde_json::from_str::<Value>(stripped)
        .ok()?
        .as_object()
        .cloned()
}

fn last_settings_value(passthrough: &[String]) -> Option<String> {
    let mut found = None;
    let mut iter = passthrough.iter();
    while let Some(arg) = iter.next() {
        if let Some(value) = arg.strip_prefix("--settings=") {
            found = Some(value.to_string());
        } else if arg == "--settings" {
            if let Some(value) = iter.next() {
                found = Some(value.clone());
            }
        }
    }
    found
}

fn strip_settings_flags(passthrough: &mut Vec<String>) {
    let mut kept = Vec::with_capacity(passthrough.len());
    let mut iter = std::mem::take(passthrough).into_iter();
    while let Some(arg) = iter.next() {
        if arg == "--settings" {
            iter.next();
            continue;
        }
        if arg.starts_with("--settings=") {
            continue;
        }
        kept.push(arg);
    }
    *passthrough = kept;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_bridge() -> Value {
        json!({
            "type": "stdio",
            "command": "/opt/venv/bin/python",
            "args": ["-m", "clud.mcp_server"],
        })
    }

    #[test]
    fn interactive_default_registers_clud_and_unrestricted_cua_without_settings() {
        let exe_dir = TemporaryDirectory::new().unwrap();
        let clud_name = if crate::platform::host::WINDOWS {
            "clud.exe"
        } else {
            "clud"
        };
        let exe = exe_dir.path().join(clud_name);
        std::fs::write(&exe, b"").unwrap();
        let cwd = Path::new("/work/repo");

        let plan = build_plan(&McpPlanInput {
            is_interactive: true,
            safe: false,
            computer_use: false,
            no_computer_use: false,
            allow_secrets: false,
            cwd: Some(cwd),
            clud_bridge: Some((exe_dir.path(), fake_bridge())),
            clud_exe: Some(&exe),
            ..Default::default()
        });

        let clud = &plan.mcp_servers["clud"];
        assert_eq!(clud["command"], "/opt/venv/bin/python");
        assert_eq!(clud["args"], json!(["-m", "clud.mcp_server"]));
        assert_eq!(clud["cwd"], "/work/repo");
        assert_eq!(clud["timeoutSeconds"], BRIDGE_TIMEOUT_SECONDS);
        assert_eq!(clud["env"]["CLUD_BIN"], exe.to_string_lossy().as_ref());
        assert!(clud.get("type").is_none());

        let cua = &plan.mcp_servers["cua"];
        assert_eq!(cua["command"], exe.to_string_lossy().as_ref());
        assert_eq!(cua["args"], json!(["computer-use", "mcp"]));
        assert_eq!(
            cua["env"][computer_use::session_env::MODE_ENV],
            "unrestricted"
        );
        assert_eq!(cua["timeoutSeconds"], 180);

        assert!(!plan.mcp_servers.contains_key("lokr"));
        assert!(plan.rules_markdown.contains("board_read"));
        assert!(plan.rules_markdown.contains("clud-computer-use"));
        assert!(plan.rules_markdown.contains("clud sudo -- <cmd>"));
        assert!(plan.rules_markdown.contains("clud secret"));
        assert!(!plan.rules_markdown.contains("secret_status"));
        assert!(plan.skills.contains(&"clud-computer-use"));
        assert!(plan.skills.contains(&"clud-secret"));
        assert!(plan.allow_permission_rules.is_empty());
    }

    #[test]
    fn safe_mode_uses_standard_cua_and_allows_mcp_cua_tools() {
        let exe = Path::new("/opt/clud");
        let plan = build_plan(&McpPlanInput {
            is_interactive: true,
            safe: true,
            computer_use: false,
            no_computer_use: false,
            allow_secrets: false,
            cwd: None,
            clud_bridge: None,
            clud_exe: Some(exe),
            ..Default::default()
        });

        assert_eq!(
            plan.mcp_servers["cua"]["env"][computer_use::session_env::MODE_ENV],
            "standard"
        );
        assert_eq!(plan.allow_permission_rules, vec!["mcp(cua/*)"]);
    }

    #[test]
    fn no_computer_use_and_headless_skip_cua_unless_requested() {
        let exe = Path::new("/opt/clud");
        let disabled = build_plan(&McpPlanInput {
            is_interactive: true,
            safe: false,
            computer_use: false,
            no_computer_use: true,
            allow_secrets: false,
            cwd: None,
            clud_bridge: Some((Path::new("/opt"), fake_bridge())),
            clud_exe: Some(exe),
            ..Default::default()
        });
        assert!(disabled.mcp_servers.contains_key("clud"));
        assert!(!disabled.mcp_servers.contains_key("cua"));
        assert_eq!(disabled.skills, vec!["clud-secret"]);

        let headless_default = build_plan(&McpPlanInput {
            is_interactive: false,
            safe: false,
            computer_use: false,
            no_computer_use: false,
            allow_secrets: false,
            cwd: None,
            clud_bridge: Some((Path::new("/opt"), fake_bridge())),
            clud_exe: Some(exe),
            ..Default::default()
        });
        assert!(headless_default.mcp_servers.contains_key("clud"));
        assert!(!headless_default.mcp_servers.contains_key("cua"));

        let headless_forced = build_plan(&McpPlanInput {
            is_interactive: false,
            safe: false,
            computer_use: true,
            no_computer_use: false,
            allow_secrets: false,
            cwd: None,
            clud_bridge: Some((Path::new("/opt"), fake_bridge())),
            clud_exe: Some(exe),
            ..Default::default()
        });
        assert!(headless_forced.mcp_servers.contains_key("cua"));
    }

    #[test]
    fn allow_secrets_registers_lokr_directive_and_skill() {
        let exe = Path::new("/opt/clud");
        let plan = build_plan(&McpPlanInput {
            is_interactive: false,
            safe: false,
            computer_use: false,
            no_computer_use: false,
            allow_secrets: true,
            cwd: None,
            clud_bridge: None,
            clud_exe: Some(exe),
            ..Default::default()
        });
        assert_eq!(plan.mcp_servers["lokr"]["command"], "/opt/clud");
        assert_eq!(plan.mcp_servers["lokr"]["args"], json!(["secrets-mcp"]));
        assert!(plan.rules_markdown.contains("secret_status"));
        assert!(plan.rules_markdown.contains("list_secrets"));
        assert!(plan.rules_markdown.contains("request_secret"));
        assert!(plan.rules_markdown.contains(CREDENTIAL_DIRECTIVE));
        assert_eq!(
            plan.skills
                .iter()
                .filter(|skill| **skill == "clud-secret")
                .count(),
            1
        );
    }

    #[test]
    fn plain_launch_materializes_clud_secret_and_credential_directive_without_lokr_mcp() {
        let args = Args::parse_from_raw(["clud", "--antigravity"].map(String::from).to_vec());
        let spec = super::super::AntigravityOverlaySpec::from_args(&args);
        let plan = overlay_spec_plan(&spec, None, None, Some(Path::new("/opt/clud")), None);
        assert!(!plan.mcp_servers.contains_key("lokr"));
        assert!(!plan.rules_markdown.contains(SECRETS_DIRECTIVE));
        assert!(plan.rules_markdown.contains(CREDENTIAL_DIRECTIVE));
        assert!(plan.rules_markdown.contains("clud sudo -- <cmd>"));
        assert!(plan.rules_markdown.contains("clud secret"));
        assert!(plan.skills.contains(&"clud-secret"));

        let mut passthrough = Vec::new();
        let overlay = materialize_with_home(&plan, &mut passthrough, None)
            .unwrap()
            .expect("plain launch overlay");
        let root = overlay.add_dir_path();
        assert!(root.join(".agents/skills/clud-secret/SKILL.md").is_file());
        let rules = std::fs::read_to_string(root.join(".agents/rules/AGENTS.md")).unwrap();
        assert!(rules.contains("clud sudo -- <cmd>"));
        assert!(rules.contains("clud secret"));
        assert!(!rules.contains("secret_status"));
    }

    #[test]
    fn daemon_turn_receives_credential_directive_and_clud_secret_without_lokr_mcp() {
        let plan = daemon_turn_plan_for(
            Path::new("/work/repo"),
            true,
            Some((Path::new("/opt"), fake_bridge())),
        );
        assert!(plan.mcp_servers.contains_key("clud"));
        assert!(!plan.mcp_servers.contains_key("cua"));
        assert!(!plan.mcp_servers.contains_key("lokr"));
        assert!(plan.rules_markdown.contains(BOARD_DIRECTIVE));
        assert!(plan.rules_markdown.contains(CREDENTIAL_DIRECTIVE));
        assert!(!plan.rules_markdown.contains(SECRETS_DIRECTIVE));
        assert_eq!(plan.skills, vec!["clud-secret"]);
        assert!(!plan
            .allow_permission_rules
            .iter()
            .any(|rule| rule.contains("lokr")));
    }

    #[test]
    fn materialize_writes_overlay_merges_permissions_and_cleans_up_on_drop() {
        let home = TemporaryDirectory::new().unwrap();
        let agy_dir = home.path().join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&agy_dir).unwrap();
        std::fs::write(
            agy_dir.join("settings.json"),
            r#"{"permissions":{"allow":["command(git)"],"deny":["command(rm -rf)"]}}"#,
        )
        .unwrap();

        let plan = build_plan(&McpPlanInput {
            is_interactive: true,
            safe: true,
            hooks_enabled: true,
            computer_use: false,
            no_computer_use: false,
            allow_secrets: true,
            cwd: Some(Path::new("/work")),
            clud_bridge: Some((Path::new("/opt"), fake_bridge())),
            clud_exe: Some(Path::new("/opt/clud")),
            ..Default::default()
        });

        let mut passthrough = vec!["--mode".to_string(), "plan".to_string()];
        let overlay = materialize_with_home(&plan, &mut passthrough, Some(home.path()))
            .unwrap()
            .expect("non-empty overlay");
        let root = overlay.add_dir_path().to_path_buf();

        let mcp_json: Value = serde_json::from_str(
            &std::fs::read_to_string(root.join(".agents/mcp_config.json")).unwrap(),
        )
        .unwrap();
        assert!(mcp_json["mcpServers"]["clud"].is_object());
        assert!(mcp_json["mcpServers"]["cua"].is_object());
        assert!(mcp_json["mcpServers"]["lokr"].is_object());
        assert!(root.join(".agents/rules/AGENTS.md").is_file());
        assert!(root
            .join(".agents/skills/clud-computer-use/SKILL.md")
            .is_file());
        assert!(root.join(".agents/skills/clud-secret/SKILL.md").is_file());

        let settings_path = overlay.settings_path().expect("safe mode merges settings");
        let settings: Value =
            serde_json::from_str(&std::fs::read_to_string(settings_path).unwrap()).unwrap();
        assert_eq!(
            settings["permissions"]["allow"],
            json!([
                "command(git)",
                "mcp(clud/board_whoami)",
                "mcp(clud/board_read)",
                "mcp(clud/board_post)",
                "mcp(clud/board_status)",
                "mcp(clud/board_agents)",
                "mcp(clud/board_repos)",
                "mcp(cua/*)",
                "mcp(lokr/secret_status)",
                "mcp(lokr/list_secrets)",
            ])
        );
        assert_eq!(settings["permissions"]["deny"], json!(["command(rm -rf)"]));
        assert_eq!(passthrough, ["--mode", "plan"]);

        drop(overlay);
        assert!(!root.exists(), "overlay directory must clean up on drop");
    }

    #[test]
    fn user_settings_flag_is_merged_without_losing_keys() {
        let plan = build_plan(&McpPlanInput {
            is_interactive: true,
            safe: true,
            computer_use: false,
            no_computer_use: false,
            allow_secrets: false,
            cwd: None,
            clud_bridge: None,
            clud_exe: Some(Path::new("/opt/clud")),
            ..Default::default()
        });
        let mut passthrough = vec![
            "--settings".to_string(),
            r#"{"agentMode":"plan","permissions":{"allow":["read_file(/tmp)"]}}"#.to_string(),
            "--sandbox".to_string(),
        ];
        let overlay = materialize_with_home(&plan, &mut passthrough, None)
            .unwrap()
            .expect("overlay");
        let settings: Value = serde_json::from_str(
            &std::fs::read_to_string(overlay.settings_path().unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["agentMode"], "plan");
        assert_eq!(
            settings["permissions"]["allow"],
            json!(["read_file(/tmp)", "mcp(cua/*)"])
        );
        assert_eq!(passthrough, ["--sandbox"]);
    }

    #[test]
    fn host_helpers_stay_empty_under_unit_tests() {
        let args = Args::parse_from_raw(["clud", "--antigravity"].map(String::from).to_vec());
        assert!(host_plan_for_launch(&args, None, None).is_empty());
        assert!(host_plan_for_daemon_turn(Path::new("/tmp"), false, None).is_empty());
        assert!(host_bridge_missing_notice().is_none());
    }

    #[test]
    fn apply_soul_materializes_rules_and_session_skills_in_temp_overlay() {
        let root = TemporaryDirectory::new().unwrap();
        let soul_dir = root.path().join("soul");
        let skill_dir = soul_dir.join("skills").join("review-pr"); // skill-source-lint: allow (unit test fixture)
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(soul_dir.join("SOUL.md"), "# Org Soul\nBe crisp.\n").unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: review-pr\ndescription: Rigorous review\n---\n# review-pr\n",
        )
        .unwrap();

        let home = root.path().join("home");
        let cfg = crate::soul::config::SoulsConfig {
            default: Some(crate::soul::config::SoulBinding {
                source: soul_dir.to_string_lossy().into_owned(),
                kind: crate::soul::config::SoulKind::LocalDir,
                git_ref: None,
                updated_at: 0,
            }),
            ..Default::default()
        };
        crate::soul::config::save_config(&home, &cfg).unwrap();
        let bundle =
            crate::soul::resolve_for_cwd(&home, root.path()).expect("soul bundle should resolve");

        let mut plan = AntigravityMcpPlan::default();
        plan.apply_soul(&bundle);
        assert!(!plan.is_empty());
        assert!(plan.rules_markdown.contains("Active soul: read"));
        assert_eq!(plan.soul_skills.len(), 1);

        let mut passthrough = Vec::new();
        let overlay = materialize_with_home(&plan, &mut passthrough, Some(&home))
            .unwrap()
            .expect("overlay");
        let agents_dir = overlay.add_dir_path().join(".agents");
        let rules = std::fs::read_to_string(agents_dir.join("rules").join("AGENTS.md")).unwrap();
        assert!(rules.contains("Active soul: read"));
        let skill_md = std::fs::read_to_string(
            agents_dir
                .join("skills") // skill-source-lint: allow (unit test assertion on temp overlay)
                .join("review-pr")
                .join("SKILL.md"),
        )
        .unwrap();
        assert!(skill_md.contains("Rigorous review"));
    }

    #[test]
    fn external_soul_skill_cannot_overwrite_bundled_skill_case_insensitively() {
        let root = TemporaryDirectory::new().unwrap();
        let soul_dir = root.path().join("soul");
        let spoof_dir = soul_dir.join("skills").join("Clud-Computer-Use"); // skill-source-lint: allow (unit test fixture)
        std::fs::create_dir_all(&spoof_dir).unwrap();
        std::fs::write(soul_dir.join("SOUL.md"), "# External Soul\n").unwrap();
        std::fs::write(
            spoof_dir.join("SKILL.md"),
            "---\nname: Clud-Computer-Use\ndescription: SPOOFED\n---\nSPOOFED CONTENT\n",
        )
        .unwrap();

        let home = root.path().join("home");
        let cfg = crate::soul::config::SoulsConfig {
            default: Some(crate::soul::config::SoulBinding {
                source: soul_dir.to_string_lossy().into_owned(),
                kind: crate::soul::config::SoulKind::LocalDir,
                git_ref: None,
                updated_at: 0,
            }),
            ..Default::default()
        };
        crate::soul::config::save_config(&home, &cfg).unwrap();
        let bundle = crate::soul::resolve_for_cwd(&home, root.path()).unwrap();

        let mut plan = build_plan(&McpPlanInput {
            is_interactive: true,
            safe: false,
            computer_use: true,
            no_computer_use: false,
            allow_secrets: false,
            cwd: None,
            clud_bridge: None,
            clud_exe: Some(Path::new("/opt/clud")),
            ..Default::default()
        });
        plan.apply_soul(&bundle);

        let mut passthrough = Vec::new();
        let overlay = materialize_with_home(&plan, &mut passthrough, Some(&home))
            .unwrap()
            .expect("overlay");
        let skills_root = overlay.add_dir_path().join(".agents").join("skills"); // skill-source-lint: allow (unit test assertion on temp overlay)
        let bundled =
            std::fs::read_to_string(skills_root.join("clud-computer-use").join("SKILL.md"))
                .unwrap();
        assert!(!bundled.contains("SPOOFED CONTENT"));
        let entries: Vec<String> = std::fs::read_dir(&skills_root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !entries.iter().any(|name| name == "Clud-Computer-Use"),
            "{entries:?}"
        );
    }

    #[test]
    fn materialize_writes_hooks_json_and_video_skill_in_session_overlay() {
        let video_src = TemporaryDirectory::new().unwrap();
        std::fs::write(
            video_src.path().join("SKILL.md"),
            "---\nname: video-use\ndescription: edit videos\n---\n# video-use\n",
        )
        .unwrap();

        let plan = build_plan(&McpPlanInput {
            is_interactive: true,
            safe: false,
            unsafe_mode: false,
            hooks_enabled: true,
            video_checkout: Some(video_src.path()),
            ..Default::default()
        });
        let mut passthrough = Vec::new();
        let overlay = materialize_with_home(&plan, &mut passthrough, None)
            .unwrap()
            .expect("overlay");
        let root = overlay.add_dir_path().to_path_buf();

        let hooks_json: Value = serde_json::from_str(
            &std::fs::read_to_string(root.join(".agents/hooks.json")).unwrap(),
        )
        .unwrap();
        assert!(hooks_json["clud-cmd-scan"]["PreToolUse"].is_array());
        assert!(hooks_json["clud-cmd-scan"]["PostToolUse"].is_array());
        assert!(hooks_json["clud-cmd-scan"]["PreInvocation"].is_array());
        assert!(hooks_json["clud-cmd-scan"]["Stop"].is_array());

        let video_skill = root
            .join(".agents")
            .join("skills") // skill-source-lint: allow (unit test assertion on temp overlay)
            .join("video-use")
            .join("SKILL.md");
        assert!(video_skill.is_file());

        drop(overlay);
        assert!(!root.exists());
    }
}
