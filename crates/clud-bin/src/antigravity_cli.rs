//! Direct Antigravity CLI launch and conversation selection.

use std::io::{self, IsTerminal, Write};
use std::time::Duration;

use running_process::pty::NativePtyProcess;
use running_process::CommandSpec;

use crate::args::Args;
use crate::paste_image::ClipboardPasteFormat;
use crate::session::{PasteInputOptions, PumpExtras, RawTerminalGuard};

mod history;
mod installation;
pub(crate) mod mcp;

pub(crate) use installation::install as install_cli;
pub(crate) use installation::locate as locate_installed;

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
        "--harness" | "--model" | "--effort" | "-p" | "--prompt" | "--daemon-state-dir"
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
            | "--computer-use"
            | "--no-computer-use"
            | "--no-soul"
            | "--allow-secrets"
            | "--verbose"
            | "-v"
            | "--no-dnd"
            | "--no-drag-drop"
            | "--no-daemon"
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
        if !matches!(flag, "--help" | "-h" | "--version")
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

pub fn run(args: &Args) -> i32 {
    if let Err(error) = validate_passthrough(args) {
        eprintln!("Antigravity CLI: {error}");
        return 2;
    }
    let doctor = args.passthrough == ["doctor"];
    if args.dry_run {
        let command = if doctor {
            vec!["agy".into(), "--version".into()]
        } else {
            launch_argv(args, "agy", None)
        };
        let mut payload = serde_json::json!({
            "command": command,
            "select_history": picks_history(args),
            "history_index": args.continue_index,
        });
        if !doctor
            && !is_native_subcommand(&args.passthrough)
            && !is_help_or_version(&args.passthrough)
        {
            let cwd = std::env::current_dir().ok();
            let active_soul =
                crate::soul::resolve_for_host_launch(cwd.as_deref(), args.no_soul, true);
            let mcp_plan = mcp::host_plan_for_launch(args, cwd.as_deref(), active_soul.as_ref());
            if !mcp_plan.mcp_servers.is_empty() {
                payload["mcp_servers"] = serde_json::Value::Object(mcp_plan.mcp_servers);
            }
            if !mcp_plan.allow_permission_rules.is_empty() {
                payload["settings_permissions_allow"] =
                    serde_json::json!(mcp_plan.allow_permission_rules);
            }
            if let Some(soul) = active_soul.as_ref() {
                payload["soul"] = serde_json::json!(soul.summary());
            }
        }
        println!("{payload}");
        return 0;
    }
    let executable = match installation::locate() {
        Some(path) => path,
        None if args.passthrough == ["install"] => match installation::install() {
            Ok(path) => {
                println!("Installed Antigravity CLI at {}", path.display());
                return 0;
            }
            Err(error) => {
                eprintln!("Antigravity CLI: {error}");
                return 1;
            }
        },
        None => {
            eprintln!(
                "Antigravity CLI (agy) was not found. Use `clud --antigravity install` or see {}.",
                installation::INSTALL_DOCS
            );
            return 127;
        }
    };
    if doctor {
        println!("Antigravity CLI at {}", executable.display());
        return crate::backend_bootstrap::interactive_command_status(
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
        });
    }
    match launch(args, &executable.to_string_lossy()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("Antigravity CLI: {error}");
            1
        }
    }
}

fn validate_passthrough(args: &Args) -> Result<(), &'static str> {
    if args.antigravity
        && args
            .harness
            .is_some_and(|harness| harness != crate::backend::HarnessSelection::Antigravity)
    {
        return Err("--antigravity cannot be combined with a different --harness");
    }
    if args.unsafe_mode {
        return Err(
            "clud --unsafe is unavailable for Antigravity; clud safety hooks do not run on agy",
        );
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

fn is_interactive_session_command(args: &Args) -> bool {
    if args.prompt.is_some() {
        return false;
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

pub(crate) fn skips_launch_setup(passthrough: &[String]) -> bool {
    is_native_subcommand(passthrough) || is_help_or_version(passthrough)
}

fn uses_interactive_pty(args: &Args, interactive_tty: bool) -> bool {
    if args.subprocess {
        return false;
    }
    if args.pty {
        return true;
    }
    interactive_tty && is_interactive_session_command(args)
}

fn launch(args: &Args, executable: &str) -> Result<i32, String> {
    let selected = if picks_history(args) {
        let Some(id) = select_conversation(executable, args.continue_index)? else {
            return Ok(0);
        };
        Some(id)
    } else {
        None
    };
    let skip_overlay =
        is_native_subcommand(&args.passthrough) || is_help_or_version(&args.passthrough);
    let mut passthrough = args.passthrough.clone();
    let cwd = std::env::current_dir().ok();
    let _board_presence = (!args.no_daemon && !args.dry_run && !skip_overlay).then(|| {
        crate::daemon::start_foreground_board_presence_for(
            args.daemon_state_dir.as_deref(),
            cwd.as_deref(),
            "antigravity",
        )
    });
    let active_soul = (!skip_overlay)
        .then(|| crate::soul::resolve_for_host_launch(cwd.as_deref(), args.no_soul, args.dry_run))
        .flatten();
    let overlay = if skip_overlay {
        None
    } else {
        if io::stderr().is_terminal() {
            if let Some(notice) = mcp::host_bridge_missing_notice() {
                eprintln!("{notice}");
            }
        }
        let plan = mcp::host_plan_for_launch(args, cwd.as_deref(), active_soul.as_ref());
        mcp::materialize(&plan, &mut passthrough)?
    };
    let soul_summary = active_soul
        .as_ref()
        .map(crate::soul::ActiveSoulBundle::summary);
    if let Some(ref soul) = active_soul {
        if !args.dry_run {
            soul.emit_launch_notice();
        }
    }
    if !args.dry_run && !skip_overlay && !args.no_daemon && io::stderr().is_terminal() {
        eprintln!("[clud] app menu / dashboard: run `clud ui`");
    }
    let add_dir = overlay
        .as_ref()
        .map(|o| o.add_dir_path().to_string_lossy().into_owned());
    let settings = overlay
        .as_ref()
        .and_then(|o| o.settings_path())
        .map(|p| p.to_string_lossy().into_owned());
    let argv = launch_argv_with_overlay(
        args,
        executable,
        selected.as_deref(),
        &passthrough,
        add_dir.as_deref(),
        settings.as_deref(),
    );
    let env = (!skip_overlay).then(|| foreground_env_with_soul(active_soul.as_ref()));
    let interactive_tty = crate::session::terminals_are_interactive();
    let use_pty = uses_interactive_pty(args, interactive_tty);
    let launch_log = (!args.dry_run && !skip_overlay)
        .then(|| {
            start_antigravity_launch_log(args, cwd.as_deref(), &argv, use_pty, soul_summary.clone())
        })
        .flatten();
    let status = if use_pty {
        launch_interactive_pty(args, argv, env, soul_summary.as_ref())
    } else {
        if is_interactive_session_command(args) {
            crate::session::warn_if_mintty_without_console();
        }
        crate::backend_bootstrap::interactive_command_status(CommandSpec::Argv(argv), None, env)
    };
    if let Some(handle) = launch_log {
        let exit_code = status.as_ref().copied().unwrap_or(1);
        handle.finish(exit_code);
    }
    drop(overlay);
    status
}

fn start_antigravity_launch_log(
    args: &Args,
    cwd: Option<&std::path::Path>,
    command: &[String],
    use_pty: bool,
    soul: Option<crate::soul::SoulSessionSummary>,
) -> Option<crate::launch_log::LaunchLogHandle> {
    let state_dir = args
        .daemon_state_dir
        .clone()
        .or_else(|| crate::daemon::default_state_dir().ok())?;
    crate::launch_log::start_direct_launch(
        &state_dir,
        crate::launch_log::DirectLaunchRecord {
            source: "direct".to_string(),
            backend: "antigravity".to_string(),
            launch_mode: if use_pty { "pty" } else { "subprocess" }.to_string(),
            cwd: cwd.map(|p| p.display().to_string()),
            command: command.to_vec(),
            clud_argv: std::env::args().collect(),
            soul,
        },
    )
    .ok()
}

fn antigravity_resting_title(soul: Option<&crate::soul::SoulSessionSummary>) -> String {
    match soul {
        Some(summary) => format!("agy \u{b7} {} \u{b7} clud ui", summary.toast_label()),
        None => "agy \u{b7} clud ui".to_string(),
    }
}

fn build_antigravity_toast_options_for_tier(
    tier: crate::toast::tier::ToastTier,
    rows: u16,
    cols: u16,
    soul: Option<&crate::soul::SoulSessionSummary>,
) -> crate::toast::compositor::ToastPumpOptions {
    let hub = crate::toast::ToastHub::new();
    let sink = crate::toast::ToastSink::Hub(std::sync::Arc::clone(&hub));
    crate::toast::launch::publish_demo_toast(&sink);
    crate::toast::launch::publish_soul_toast(&sink, soul);
    crate::toast::compositor::ToastPumpOptions {
        hub,
        tier,
        fallback: crate::toast::compositor::Fallback::Title,
        usage: None,
        rows,
        cols,
        image_id: crate::toast::kitty::image_id_for_process(std::process::id()),
        process_gear: true,
        resting_title: Some(antigravity_resting_title(soul)),
    }
}

fn build_antigravity_toast_options(
    rows: u16,
    cols: u16,
    soul: Option<&crate::soul::SoulSessionSummary>,
) -> Option<crate::toast::compositor::ToastPumpOptions> {
    let settings = crate::clud_settings::load_toast_settings().unwrap_or_default();
    if !settings.enabled {
        return None;
    }
    let caps = crate::graphics::detect_current_terminal();
    let env = |name: &str| std::env::var(name).ok();
    let decision =
        crate::toast::tier::decide(Some(&caps), &env, false, crate::platform::host::WINDOWS);
    if decision.tier == crate::toast::tier::ToastTier::Off {
        return None;
    }
    Some(build_antigravity_toast_options_for_tier(
        decision.tier,
        rows,
        cols,
        soul,
    ))
}

fn launch_interactive_pty(
    args: &Args,
    argv: Vec<String>,
    env: Option<Vec<(String, String)>>,
    soul: Option<&crate::soul::SoulSessionSummary>,
) -> Result<i32, String> {
    let interrupted = crate::startup::install_ctrl_c_flag(args.verbose);
    let dnd_enabled = crate::startup::should_register_drop_target(args);
    let (_dnd_guard, dnd_rx) =
        crate::platform::runner_execution::register_dnd_pty_bracketed(dnd_enabled);
    let (rows, cols) = crate::runner::get_terminal_size();
    let process = NativePtyProcess::new(argv, None, env, rows, cols, None)
        .map_err(|err| format!("failed to create pty: {err}"))?;
    process.set_echo(false);
    process
        .start_impl()
        .map_err(|err| format!("failed to start pty: {err}"))?;

    // Preserve the Windows console-mode capture invariant (#141, #575):
    // start the native console reader BEFORE enabling VT input so it snapshots
    // the original console mode, and drop the guards in strict reverse order.
    let (console_input_rx, console_input_guard) =
        crate::platform::runner_execution::spawn_console_input_for_iteration_with_paste_format(
            ClipboardPasteFormat::BracketedPath,
        );
    let console_guard = crate::console_setup::enable_console_vt_input();
    let raw_guard = crate::session::enter_raw_mode_if_tty();
    let extra_rx = crate::runner::merge_extra_rx(dnd_rx, console_input_rx);
    let mut hooks = crate::voice::VoiceMode::from_env();
    let toasts = build_antigravity_toast_options(rows, cols, soul);
    let exit_code = crate::session::run_raw_pty_pump_with_extras(
        &process,
        interrupted.as_ref(),
        &mut hooks,
        io::stdin(),
        extra_rx,
        args.verbose,
        PumpExtras {
            toasts,
            keyboard_enhancement_tracker: raw_guard
                .as_ref()
                .map(RawTerminalGuard::child_keyboard_enhancement_tracker),
            paste: PasteInputOptions::antigravity(),
            ..PumpExtras::default()
        },
    );
    if let Some(guard) = raw_guard.as_ref() {
        guard.restore_child_terminal_state();
    }
    drop(raw_guard);
    drop(console_guard);
    crate::platform::runner_execution::end_console_input_iteration(console_input_guard);
    Ok(crate::runner::normalize_exit_code(exit_code))
}

fn foreground_env_with_soul(soul: Option<&crate::soul::ActiveSoulBundle>) -> Vec<(String, String)> {
    let mut env = foreground_env();
    env.retain(|(key, _)| !crate::soul::is_soul_strip_key(key));
    if let Some(bundle) = soul {
        env.extend(bundle.env_vars());
    }
    env
}

fn foreground_env() -> Vec<(String, String)> {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string));
    build_foreground_env(std::env::vars().collect(), exe.as_deref(), || {
        crate::session_history::new_session_uuid().ok()
    })
}

fn build_foreground_env(
    mut env: Vec<(String, String)>,
    exe: Option<&str>,
    mint_session_id: impl FnOnce() -> Option<String>,
) -> Vec<(String, String)> {
    let existing_session = env
        .iter()
        .rev()
        .find(|(key, value)| {
            key.eq_ignore_ascii_case("CLUD_SESSION_ID") && !value.trim().is_empty()
        })
        .map(|(_, value)| value.trim().to_string());
    let session_id = match existing_session {
        Some(id) => Some(id),
        None => {
            let minted = mint_session_id();
            if let Some(ref id) = minted {
                env.retain(|(key, _)| !key.eq_ignore_ascii_case("CLUD_SESSION_ID"));
                env.push(("CLUD_SESSION_ID".to_string(), id.clone()));
            }
            minted
        }
    };
    let existing_board_id = env
        .iter()
        .rev()
        .find(|(key, value)| key.eq_ignore_ascii_case("CLUD_BOARD_ID") && !value.trim().is_empty())
        .map(|(_, value)| value.trim().to_string());
    let has_owner = env.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case("CLUD_BOARD_OWNER") && !value.trim().is_empty()
    });
    if !has_owner {
        if let Some(owner) = existing_board_id.or(session_id) {
            env.retain(|(key, _)| !key.eq_ignore_ascii_case("CLUD_BOARD_OWNER"));
            env.push(("CLUD_BOARD_OWNER".to_string(), owner));
        }
    }
    env.retain(|(key, _)| {
        !key.eq_ignore_ascii_case("IN_CLUD") && !key.eq_ignore_ascii_case("CLUD_EXE")
    });
    env.push(("IN_CLUD".to_string(), "1".to_string()));
    if let Some(exe) = exe {
        env.push(("CLUD_EXE".to_string(), exe.to_string()));
    }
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
        last: args.last,
        permissions: PermissionMode::from_safe(omit_skip_permissions),
        add_dir,
        settings,
    }
    .argv(executable);
    argv.extend_from_slice(passthrough);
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
    let rows = history::list(executable, &cwd).or_else(|acp_error| {
        legacy_history(executable).map_err(|legacy_error| format!("{acp_error}; {legacy_error}"))
    })?;
    if rows.is_empty() {
        return Err("no saved conversations found".into());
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
        for tail in [
            &["--unsafe"][..],
            &["--last", "--conversation", "id"][..],
            &["-c", "0", "--resume=id"][..],
        ] {
            let argv: Vec<_> = ["clud", "--antigravity"]
                .into_iter()
                .chain(tail.iter().copied())
                .collect();
            assert!(validate_passthrough(&parse(&argv)).is_err(), "{tail:?}");
        }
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
            &["clud", "--antigravity", "--unsafe"][..],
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
    fn antigravity_toast_options_arm_gear_soul_toast_and_resting_title() {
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
        let opts = build_antigravity_toast_options_for_tier(
            crate::toast::tier::ToastTier::Fallback,
            24,
            80,
            Some(&soul),
        );
        assert!(opts.process_gear);
        assert!(matches!(
            opts.fallback,
            crate::toast::compositor::Fallback::Title
        ));
        let title = opts.resting_title.expect("resting title must be set");
        assert!(title.contains("Talos Soul"), "{title}");
        assert!(title.contains("[org:talos-hq, auto]"), "{title}");
        assert!(title.contains("clud ui"), "{title}");

        let snap = opts.hub.snapshot_with_key(std::time::Instant::now(), "cpu");
        let toast = snap.visible.expect("soul launch toast must be published");
        assert_eq!(toast.key, crate::toast::launch::SOUL_TOAST_KEY);
        assert!(toast.text.contains("Talos Soul"), "{}", toast.text);
    }
}
