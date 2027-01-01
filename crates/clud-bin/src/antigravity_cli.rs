//! Direct Antigravity CLI launch and conversation selection.

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use running_process::CommandSpec;

use serde::{Deserialize, Serialize};

use crate::args::{Args, Command};
use crate::command::LaunchPlan;

mod history;
pub mod hooks;
mod installation;
pub(crate) mod mcp;

pub(crate) use installation::install as install_cli;
pub(crate) use installation::locate as locate_installed;

/// Serializable session-overlay parameters carried on [`LaunchPlan`] so both
/// direct foreground launches and long-lived daemon workers materialize the
/// identical session-scoped `--add-dir` overlay (MCP, hooks, soul, video-use)
/// and hold it for the child process's full lifetime.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AntigravityOverlaySpec {
    #[serde(default)]
    pub is_interactive: bool,
    #[serde(default)]
    pub safe: bool,
    #[serde(default)]
    pub unsafe_mode: bool,
    #[serde(default)]
    pub computer_use: bool,
    #[serde(default)]
    pub no_computer_use: bool,
    #[serde(default)]
    pub allow_secrets: bool,
    #[serde(default)]
    pub no_soul: bool,
    #[serde(default)]
    pub video_session: bool,
}

impl AntigravityOverlaySpec {
    pub(crate) fn from_args(args: &Args) -> Self {
        Self {
            is_interactive: is_interactive_session_command(args),
            safe: args.safe,
            unsafe_mode: args.unsafe_mode,
            computer_use: args.computer_use,
            no_computer_use: args.no_computer_use,
            allow_secrets: args.allow_secrets,
            no_soul: args.no_soul,
            video_session: matches!(args.command, Some(Command::Video(_))),
        }
    }
}

/// Top-level `clud` workflow subcommands supported with `--antigravity` / `--agy` / `--harness agy`.
const WORKFLOW_SUBCOMMANDS: &[&str] =
    &["do", "loop", "grind", "fix", "video", "up", "rebase", "run"];

const SKIP_PERMISSIONS_FLAG: &str = "--dangerously-skip-permissions";

const NATIVE_VALUE_FLAGS: &[&str] = &[
    "--add-dir",
    "--agent",
    "--conversation",
    "--input-format",
    "--json-schema",
    "--log-file",
    "--mode",
    "--output-format",
    "--print",
    "--print-timeout",
    "--project",
    "--prompt-interactive",
    "--settings",
    "-i",
];

const NATIVE_COMMANDS: &[&str] = &[
    "acp",
    "agent",
    "agents",
    "changelog",
    "conversations",
    "doctor",
    "help",
    "install",
    "mcp",
    "mic-serve",
    "models",
    "plugin",
    "plugins",
    "remote-control",
    "update",
];

fn clud_value_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--harness"
            | "--model"
            | "--effort"
            | "--resurrect-token"
            | "-p"
            | "--prompt"
            | "--daemon-state-dir"
            | "--name"
            | "--transcript"
            | "--backlog-size"
            | "--graphics"
            | "--graphics-image"
    )
}

fn clud_bool_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--antigravity"
            | "--agy"
            | "--last"
            | "--dry-run"
            | "--safe"
            | "--unsafe"
            | "--detach"
            | "--detachable"
            | "--experimental-daemon-centralized"
            | "--no-daemon-centralized"
            | "--unattended"
            | "--no-land"
            | "--no-fix-hooks"
            | "--fix-hooks"
            | "--computer-use"
            | "--no-computer-use"
            | "--no-soul"
            | "--allow-secrets"
            | "--verbose"
            | "-v"
            | "--no-dnd"
            | "--no-drag-drop"
            | "--no-daemon"
            | "--no-cpu-banner"
            | "--no-max-instances"
            | "--keep-orphans"
            | "--quiet-orphans"
            | "--explain-orphans"
            | "--subprocess"
            | "--pty"
    )
}

fn is_antigravity_harness_value(value: &str) -> bool {
    value.eq_ignore_ascii_case("antigravity") || value.eq_ignore_ascii_case("agy")
}

fn has_antigravity_flag(raw: &[String]) -> bool {
    use crate::args::{SPLITTER_SHORT_VALUE_FLAGS, SPLITTER_VALUE_FLAGS, TOP_LEVEL_SUBCOMMANDS};
    let mut candidates = raw.iter().skip(1).peekable();
    loop {
        match candidates.next().map(String::as_str) {
            Some("--antigravity" | "--agy") => return true,
            Some("--harness") => {
                let value = candidates.next().map(String::as_str);
                if value.is_some_and(is_antigravity_harness_value) {
                    return true;
                }
            }
            Some(arg)
                if arg
                    .strip_prefix("--harness=")
                    .is_some_and(is_antigravity_harness_value) =>
            {
                return true;
            }
            None | Some("--") => return false,
            Some(flag) if TOP_LEVEL_SUBCOMMANDS.contains(&flag) => return false,
            Some("-r" | "--resume")
                if candidates.peek().is_none_or(|next| next.starts_with('-')) => {}
            Some(flag)
                if SPLITTER_VALUE_FLAGS.contains(&flag)
                    || SPLITTER_SHORT_VALUE_FLAGS.contains(&flag)
                    || NATIVE_VALUE_FLAGS.contains(&flag) =>
            {
                candidates.next();
            }
            _ => {}
        }
    }
}

pub(crate) fn partition_args(raw: &[String]) -> Result<(Vec<String>, Vec<String>), String> {
    use crate::args::{
        SPLITTER_BOOL_FLAGS, SPLITTER_SHORT_BOOL_FLAGS, SPLITTER_SHORT_VALUE_FLAGS,
        SPLITTER_VALUE_FLAGS,
    };
    if !has_antigravity_flag(raw) {
        return Ok((raw.to_vec(), Vec::new()));
    }

    let mut clud = vec![raw[0].clone()];
    let mut native = Vec::new();
    let mut args = raw[1..].iter().peekable();
    while let Some(arg) = args.next() {
        let (flag, joined) = arg
            .split_once('=')
            .map_or((arg.as_str(), false), |(flag, _)| (flag, true));
        if arg == "--" {
            native.extend(args.cloned());
            break;
        }
        if NATIVE_COMMANDS.contains(&arg.as_str()) {
            native.push(arg.clone());
            native.extend(args.cloned());
            break;
        }
        if WORKFLOW_SUBCOMMANDS.contains(&arg.as_str()) {
            clud.push(arg.clone());
            while let Some(remaining) = args.next() {
                if remaining == "--" {
                    native.extend(args.cloned());
                    break;
                }
                clud.push(remaining.clone());
            }
            break;
        }
        if matches!(flag, "-c" | "--continue") {
            clud.push(arg.clone());
            if !joined
                && args
                    .peek()
                    .is_some_and(|value| value.parse::<usize>().is_ok())
            {
                clud.extend(args.next().cloned());
            }
            continue;
        }
        if matches!(flag, "-r" | "--resume") {
            let id = arg.split_once('=').map(|(_, id)| id).or_else(|| {
                args.next_if(|next| !next.starts_with('-'))
                    .map(String::as_str)
            });
            clud.push(format!("--resume={}", id.unwrap_or_default()));
            continue;
        }
        if clud_value_flag(flag) {
            clud.push(
                arg.strip_prefix("-p=")
                    .map_or_else(|| arg.clone(), |prompt| format!("--prompt={prompt}")),
            );
            if !joined {
                clud.extend(args.next().cloned());
            }
            continue;
        }
        if clud_bool_flag(flag) {
            clud.push(arg.clone());
            continue;
        }
        if NATIVE_VALUE_FLAGS.contains(&flag) {
            native.push(arg.clone());
            if !joined {
                native.extend(args.next().cloned());
            }
            continue;
        }
        if !matches!(flag, "--help" | "-h" | "--version" | "-V")
            && (SPLITTER_VALUE_FLAGS.contains(&flag)
                || SPLITTER_SHORT_VALUE_FLAGS.contains(&flag)
                || SPLITTER_BOOL_FLAGS.contains(&flag)
                || SPLITTER_SHORT_BOOL_FLAGS.contains(&flag))
        {
            return Err(format!(
                "clud option {flag} is unavailable with --antigravity"
            ));
        }
        native.push(arg.clone());
    }
    Ok((clud, native))
}

/// Live preparation for one foreground Antigravity session: resolved argv
/// (including any selected conversation and session-scoped `--add-dir` /
/// `--settings` MCP overlay) plus the overlay RAII guard that cleans up temp
/// files on exit.
pub struct PreparedForegroundLaunch {
    pub plan: LaunchPlan,
    pub selected_conversation: Option<String>,
    _overlay: Option<mcp::AntigravityOverlay>,
}

/// Resting terminal title for an Antigravity PTY session: names the active
/// soul (if any) and points at the `clud ui` dashboard.
pub(crate) fn resting_title(soul: Option<&crate::soul::SoulSessionSummary>) -> String {
    match soul {
        Some(summary) => format!("agy \u{b7} {} \u{b7} clud ui", summary.toast_label()),
        None => "agy \u{b7} clud ui".to_string(),
    }
}

/// Run `clud --antigravity doctor`: locate `agy` and invoke `agy --version`.
pub fn run_doctor() -> i32 {
    let Some(executable) = installation::locate() else {
        eprintln!(
            "Antigravity CLI (agy) was not found. Use `clud --antigravity install` or see {}.",
            installation::INSTALL_DOCS
        );
        return 127;
    };
    println!("Antigravity CLI at {}", executable.display());
    crate::backend_bootstrap::interactive_command_status(
        CommandSpec::Argv(vec![
            executable.to_string_lossy().into_owned(),
            "--version".into(),
        ]),
        None,
        None,
    )
    .unwrap_or_else(|error| {
        eprintln!("Antigravity CLI: {error}");
        1
    })
}

/// Run `clud --antigravity install`: install Google's Antigravity CLI when
/// absent, or forward `agy install` when already installed.
pub fn run_install(args: &Args) -> i32 {
    match installation::locate() {
        Some(executable) => {
            let argv = launch_argv(args, &executable.to_string_lossy(), None);
            crate::backend_bootstrap::interactive_command_status(
                CommandSpec::Argv(argv),
                None,
                None,
            )
            .unwrap_or_else(|error| {
                eprintln!("Antigravity CLI: {error}");
                1
            })
        }
        None => match installation::install() {
            Ok(path) => {
                println!("Installed Antigravity CLI at {}", path.display());
                0
            }
            Err(error) => {
                eprintln!("Antigravity CLI: {error}");
                1
            }
        },
    }
}

/// Run a non-session native Antigravity command (`acp`, `models`, `mcp`,
/// `conversations`, `--help`, `--version`, etc.) without starting a daemon,
/// materializing an MCP overlay, or recording session history.
pub fn run_native_utility(args: &Args) -> i32 {
    let Some(executable) = installation::locate() else {
        eprintln!(
            "Antigravity CLI (agy) was not found. Use `clud --antigravity install` or see {}.",
            installation::INSTALL_DOCS
        );
        return 127;
    };
    let argv = launch_argv(args, &executable.to_string_lossy(), None);
    crate::backend_bootstrap::interactive_command_status(CommandSpec::Argv(argv), None, None)
        .unwrap_or_else(|error| {
            eprintln!("Antigravity CLI: {error}");
            1
        })
}

/// Run the interactive history picker when `-c` / bare `--resume` was passed.
/// Returns `Ok(None)` when the user cancelled selection, `Ok(Some(None))` when
/// no picker was needed, or `Ok(Some(Some(id)))` when a conversation ID was
/// chosen (either from the picker or explicit `--resume=<id>`).
pub fn select_conversation_for_args(
    args: &Args,
    executable: &str,
) -> Result<Option<Option<String>>, String> {
    if picks_history(args) {
        let Some(id) = select_conversation(executable, args.continue_index)? else {
            return Ok(None);
        };
        Ok(Some(Some(id)))
    } else {
        Ok(Some(args.resume.as_ref().and_then(|id| id.clone())))
    }
}

/// Insert `--conversation <id>` into `plan.command` right after argv[0] when
/// not already present, adjusting `loop_markers.verification.worker_prompt_index`
/// if present.
pub fn inject_conversation_into_plan(plan: &mut LaunchPlan, conversation: &str) {
    if plan
        .command
        .iter()
        .any(|arg| arg == "--conversation" || arg.starts_with("--conversation="))
    {
        return;
    }
    insert_leading_flags(
        plan,
        &["--conversation".to_string(), conversation.to_string()],
    );
}

fn insert_leading_flags(plan: &mut LaunchPlan, flags: &[String]) {
    if flags.is_empty() || plan.command.is_empty() {
        return;
    }
    plan.command.splice(1..1, flags.iter().cloned());
    if let Some(verification) = plan
        .loop_markers
        .as_mut()
        .and_then(|markers| markers.verification.as_mut())
    {
        verification.worker_prompt_index += flags.len();
    }
}

/// Materialize the session-scoped Antigravity `--add-dir` overlay (MCP, hooks,
/// soul, video-use, and merged `--settings`) for a daemon worker and return
/// both the RAII overlay guard and the final argv to execute.
pub(crate) fn materialize_worker_overlay(
    plan: &LaunchPlan,
) -> Result<(Option<mcp::AntigravityOverlay>, Vec<String>), String> {
    let Some(spec) = plan.antigravity_overlay.as_ref() else {
        return Ok((None, plan.command.clone()));
    };
    let cwd = plan
        .cwd
        .as_deref()
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_dir().ok());
    let active_soul = crate::soul::resolve_for_host_launch(cwd.as_deref(), spec.no_soul, false);
    let mcp_plan = mcp::host_plan_for_overlay_spec(spec, cwd.as_deref(), active_soul.as_ref());
    let mut command = plan.command.clone();
    let overlay = mcp::materialize(&mcp_plan, &mut command)?;
    let mut extra = Vec::new();
    if let Some(o) = overlay.as_ref() {
        extra.push("--add-dir".to_string());
        extra.push(o.add_dir_path().to_string_lossy().into_owned());
        if let Some(settings) = o.settings_path() {
            extra.push("--settings".to_string());
            extra.push(settings.to_string_lossy().into_owned());
        }
    }
    if !extra.is_empty() && !command.is_empty() {
        command.splice(1..1, extra);
    }
    Ok((overlay, command))
}

/// Prepare a foreground Antigravity session right before `runner` spawns it:
/// run the interactive history picker when `-c` / bare `--resume` was passed,
/// materialize the session-scoped MCP/hooks/soul `--add-dir` overlay, and
/// inject the overlay flags into `plan.command` without discarding any
/// subcommand prompts already compiled into the plan. Returns `Ok(None)` when
/// the user cancelled history selection.
pub fn prepare_foreground_launch(
    args: &Args,
    plan: &LaunchPlan,
) -> Result<Option<PreparedForegroundLaunch>, String> {
    let executable = plan.command.first().map(String::as_str).unwrap_or("agy");
    let Some(selected_conversation) = select_conversation_for_args(args, executable)? else {
        return Ok(None);
    };
    let skip_overlay = skips_launch_setup(&args.passthrough);
    let mut prepared_plan = plan.clone();
    if let Some(conversation) = selected_conversation.as_deref() {
        inject_conversation_into_plan(&mut prepared_plan, conversation);
    }
    let cwd = prepared_plan
        .cwd
        .as_deref()
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_dir().ok());
    let active_soul = (!skip_overlay)
        .then(|| crate::soul::resolve_for_host_launch(cwd.as_deref(), args.no_soul, args.dry_run))
        .flatten();
    let overlay = if skip_overlay {
        None
    } else {
        let mcp_plan = mcp::host_plan_for_launch(args, cwd.as_deref(), active_soul.as_ref());
        let before_len = prepared_plan.command.len();
        let overlay = mcp::materialize(&mcp_plan, &mut prepared_plan.command)?;
        let removed = before_len.saturating_sub(prepared_plan.command.len());
        if removed > 0 {
            if let Some(verification) = prepared_plan
                .loop_markers
                .as_mut()
                .and_then(|markers| markers.verification.as_mut())
            {
                verification.worker_prompt_index =
                    verification.worker_prompt_index.saturating_sub(removed);
            }
        }
        overlay
    };
    let mut extra = Vec::new();
    if let Some(o) = overlay.as_ref() {
        extra.push("--add-dir".to_string());
        extra.push(o.add_dir_path().to_string_lossy().into_owned());
        if let Some(settings) = o.settings_path() {
            extra.push("--settings".to_string());
            extra.push(settings.to_string_lossy().into_owned());
        }
    }
    insert_leading_flags(&mut prepared_plan, &extra);
    if !args.dry_run && !skip_overlay && !args.no_daemon && io::stderr().is_terminal() {
        eprintln!("[clud] app menu / dashboard: run `clud ui`");
    }
    Ok(Some(PreparedForegroundLaunch {
        plan: prepared_plan,
        selected_conversation,
        _overlay: overlay,
    }))
}

/// Record a completed foreground Antigravity session in clud's unified
/// `session_history` store so bare `clud -c` / `--last` discovers it.
/// Best-effort: never fails or blocks exit.
pub fn record_foreground_session(
    args: &Args,
    plan: &LaunchPlan,
    selected_conversation: Option<&str>,
) {
    if args.dry_run || skips_launch_setup(&args.passthrough) {
        return;
    }
    let state_dir = match args
        .daemon_state_dir
        .clone()
        .map(Ok)
        .unwrap_or_else(crate::daemon::default_state_dir)
    {
        Ok(dir) => dir,
        Err(_) => return,
    };
    let cwd = match plan
        .cwd
        .as_deref()
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
    {
        Some(dir) => dir,
        None => return,
    };
    let executable = plan.command.first().map(String::as_str).unwrap_or("agy");
    let latest = if selected_conversation.is_none() {
        history::latest_for_cwd(executable, &cwd).ok().flatten()
    } else {
        None
    };
    let session_id = selected_conversation
        .map(str::to_string)
        .or_else(|| latest.as_ref().map(|item| item.session_id.clone()))
        .or_else(|| {
            std::env::var("CLUD_SESSION_ID")
                .ok()
                .map(|id| id.trim().to_string())
                .filter(|id| !id.is_empty())
        })
        .or_else(|| crate::session_history::new_session_uuid().ok());
    let Some(session_id) = session_id else {
        return;
    };
    let title = latest
        .as_ref()
        .and_then(|item| item.title.clone())
        .or_else(|| args.prompt.as_deref().and_then(truncate_session_title))
        .or_else(|| args.session_name.clone());
    let real_conversation_id = selected_conversation
        .map(str::to_string)
        .or_else(|| latest.as_ref().map(|item| item.session_id.clone()));
    let last_activity = latest.and_then(|item| item.updated_at);
    let _ = crate::session_history::record_antigravity_session(
        &state_dir,
        &cwd,
        session_id,
        title.clone(),
        args.model.clone(),
        last_activity,
    );
    // Only backfill a real conversation ID if hooks have not already bound one
    // for this token; never write CLUD_SESSION_ID or a fabricated UUID, and
    // never clobber a hook-observed ID with a sibling's `latest_for_cwd` (#3286).
    if let (Some(token), Some(conv_id)) = (
        crate::resurrect::active_token(args),
        real_conversation_id.as_deref(),
    ) {
        let already_bound = crate::resurrect::get_binding(Some(&state_dir), args.no_daemon, &token)
            .ok()
            .flatten()
            .is_some_and(|b| b.conversation_id.is_some());
        if !already_bound {
            let canonical = crate::session_history::index::canonical_cwd(&cwd);
            let _ = crate::resurrect::update_conversation(
                Some(&state_dir),
                args.no_daemon,
                &token,
                conv_id,
                Some(&canonical),
                Some(&crate::backend::HarnessName::Antigravity),
                title.as_deref(),
            );
        }
    }
}

fn truncate_session_title(prompt: &str) -> Option<String> {
    let first_line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let trimmed: String = first_line.chars().take(80).collect();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Build canonical argv for `command::builder` (`LaunchPlan`) without temporary
/// overlay paths (those are materialized right before spawn).
pub(crate) fn launch_argv_for_plan(args: &Args, executable: &str) -> Vec<String> {
    if args.passthrough == ["doctor"] {
        return vec![executable.to_string(), "--version".to_string()];
    }
    launch_argv(args, executable, None)
}

pub fn validate_passthrough(args: &Args) -> Result<(), &'static str> {
    if args.antigravity
        && args
            .harness
            .is_some_and(|harness| harness != crate::backend::HarnessSelection::Antigravity)
    {
        return Err("--antigravity cannot be combined with a different --harness");
    }
    if usize::from(args.continue_session)
        + usize::from(args.resume.is_some())
        + usize::from(args.last)
        > 1
    {
        return Err("choose one of --continue, --resume, or --last");
    }
    let mut native_args = args.passthrough.iter();
    while let Some(native_arg) = native_args.next() {
        let (flag, joined) = native_arg
            .split_once('=')
            .map_or((native_arg.as_str(), false), |(flag, _)| (flag, true));
        if NATIVE_COMMANDS.contains(&native_arg.as_str()) {
            if args.safe
                || args.unsafe_mode
                || args.computer_use
                || args.no_computer_use
                || args.no_soul
                || args.allow_secrets
                || args.prompt.is_some()
                || args.model.is_some()
                || args.effort.is_some()
                || args.continue_session
                || args.resume.is_some()
                || args.last
            {
                return Err("use Antigravity subcommand options after the subcommand name");
            }
            break;
        }
        if args.safe && flag == SKIP_PERMISSIONS_FLAG {
            return Err("--safe conflicts with --dangerously-skip-permissions");
        }
        if args.prompt.is_some()
            && matches!(
                flag,
                "--output-format" | "--print" | "--prompt" | "--prompt-interactive" | "-p" | "-i"
            )
        {
            return Err(
                "-p sets the prompt and stream-json output; omit native prompt and output flags",
            );
        }
        if (args.continue_session || args.resume.is_some() || args.last)
            && matches!(
                flag,
                "-c" | "--continue" | "-r" | "--resume" | "--conversation"
            )
        {
            return Err("clud already selects the conversation; omit native resume flags");
        }
        if !joined && NATIVE_VALUE_FLAGS.contains(&flag) {
            native_args.next();
        }
    }
    Ok(())
}

fn picks_history(args: &Args) -> bool {
    args.continue_session || args.resume == Some(None)
}

fn is_help_or_version(passthrough: &[String]) -> bool {
    let mut native_args = passthrough.iter();
    while let Some(native_arg) = native_args.next() {
        let (flag, joined) = native_arg
            .split_once('=')
            .map_or((native_arg.as_str(), false), |(flag, _)| (flag, true));
        if NATIVE_COMMANDS.contains(&native_arg.as_str()) {
            return false;
        }
        if matches!(flag, "-h" | "--help" | "-V" | "--version") {
            return true;
        }
        if !joined && NATIVE_VALUE_FLAGS.contains(&flag) {
            native_args.next();
        }
    }
    false
}

pub(crate) fn is_interactive_session_command(args: &Args) -> bool {
    if args.prompt.is_some() {
        return false;
    }
    match &args.command {
        Some(Command::Loop(_) | Command::Fix { .. } | Command::Up { .. } | Command::Rebase) => {
            return false
        }
        Some(Command::Do { .. } | Command::Grind { .. } | Command::Video(_)) => return true,
        _ => {}
    }
    let mut native_args = args.passthrough.iter();
    while let Some(native_arg) = native_args.next() {
        let (flag, joined) = native_arg
            .split_once('=')
            .map_or((native_arg.as_str(), false), |(flag, _)| (flag, true));
        if NATIVE_COMMANDS.contains(&native_arg.as_str()) {
            return false;
        }
        if matches!(
            flag,
            "-p" | "--print" | "--prompt" | "-h" | "--help" | "-V" | "--version"
        ) {
            return false;
        }
        if !joined && NATIVE_VALUE_FLAGS.contains(&flag) {
            native_args.next();
        }
    }
    true
}

pub fn skips_launch_setup(passthrough: &[String]) -> bool {
    is_native_subcommand(passthrough) || is_help_or_version(passthrough)
}

/// Typed child-environment overlay exported to `agy` so bundled clud skills
/// (`"$CLUD_EXE" tool run ...`, `"$CLUD_EXE" trash`, `"$CLUD_EXE" gc`) resolve
/// the active `clud` binary and detect that they are running inside `clud`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AntigravityRuntimeEnv {
    pub clud_exe: PathBuf,
    pub in_clud: bool,
}

impl AntigravityRuntimeEnv {
    pub fn apply(&self, env: &mut Vec<(String, String)>) {
        env.retain(|(key, _)| {
            !key.eq_ignore_ascii_case("IN_CLUD") && !key.eq_ignore_ascii_case("CLUD_EXE")
        });
        if self.in_clud {
            env.push(("IN_CLUD".to_string(), "1".to_string()));
        }
        let exe = self.clud_exe.to_string_lossy();
        if !exe.is_empty() {
            env.push(("CLUD_EXE".to_string(), exe.into_owned()));
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct AntigravityRuntimePrep {
    pub ensured_tools: bool,
    pub ran_global_setup: bool,
}

pub fn should_ensure_bundled_tools(args: &Args) -> bool {
    !args.dry_run && !skips_launch_setup(&args.passthrough)
}

pub fn should_run_global_setup(
    args: &Args,
    interactive_terminal: bool,
    scope: Option<crate::launch_setup::LaunchSetupScope>,
) -> bool {
    !args.dry_run
        && interactive_terminal
        && is_interactive_session_command(args)
        && !skips_launch_setup(&args.passthrough)
        && scope == Some(crate::launch_setup::LaunchSetupScope::Global)
}

/// Bundled-tool refresh plus Antigravity global skill setup for a resolved
/// scope. The unified foreground pipeline performs the same steps through
/// `tool_install::ensure_installed` and `configure_launch_setup`; this
/// home-injected form keeps the contract unit-testable.
pub fn prepare_launch_runtime_at(
    home: &Path,
    args: &Args,
    interactive_terminal: bool,
    override_scope: Option<crate::launch_setup::LaunchSetupScope>,
    out: &mut dyn Write,
) -> AntigravityRuntimePrep {
    let mut prep = AntigravityRuntimePrep::default();
    if should_ensure_bundled_tools(args) {
        crate::tool_install::ensure_installed_at(home);
        prep.ensured_tools = true;
    }
    let scope = override_scope
        .or_else(|| crate::clud_settings::load_launch_setup_scopes_read_only_at(home).antigravity);
    if prep.ensured_tools {
        let global = should_run_global_setup(args, interactive_terminal, scope);
        let effective = if global {
            crate::launch_setup::LaunchSetupScope::Global
        } else {
            crate::launch_setup::LaunchSetupScope::SessionOnly
        };
        if let Err(error) = crate::launch_setup::run_setup_at(
            home,
            effective,
            crate::backend::Backend::Antigravity,
            args.verbose,
            out,
        ) {
            let _ = writeln!(out, "[clud] note: launch setup failed: {error}");
        } else {
            prep.ran_global_setup = global;
        }
    }
    prep
}
/// True when piped stdin belongs to `agy` itself (e.g. `agy acp` JSON-RPC,
/// `--input-format stream-json`, or an explicit native print flag) rather than
/// being a clud piped prompt.
pub fn skips_piped_prompt(passthrough: &[String]) -> bool {
    if skips_launch_setup(passthrough) {
        return true;
    }
    let mut native_args = passthrough.iter();
    while let Some(native_arg) = native_args.next() {
        let (flag, joined) = native_arg
            .split_once('=')
            .map_or((native_arg.as_str(), false), |(flag, _)| (flag, true));
        if matches!(flag, "--input-format" | "--print" | "-p" | "--prompt") {
            return true;
        }
        if !joined && NATIVE_VALUE_FLAGS.contains(&flag) {
            native_args.next();
        }
    }
    false
}

#[cfg(test)]
fn uses_interactive_pty(args: &Args, interactive_tty: bool) -> bool {
    crate::backend::resolve_launch_mode(
        args.pty,
        args.subprocess,
        !is_interactive_session_command(args),
        interactive_tty,
    ) == crate::backend::LaunchMode::Pty
}

/// Ensure `CLUD_BOARD_OWNER` matches `CLUD_BOARD_ID` (or `CLUD_SESSION_ID`) so
/// nested `clud` calls inside a foreground Antigravity session recognize the
/// parent's board lease without clobbering it (#3055).
pub(crate) fn align_board_owner_env(env: &mut Vec<(String, String)>) {
    let existing_board_id = env
        .iter()
        .rev()
        .find(|(key, value)| key.eq_ignore_ascii_case("CLUD_BOARD_ID") && !value.trim().is_empty())
        .map(|(_, value)| value.trim().to_string());
    let existing_session_id = env
        .iter()
        .rev()
        .find(|(key, value)| {
            key.eq_ignore_ascii_case("CLUD_SESSION_ID") && !value.trim().is_empty()
        })
        .map(|(_, value)| value.trim().to_string());
    let has_owner = env.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case("CLUD_BOARD_OWNER") && !value.trim().is_empty()
    });
    if !has_owner {
        if let Some(owner) = existing_board_id.or(existing_session_id) {
            env.retain(|(key, _)| !key.eq_ignore_ascii_case("CLUD_BOARD_OWNER"));
            env.push(("CLUD_BOARD_OWNER".to_string(), owner));
        }
    }
}

/// Query `agy --version` with a short timeout for `clud doctor`.
pub(crate) fn probe_version(executable: &Path) -> Option<String> {
    let output = crate::subprocess::capture_separate(
        vec![
            executable.to_string_lossy().into_owned(),
            "--version".to_string(),
        ],
        Duration::from_secs(5),
    )
    .ok()?;
    if output.error.is_some() || output.exit != 0 {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
fn foreground_env() -> Vec<(String, String)> {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string));
    build_foreground_env(std::env::vars().collect(), exe.as_deref(), || {
        crate::session_history::new_session_uuid().ok()
    })
}

#[cfg(test)]
fn build_foreground_env(
    mut env: Vec<(String, String)>,
    exe: Option<&str>,
    mint_session_id: impl FnOnce() -> Option<String>,
) -> Vec<(String, String)> {
    let has_session = env.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case("CLUD_SESSION_ID") && !value.trim().is_empty()
    });
    if !has_session {
        if let Some(id) = mint_session_id() {
            env.retain(|(key, _)| !key.eq_ignore_ascii_case("CLUD_SESSION_ID"));
            env.push(("CLUD_SESSION_ID".to_string(), id));
        }
    }
    align_board_owner_env(&mut env);
    AntigravityRuntimeEnv {
        clud_exe: exe.map(PathBuf::from).unwrap_or_default(),
        in_clud: true,
    }
    .apply(&mut env);
    env
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum PermissionMode {
    #[default]
    SkipPermissions,
    Safe,
}

impl PermissionMode {
    pub(crate) const fn from_safe(safe: bool) -> Self {
        if safe {
            Self::Safe
        } else {
            Self::SkipPermissions
        }
    }
}

#[derive(Default)]
pub(crate) struct LaunchOptions<'a> {
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub conversation: Option<&'a str>,
    pub prompt: Option<&'a str>,
    pub prompt_interactive: Option<&'a str>,
    pub last: bool,
    pub permissions: PermissionMode,
    pub add_dir: Option<&'a str>,
    pub settings: Option<&'a str>,
}

impl LaunchOptions<'_> {
    pub(crate) fn argv(&self, executable: &str) -> Vec<String> {
        let mut argv = vec![executable.to_string()];
        if self.permissions == PermissionMode::SkipPermissions {
            argv.push(SKIP_PERMISSIONS_FLAG.into());
        }
        for (name, value) in [
            ("--model", self.model),
            ("--effort", self.effort),
            ("--conversation", self.conversation),
            ("--add-dir", self.add_dir),
            ("--settings", self.settings),
        ] {
            if let Some(value) = value {
                argv.extend([name.to_string(), value.to_string()]);
            }
        }
        if self.last {
            argv.push("--continue".into());
        }
        if let Some(prompt) = self.prompt_interactive {
            argv.extend(["--prompt-interactive".into(), prompt.into()]);
        }
        if let Some(prompt) = self.prompt {
            argv.extend([
                "--print".into(),
                prompt.into(),
                "--output-format".into(),
                "stream-json".into(),
            ]);
        }
        argv
    }
}

fn is_native_subcommand(passthrough: &[String]) -> bool {
    passthrough
        .first()
        .is_some_and(|arg| NATIVE_COMMANDS.contains(&arg.as_str()))
}

fn passthrough_has_skip_permissions(passthrough: &[String]) -> bool {
    let mut iter = passthrough.iter();
    while let Some(arg) = iter.next() {
        let (flag, joined) = arg
            .split_once('=')
            .map_or((arg.as_str(), false), |(flag, _)| (flag, true));
        if flag == SKIP_PERMISSIONS_FLAG {
            return true;
        }
        if !joined && NATIVE_VALUE_FLAGS.contains(&flag) {
            iter.next();
        }
    }
    false
}

fn launch_argv(args: &Args, executable: &str, conversation: Option<&str>) -> Vec<String> {
    launch_argv_with_overlay(
        args,
        executable,
        conversation,
        &args.passthrough,
        None,
        None,
    )
}

fn launch_argv_with_overlay(
    args: &Args,
    executable: &str,
    conversation: Option<&str>,
    passthrough: &[String],
    add_dir: Option<&str>,
    settings: Option<&str>,
) -> Vec<String> {
    let omit_skip_permissions = args.safe
        || is_native_subcommand(passthrough)
        || passthrough_has_skip_permissions(passthrough);
    let mut argv = LaunchOptions {
        model: args.model.as_deref(),
        effort: args.effort.as_deref(),
        conversation: conversation.or_else(|| args.resume.as_ref()?.as_deref()),
        prompt: args.prompt.as_deref(),
        prompt_interactive: None,
        last: args.last,
        permissions: PermissionMode::from_safe(omit_skip_permissions),
        add_dir,
        settings,
    }
    .argv(executable);
    argv.extend_from_slice(passthrough);
    argv
}

/// Build base Antigravity argv for a workflow subcommand, supplying either a
/// headless `--print <prompt> --output-format stream-json` or an interactive
/// `--prompt-interactive <prompt>`.
pub(crate) fn launch_argv_with_prompt(
    args: &Args,
    executable: &str,
    prompt: Option<&str>,
    prompt_interactive: Option<&str>,
) -> Vec<String> {
    let omit_skip_permissions = args.safe
        || is_native_subcommand(&args.passthrough)
        || passthrough_has_skip_permissions(&args.passthrough);
    let mut argv = LaunchOptions {
        model: args.model.as_deref(),
        effort: args.effort.as_deref(),
        conversation: args.resume.as_ref().and_then(Option::as_deref),
        prompt,
        prompt_interactive,
        last: args.last,
        permissions: PermissionMode::from_safe(omit_skip_permissions),
        add_dir: None,
        settings: None,
    }
    .argv(executable);
    argv.extend_from_slice(&args.passthrough);
    argv
}

fn select_conversation(executable: &str, index: Option<usize>) -> Result<Option<String>, String> {
    let input = io::stdin();
    if index.is_none() && !input.is_terminal() {
        return Err(
            "history selection needs a terminal; use -c N for a non-interactive selection".into(),
        );
    }
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let rows = match history::list(executable, &cwd) {
        Ok(rows) => rows,
        Err(acp_error) if index.is_some() => {
            // Non-interactive `-c N` must never silently fall back to `legacy_history()`,
            // which is global across every workspace and would hijack another directory's
            // conversation (#3286).
            return Err(format!(
                "could not list Antigravity conversations for {}: {acp_error}",
                cwd.display()
            ));
        }
        Err(acp_error) => legacy_history(executable)
            .map_err(|legacy_error| format!("{acp_error}; {legacy_error}"))?,
    };
    if rows.is_empty() {
        return Err(format!(
            "no saved Antigravity conversations found for {}",
            cwd.display()
        ));
    }
    let index = match index {
        Some(index) => index,
        None => match prompt_history(&input, &rows).map_err(|error| error.to_string())? {
            Some(index) => index,
            None => return Ok(None),
        },
    };
    rows.get(index)
        .map(|(id, _)| Some(id.clone()))
        .ok_or_else(|| {
            format!(
                "history choice {index} is out of range (0–{})",
                rows.len() - 1
            )
        })
}

fn legacy_history(executable: &str) -> Result<Vec<(String, String)>, String> {
    let argv = [
        executable,
        "conversations",
        "list",
        "--sort",
        "age",
        "--limit",
        "0",
    ]
    .map(String::from)
    .to_vec();
    let output = crate::subprocess::capture_separate(argv, Duration::from_secs(30))?;
    if let Some(error) = output.error {
        return Err(format!("could not list saved conversations: {error}"));
    }
    if output.exit != 0 {
        let error = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "could not list saved conversations ({}): {}",
            output.exit,
            error.trim()
        ));
    }
    let listing = String::from_utf8_lossy(&output.stdout);
    Ok(history_rows(&listing)
        .into_iter()
        .map(|(id, detail)| (id.to_string(), detail.to_string()))
        .collect())
}

fn history_rows(listing: &str) -> Vec<(&str, &str)> {
    // agy 1.5 emits a table, with --sort age starting at the oldest row.
    // Only rows starting with a conversation UUID are selection candidates.
    listing
        .lines()
        .rev()
        .filter_map(|line| {
            let (id, rest) = line.trim_start().split_once(char::is_whitespace)?;
            is_conversation_id(id).then_some((id, rest.trim()))
        })
        .collect()
}

fn is_conversation_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn prompt_history(input: &io::Stdin, rows: &[(String, String)]) -> io::Result<Option<usize>> {
    let mut menu = io::stderr().lock();
    writeln!(menu, "Recent Antigravity conversations (newest first)")?;
    for (index, (id, detail)) in rows.iter().enumerate() {
        let detail: String = detail.chars().filter(|ch| !ch.is_control()).collect();
        writeln!(menu, "  {index}: {detail}  [{id}]")?;
    }
    write!(menu, "Choose a conversation number (Enter to cancel): ")?;
    menu.flush()?;
    let mut choice = String::new();
    input.read_line(&mut choice)?;
    let choice = choice.trim();
    if choice.is_empty() {
        return Ok(None);
    }
    choice
        .parse()
        .map(Some)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "enter a conversation number"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(argv: &[&str]) -> Args {
        Args::parse_from_raw(argv.iter().map(|arg| (*arg).to_string()).collect())
    }

    #[test]
    fn agy_alias_uses_the_same_history_and_direct_native_options() {
        let invocation = |flag| parse(&["clud", flag, "-c", "0", "-p", "hello", "--mode", "plan"]);
        let canonical = invocation("--antigravity");
        let alias = invocation("--agy");
        assert!(alias.antigravity);
        assert!(picks_history(&alias));
        assert_eq!(alias.continue_index, Some(0));
        assert!(validate_passthrough(&alias).is_ok());
        assert_eq!(
            launch_argv(&alias, "agy", Some("selected")),
            launch_argv(&canonical, "agy", Some("selected"))
        );
    }

    #[test]
    fn direct_options_preserve_native_values_and_normalize_shared_options() {
        let args = parse(&[
            "clud",
            "--model",
            "models",
            "--antigravity",
            "--mode",
            "plan",
            "--add-dir",
            "--safe",
            "--add-dir=doctor",
            "--effort",
            "high",
            "--resume",
            "status",
            "-p",
            "update",
            "--print-timeout=10s",
        ]);
        assert!(validate_passthrough(&args).is_ok());
        assert_eq!(
            launch_argv(&args, "agy", None),
            [
                "agy",
                "--dangerously-skip-permissions",
                "--model",
                "models",
                "--effort",
                "high",
                "--conversation",
                "status",
                "--print",
                "update",
                "--output-format",
                "stream-json",
                "--mode",
                "plan",
                "--add-dir",
                "--safe",
                "--add-dir=doctor",
                "--print-timeout=10s"
            ]
        );
    }

    #[test]
    fn native_commands_keep_their_argv() {
        let args = parse(&[
            "clud",
            "--antigravity",
            "--dry-run",
            "acp",
            "--help",
            "--mode",
            "plan",
        ]);
        assert!(validate_passthrough(&args).is_ok());
        assert_eq!(
            launch_argv(&args, "agy", None),
            ["agy", "acp", "--help", "--mode", "plan"]
        );
    }

    #[test]
    fn normalizes_resume_forms_and_rejects_clashing_history_or_policy() {
        assert!(picks_history(&parse(&[
            "clud",
            "--resume",
            "--antigravity"
        ])));
        let last = parse(&["clud", "--antigravity", "--last"]);
        assert_eq!(
            launch_argv(&last, "agy", None),
            ["agy", "--dangerously-skip-permissions", "--continue"]
        );
        assert!(validate_passthrough(&parse(&[
            "clud",
            "--antigravity",
            "--last",
            "--conversation",
            "id",
        ]))
        .is_err());
        // Conflicting continuation flags are now rejected at clap parse time
        // across all harnesses (#3375), and `validate_passthrough` still guards
        // structurally constructed `Args` as defense in depth.
        assert!(Args::try_parse_from(["clud", "--antigravity", "-c", "--resume=id"]).is_err());
        let mut conflicting_struct = parse(&["clud", "--antigravity", "-c", "0"]);
        conflicting_struct.resume = Some(Some("id".to_string()));
        assert!(validate_passthrough(&conflicting_struct).is_err());
        assert!(validate_passthrough(&parse(&["clud", "--antigravity", "--unsafe"])).is_ok());
    }

    #[test]
    fn selector_values_do_not_change_the_backend() {
        for argv in [
            &["clud", "-p", "--antigravity"][..],
            &["clud", "-p", "--agy"][..],
            &["clud", "tool", "run", "--antigravity"][..],
            &["clud", "--", "--antigravity"][..],
        ] {
            let raw: Vec<_> = argv.iter().map(|x| (*x).to_string()).collect();
            assert_eq!(partition_args(&raw), Ok((raw, Vec::new())));
        }
    }

    #[test]
    fn history_ignores_headers_and_shows_newest_first() {
        let old = "07bded7d-8f7d-42e9-b861-5cd9273ad562";
        let new = "d98d0331-5827-4e47-9f53-e7b311b5bb2c";
        let listing = format!("Saved conversations: 2\n\nID  SIZE  MODIFIED  STATUS  TITLE\n{old}  1 KB  2026-11-29 22:08  idle  First title\n{new}  2 KB  2026-11-29 22:11  idle  Second title\n");
        let rows = history_rows(&listing);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], (new, "2 KB  2026-11-29 22:11  idle  Second title"));
        assert_eq!(rows[1].0, old);
    }

    #[test]
    fn print_uses_stream_json_and_can_resume_the_selected_conversation() {
        let args = Args::parse_from_raw(
            ["clud", "--antigravity", "-c", "-p", "hello"]
                .map(String::from)
                .to_vec(),
        );
        assert!(args.continue_session);
        assert_eq!(
            launch_argv(&args, "agy", Some("selected")),
            [
                "agy",
                "--dangerously-skip-permissions",
                "--conversation",
                "selected",
                "--print",
                "hello",
                "--output-format",
                "stream-json"
            ]
        );
    }

    #[test]
    fn yolo_is_default_and_safe_opts_out_while_preserving_subcommands() {
        for flag in ["--antigravity", "--agy"] {
            let default = parse(&["clud", flag]);
            assert!(validate_passthrough(&default).is_ok());
            assert_eq!(
                launch_argv(&default, "agy", None),
                ["agy", "--dangerously-skip-permissions"]
            );
        }

        let safe_sandbox = parse(&["clud", "--antigravity", "--safe", "--sandbox"]);
        assert!(validate_passthrough(&safe_sandbox).is_ok());
        assert_eq!(
            launch_argv(&safe_sandbox, "agy", None),
            ["agy", "--sandbox"]
        );

        let dedup = parse(&["clud", "--antigravity", "--dangerously-skip-permissions"]);
        assert!(validate_passthrough(&dedup).is_ok());
        assert_eq!(
            launch_argv(&dedup, "agy", None),
            ["agy", "--dangerously-skip-permissions"]
        );

        let subcommand = parse(&["clud", "--antigravity", "conversations", "list"]);
        assert!(validate_passthrough(&subcommand).is_ok());
        assert_eq!(
            launch_argv(&subcommand, "agy", None),
            ["agy", "conversations", "list"]
        );

        for invalid in [
            &[
                "clud",
                "--antigravity",
                "--safe",
                "--dangerously-skip-permissions",
            ][..],
            &[
                "clud",
                "--antigravity",
                "--safe",
                "--",
                "--dangerously-skip-permissions",
            ][..],
            &["clud", "--antigravity", "--safe", "acp"][..],
            &["clud", "--antigravity", "--unsafe", "acp"][..],
        ] {
            assert!(
                validate_passthrough(&parse(invalid)).is_err(),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn mcp_connector_flags_parse_and_reject_before_native_subcommands() {
        let with_cua = parse(&[
            "clud",
            "--antigravity",
            "--computer-use",
            "--allow-secrets",
            "-p",
            "check",
        ]);
        assert!(with_cua.computer_use);
        assert!(with_cua.allow_secrets);
        assert!(validate_passthrough(&with_cua).is_ok());

        let without_cua = parse(&["clud", "--antigravity", "--no-computer-use"]);
        assert!(without_cua.no_computer_use);
        assert!(validate_passthrough(&without_cua).is_ok());

        for invalid in [
            &["clud", "--antigravity", "--computer-use", "mcp", "list"][..],
            &["clud", "--antigravity", "--no-computer-use", "models"][..],
            &["clud", "--antigravity", "--allow-secrets", "acp"][..],
        ] {
            assert!(
                validate_passthrough(&parse(invalid)).is_err(),
                "{invalid:?}"
            );
        }

        let argv = launch_argv_with_overlay(
            &with_cua,
            "agy",
            None,
            &with_cua.passthrough,
            Some("/tmp/overlay"),
            Some("/tmp/overlay/settings.json"),
        );
        assert!(argv
            .windows(2)
            .any(|pair| pair == ["--add-dir", "/tmp/overlay"]));
        assert!(argv
            .windows(2)
            .any(|pair| pair == ["--settings", "/tmp/overlay/settings.json"]));

        let env = foreground_env();
        assert!(env.iter().any(|(k, v)| k == "IN_CLUD" && v == "1"));
        assert!(env
            .iter()
            .any(|(k, v)| k == "CLUD_SESSION_ID" && !v.is_empty()));
    }

    #[test]
    fn native_flags_cannot_override_print_format_or_history_selection() {
        for (flag, value) in [
            ("-p", "--output-format=text"),
            ("-p", "--prompt-interactive=other"),
            ("-c", "--conversation=other"),
            ("-c", "--continue"),
        ] {
            let cli_args = if flag == "-p" {
                vec!["clud", "--antigravity", flag, "hello", "--", value]
            } else {
                vec!["clud", "--antigravity", flag, "--", value]
            };
            let args = Args::parse_from_raw(cli_args.into_iter().map(String::from).collect());
            assert!(validate_passthrough(&args).is_err(), "{value}");
        }
    }

    #[test]
    fn interactive_sessions_use_pty_when_terminal_is_interactive() {
        for argv in [
            &["clud", "--antigravity"][..],
            &["clud", "--agy"][..],
            &["clud", "--antigravity", "-c"][..],
            &["clud", "--antigravity", "-c", "0"][..],
            &["clud", "--antigravity", "--resume", "conv-1"][..],
            &["clud", "--antigravity", "--last"][..],
            &["clud", "--antigravity", "--mode", "plan"][..],
            &["clud", "--antigravity", "-i", "start here"][..],
            &["clud", "--antigravity", "--add-dir", "--help"][..],
        ] {
            let args = parse(argv);
            assert!(is_interactive_session_command(&args), "{argv:?}");
            assert!(uses_interactive_pty(&args, true), "{argv:?}");
            assert!(!uses_interactive_pty(&args, false), "{argv:?}");
        }
    }

    #[test]
    fn print_mode_help_version_and_native_subcommands_stay_on_direct_subprocess() {
        for argv in [
            &["clud", "--antigravity", "-p", "hello"][..],
            &["clud", "--antigravity", "--prompt=hello"][..],
            &["clud", "--antigravity", "--", "--print", "hello"][..],
            &["clud", "--antigravity", "--", "-p", "hello"][..],
            &["clud", "--antigravity", "--help"][..],
            &["clud", "--antigravity", "-h"][..],
            &["clud", "--antigravity", "--version"][..],
            &["clud", "--antigravity", "--", "-V"][..],
            &["clud", "--antigravity", "mcp", "list"][..],
            &["clud", "--antigravity", "conversations", "list"][..],
            &["clud", "--antigravity", "acp"][..],
            &["clud", "--antigravity", "models"][..],
            &["clud", "--antigravity", "doctor"][..],
            &["clud", "--antigravity", "install"][..],
            &["clud", "--antigravity", "update"][..],
        ] {
            let args = parse(argv);
            assert!(!is_interactive_session_command(&args), "{argv:?}");
            assert!(!uses_interactive_pty(&args, true), "{argv:?}");
        }
    }

    #[test]
    fn help_and_version_skip_mcp_overlay_unless_flag_is_a_value() {
        for argv in [
            &["clud", "--antigravity", "--help"][..],
            &["clud", "--antigravity", "-h"][..],
            &["clud", "--antigravity", "--version"][..],
            &["clud", "--antigravity", "--", "-V"][..],
        ] {
            assert!(is_help_or_version(&parse(argv).passthrough), "{argv:?}");
        }
        for argv in [
            &["clud", "--antigravity"][..],
            &["clud", "--antigravity", "--add-dir", "--help"][..],
            &["clud", "--antigravity", "mcp", "--help"][..],
        ] {
            assert!(!is_help_or_version(&parse(argv).passthrough), "{argv:?}");
        }
    }

    #[test]
    fn foreground_env_aligns_session_id_and_board_owner() {
        let lookup = |env: &[(String, String)], key: &str| {
            env.iter()
                .rev()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v.clone())
        };

        // When neither CLUD_SESSION_ID nor CLUD_BOARD_ID is present, mints a
        // session id and aligns CLUD_BOARD_OWNER to it.
        let env = build_foreground_env(Vec::new(), Some("/opt/clud"), || {
            Some("agy-sess-1".to_string())
        });
        assert_eq!(
            lookup(&env, "CLUD_SESSION_ID").as_deref(),
            Some("agy-sess-1")
        );
        assert_eq!(
            lookup(&env, "CLUD_BOARD_OWNER").as_deref(),
            Some("agy-sess-1")
        );
        assert_eq!(lookup(&env, "IN_CLUD").as_deref(), Some("1"));
        assert_eq!(lookup(&env, "CLUD_EXE").as_deref(), Some("/opt/clud"));

        // Explicit CLUD_BOARD_ID takes precedence for CLUD_BOARD_OWNER.
        let env_named = build_foreground_env(
            vec![
                ("CLUD_SESSION_ID".into(), "sess-x".into()),
                ("CLUD_BOARD_ID".into(), "agy-named".into()),
            ],
            None,
            || Some("unused".to_string()),
        );
        assert_eq!(
            lookup(&env_named, "CLUD_BOARD_OWNER").as_deref(),
            Some("agy-named")
        );
    }

    #[test]
    fn harness_antigravity_and_agy_route_like_antigravity_shorthand() {
        let canonical = parse(&[
            "clud",
            "--antigravity",
            "-c",
            "0",
            "-p",
            "hello",
            "--mode",
            "plan",
        ]);
        for argv in [
            &[
                "clud",
                "--harness",
                "antigravity",
                "-c",
                "0",
                "-p",
                "hello",
                "--mode",
                "plan",
            ][..],
            &[
                "clud",
                "--harness",
                "agy",
                "-c",
                "0",
                "-p",
                "hello",
                "--mode",
                "plan",
            ][..],
            &[
                "clud",
                "--harness=antigravity",
                "-c",
                "0",
                "-p",
                "hello",
                "--mode",
                "plan",
            ][..],
            &[
                "clud",
                "--harness=agy",
                "-c",
                "0",
                "-p",
                "hello",
                "--mode",
                "plan",
            ][..],
            &[
                "clud",
                "--antigravity",
                "--harness",
                "agy",
                "-c",
                "0",
                "-p",
                "hello",
                "--mode",
                "plan",
            ][..],
        ] {
            let parsed = parse(argv);
            assert!(parsed.targets_antigravity(), "{argv:?}");
            assert_eq!(
                parsed.harness,
                Some(crate::backend::HarnessSelection::Antigravity),
                "{argv:?}"
            );
            assert!(validate_passthrough(&parsed).is_ok(), "{argv:?}");
            assert_eq!(
                launch_argv(&parsed, "agy", Some("selected")),
                launch_argv(&canonical, "agy", Some("selected")),
                "{argv:?}"
            );
        }

        let conflicting = parse(&["clud", "--antigravity", "--harness", "codex"]);
        assert!(validate_passthrough(&conflicting).is_err());

        for non_antigravity in [
            &["clud", "-p", "--harness=agy"][..],
            &["clud", "tool", "run", "--harness", "agy"][..],
            &["clud", "--", "--harness", "antigravity"][..],
        ] {
            let raw: Vec<_> = non_antigravity.iter().map(|x| (*x).to_string()).collect();
            assert_eq!(partition_args(&raw), Ok((raw, Vec::new())));
        }
    }

    #[test]
    fn verbose_dnd_and_launch_mode_flags_parse_with_antigravity() {
        let args = parse(&[
            "clud",
            "--antigravity",
            "--verbose",
            "--no-dnd",
            "--no-daemon",
        ]);
        assert!(args.verbose);
        assert!(args.no_dnd);
        assert!(args.no_daemon);
        assert!(validate_passthrough(&args).is_ok());

        let alias_dnd = parse(&["clud", "--antigravity", "--no-drag-drop"]);
        assert!(alias_dnd.no_dnd);
        assert!(validate_passthrough(&alias_dnd).is_ok());

        let forced_sub = parse(&["clud", "--antigravity", "--subprocess"]);
        assert!(forced_sub.subprocess);
        assert!(!uses_interactive_pty(&forced_sub, true));

        let forced_pty = parse(&["clud", "--antigravity", "--pty"]);
        assert!(forced_pty.pty);
        assert!(uses_interactive_pty(&forced_pty, false));
    }

    #[test]
    fn runtime_env_exports_clud_exe_and_in_clud_replacing_stale_values() {
        let mut env = vec![
            ("CLUD_EXE".to_string(), "/stale/clud".to_string()),
            ("in_clud".to_string(), "0".to_string()),
            ("KEEP_ME".to_string(), "yes".to_string()),
        ];
        AntigravityRuntimeEnv {
            clud_exe: PathBuf::from("/opt/new/clud"),
            in_clud: true,
        }
        .apply(&mut env);

        let clud_exe_entries: Vec<_> = env
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("CLUD_EXE"))
            .collect();
        let in_clud_entries: Vec<_> = env
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("IN_CLUD"))
            .collect();
        assert_eq!(
            clud_exe_entries,
            vec![&("CLUD_EXE".to_string(), "/opt/new/clud".to_string())]
        );
        assert_eq!(
            in_clud_entries,
            vec![&("IN_CLUD".to_string(), "1".to_string())]
        );
        assert!(env.iter().any(|(k, v)| k == "KEEP_ME" && v == "yes"));
    }

    #[test]
    fn runtime_prep_ensures_tools_only_on_non_dry_run_session_launches() {
        for argv in [
            &["clud", "--antigravity"][..],
            &["clud", "--antigravity", "-p", "hello"][..],
        ] {
            let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
            let mut out = Vec::new();
            let prep = prepare_launch_runtime_at(home.path(), &parse(argv), false, None, &mut out);
            assert!(prep.ensured_tools, "{argv:?}");
            assert!(home.path().join(".clud/tools").is_dir(), "{argv:?}");
        }

        for argv in [
            &["clud", "--antigravity", "--dry-run"][..],
            &["clud", "--antigravity", "doctor"][..],
            &["clud", "--antigravity", "install"][..],
            &["clud", "--antigravity", "acp"][..],
            &["clud", "--antigravity", "models"][..],
            &["clud", "--antigravity", "conversations", "list"][..],
            &["clud", "--antigravity", "--help"][..],
            &["clud", "--antigravity", "--version"][..],
        ] {
            let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
            let mut out = Vec::new();
            let prep = prepare_launch_runtime_at(home.path(), &parse(argv), true, None, &mut out);
            assert!(!prep.ensured_tools, "{argv:?}");
            assert!(!prep.ran_global_setup, "{argv:?}");
            assert!(!home.path().join(".clud/tools").exists(), "{argv:?}");
        }
    }

    #[test]
    fn phase2_flags_and_short_version_parse_cleanly_with_antigravity() {
        let args = parse(&[
            "clud",
            "--antigravity",
            "--no-cpu-banner",
            "--no-max-instances",
            "--name",
            "my-agy-session",
            "--keep-orphans",
            "--quiet-orphans",
            "--explain-orphans",
            "--graphics",
            "off",
        ]);
        assert!(args.no_cpu_banner);
        assert!(args.no_max_instances);
        assert!(args.passthrough.is_empty());
        assert_eq!(args.session_name.as_deref(), Some("my-agy-session"));
        assert!(args.keep_orphans);
        assert!(args.quiet_orphans);
        assert!(args.explain_orphans);
        assert!(validate_passthrough(&args).is_ok());

        // Short `-V` passes through as a native version flag without `--`.
        let short_ver = parse(&["clud", "--antigravity", "-V"]);
        assert_eq!(short_ver.passthrough, vec!["-V"]);
        assert!(is_help_or_version(&short_ver.passthrough));
        assert!(skips_launch_setup(&short_ver.passthrough));
        assert!(skips_piped_prompt(&short_ver.passthrough));
    }

    #[test]
    fn skips_piped_prompt_only_for_native_subcommands_help_and_explicit_input_modes() {
        for skip in [
            &["clud", "--antigravity", "acp"][..],
            &["clud", "--antigravity", "doctor"][..],
            &["clud", "--antigravity", "--help"][..],
            &["clud", "--antigravity", "-V"][..],
            &["clud", "--antigravity", "--input-format", "stream-json"][..],
            &["clud", "--antigravity", "--", "--print", "hi"][..],
        ] {
            let parsed = parse(skip);
            assert!(skips_piped_prompt(&parsed.passthrough), "{skip:?}");
        }
        for allow in [
            &["clud", "--antigravity"][..],
            &["clud", "--antigravity", "--dry-run"][..],
            &["clud", "--antigravity", "--safe", "--mode", "plan"][..],
            &["clud", "--harness", "agy", "--model", "gemini-2.5-pro"][..],
        ] {
            let parsed = parse(allow);
            assert!(!skips_piped_prompt(&parsed.passthrough), "{allow:?}");
        }
    }

    #[test]
    fn runtime_prep_installs_supported_skills_except_on_dry_run() {
        let setup_home = |with_global_scope: bool| {
            let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
            std::fs::create_dir_all(home.path().join(".gemini/antigravity-cli")).unwrap();
            if with_global_scope {
                std::fs::create_dir_all(home.path().join(".clud")).unwrap();
                std::fs::write(
                    home.path().join(".clud/settings.json"),
                    r#"{"launch_setup":{"antigravity":{"scope":"global"}}}"#,
                )
                .unwrap();
            }
            home
        };

        // Scope controls preferences, not skill availability.
        for (argv, interactive, with_global, override_scope) in [
            (
                &["clud", "--antigravity", "--dry-run"][..],
                true,
                true,
                None,
            ),
            (
                &["clud", "--antigravity", "-p", "hello"][..],
                true,
                true,
                None,
            ),
            (&["clud", "--antigravity"][..], false, true, None),
            (&["clud", "--antigravity"][..], true, false, None),
            (
                &["clud", "--antigravity"][..],
                true,
                true,
                Some(crate::launch_setup::LaunchSetupScope::SessionOnly),
            ),
        ] {
            let home = setup_home(with_global);
            let mut out = Vec::new();
            let prep = prepare_launch_runtime_at(
                home.path(),
                &parse(argv),
                interactive,
                override_scope,
                &mut out,
            );
            assert!(!prep.ran_global_setup, "{argv:?} interactive={interactive}");
            let skills = crate::skills::target_spec(crate::skills::SkillTarget::Antigravity)
                .skills_dir(home.path());
            assert_eq!(
                skills.join("clud-git/SKILL.md").exists(),
                !parse(argv).dry_run,
                "{argv:?}"
            );
            assert!(!skills.join("grind").exists());
        }

        // Interactive global launch installs Antigravity's 23 supported skills.
        let home = setup_home(true);
        let mut out = Vec::new();
        let prep = prepare_launch_runtime_at(
            home.path(),
            &parse(&["clud", "--antigravity"]),
            true,
            None,
            &mut out,
        );
        assert!(prep.ensured_tools);
        assert!(prep.ran_global_setup);
        assert!(home
            .path()
            .join(".gemini/config/skills/clud-git/SKILL.md") // skill-source-lint: allow (asserts install state, not a writer)
            .is_file());
    }

    #[test]
    fn launch_argv_for_plan_normalizes_doctor_and_standard_launches() {
        let doctor = parse(&["clud", "--antigravity", "doctor"]);
        assert_eq!(launch_argv_for_plan(&doctor, "agy"), ["agy", "--version"]);

        let prompted = parse(&["clud", "--antigravity", "-p", "check"]);
        assert_eq!(
            launch_argv_for_plan(&prompted, "/opt/agy"),
            [
                "/opt/agy",
                "--dangerously-skip-permissions",
                "--print",
                "check",
                "--output-format",
                "stream-json"
            ]
        );
    }

    #[test]
    fn record_foreground_session_persists_entry_into_session_history() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let state = dir.path().join("state");
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();

        let mut args = parse(&[
            "clud",
            "--antigravity",
            "--model",
            "gemini-2.5-pro",
            "-p",
            "Inspect failing tests\nsecond line",
        ]);
        args.daemon_state_dir = Some(state.clone());
        let plan =
            crate::command::build_launch_plan(&args, crate::backend::Backend::Antigravity, "agy");
        let mut plan = plan;
        plan.cwd = Some(cwd.to_string_lossy().into_owned());

        record_foreground_session(&args, &plan, Some("d98d0331-5827-4e47-9f53-e7b311b5bb2c"));

        let canonical = crate::session_history::index::canonical_cwd(&cwd);
        let idx = crate::session_history::index::read(&state, &canonical);
        let entry = idx
            .find("d98d0331-5827-4e47-9f53-e7b311b5bb2c")
            .expect("antigravity session recorded");
        assert_eq!(
            entry.route,
            crate::session_history::index::Route::Antigravity
        );
        assert_eq!(entry.model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(entry.title.as_deref(), Some("Inspect failing tests"));
    }

    #[test]
    fn detach_detachable_transcript_and_centralized_flags_parse_and_route_to_daemon() {
        for argv in [
            &["clud", "--antigravity", "--detach"][..],
            &["clud", "--agy", "--detachable"][..],
            &["clud", "--harness", "agy", "--transcript", "/tmp/agy.log"][..],
            &[
                "clud",
                "--antigravity",
                "--experimental-daemon-centralized",
                "--backlog-size",
                "512k",
            ][..],
        ] {
            let parsed = parse(argv);
            assert!(
                validate_passthrough(&parsed).is_ok(),
                "flags should be valid: {argv:?}"
            );
            assert!(
                crate::daemon::experimental_enabled(&parsed),
                "centralized daemon should be enabled for {argv:?}"
            );
        }

        let transcript = parse(&[
            "clud",
            "--antigravity",
            "--transcript",
            "/tmp/out.txt",
            "-p",
            "hello",
        ]);
        assert_eq!(
            transcript.transcript.as_deref(),
            Some(Path::new("/tmp/out.txt"))
        );
        assert_eq!(transcript.prompt.as_deref(), Some("hello"));
    }

    #[test]
    fn workflow_subcommands_partition_into_clud_and_preserve_passthrough() {
        let do_args = parse(&["clud", "--antigravity", "do", "fix #42"]);
        assert!(do_args.antigravity);
        assert!(matches!(
            do_args.command,
            Some(Command::Do {
                target: Some(ref target)
            }) if target == "fix #42"
        ));

        let loop_args = parse(&[
            "clud",
            "--harness",
            "agy",
            "loop",
            "--loop-count",
            "3",
            "ship phase 4",
            "--",
            "--mode",
            "auto",
        ]);
        assert_eq!(
            loop_args.harness,
            Some(crate::backend::HarnessSelection::Antigravity)
        );
        assert!(matches!(
            loop_args.command,
            Some(Command::Loop(ref opts))
                if opts.loop_count == 3 && opts.task.as_deref() == Some("ship phase 4")
        ));
        assert_eq!(loop_args.passthrough, ["--mode", "auto"]);

        let grind_args = parse(&[
            "clud",
            "--agy",
            "grind",
            "https://github.com/talos-hq/clud/issues",
        ]);
        assert!(matches!(
            grind_args.command,
            Some(Command::Grind { url: Some(ref u) })
                if u == "https://github.com/talos-hq/clud/issues"
        ));

        let fix_args = parse(&["clud", "--antigravity", "fix"]);
        assert!(matches!(fix_args.command, Some(Command::Fix { url: None })));

        let video_args = parse(&["clud", "--antigravity", "video"]);
        assert!(matches!(video_args.command, Some(Command::Video(_))));
    }

    #[test]
    fn inject_conversation_shifts_loop_verifier_prompt_index() {
        let args = parse(&["clud", "--antigravity", "loop", "finish task"]);
        let mut plan =
            crate::command::build_launch_plan(&args, crate::backend::Backend::Antigravity, "agy");
        let before_idx = plan
            .loop_markers
            .as_ref()
            .and_then(|m| m.verification.as_ref())
            .expect("loop verification")
            .worker_prompt_index;
        let expected_prompt = plan.command[before_idx].clone();

        inject_conversation_into_plan(&mut plan, "conv-123");

        let after_idx = plan
            .loop_markers
            .as_ref()
            .and_then(|m| m.verification.as_ref())
            .expect("loop verification")
            .worker_prompt_index;
        assert_eq!(after_idx, before_idx + 2);
        assert_eq!(plan.command[after_idx], expected_prompt);
        assert!(plan
            .command
            .windows(2)
            .any(|pair| pair == ["--conversation", "conv-123"]));
    }

    #[test]
    fn resting_title_names_soul_and_dashboard() {
        let soul = crate::soul::SoulSessionSummary {
            layers: vec![crate::soul::SoulLayerSummary {
                scope: "org:talos-hq".into(),
                org: Some("talos-hq".into()),
                name: "Talos Soul".into(),
                source: "https://github.com/talos-hq/.github".into(),
                soul_path: "/tmp/SOUL.md".into(),
                auto_discovered: true,
                skill_count: 1,
            }],
            skills: vec!["advisor".into()],
        };
        let title = resting_title(Some(&soul));
        assert!(title.contains("Talos Soul"), "{title}");
        assert!(title.contains("[org:talos-hq, auto]"), "{title}");
        assert!(title.ends_with("clud ui"), "{title}");
        assert_eq!(resting_title(None), "agy \u{b7} clud ui");
    }
}
