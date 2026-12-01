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

pub(crate) use installation::locate as locate_installed;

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
    matches!(flag, "--model" | "--effort" | "-p" | "--prompt")
}

pub(crate) fn partition_args(raw: &[String]) -> Result<(Vec<String>, Vec<String>), String> {
    use crate::args::{
        SPLITTER_BOOL_FLAGS, SPLITTER_SHORT_BOOL_FLAGS, SPLITTER_SHORT_VALUE_FLAGS,
        SPLITTER_VALUE_FLAGS, TOP_LEVEL_SUBCOMMANDS,
    };
    let mut candidates = raw.iter().skip(1).peekable();
    let selected = loop {
        match candidates.next().map(String::as_str) {
            Some("--antigravity" | "--agy") => break true,
            None | Some("--") => break false,
            Some(flag) if TOP_LEVEL_SUBCOMMANDS.contains(&flag) => break false,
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
    };
    if !selected {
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
        if matches!(
            flag,
            "--antigravity" | "--agy" | "--last" | "--dry-run" | "--safe" | "--unsafe"
        ) {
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
        println!(
            "{}",
            serde_json::json!({
                "command": command,
                "select_history": picks_history(args),
                "history_index": args.continue_index,
            })
        );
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
    if args.safe || args.unsafe_mode {
        return Err(
            "clud --safe and --unsafe are unavailable for Antigravity; agy owns permissions",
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
            if args.prompt.is_some()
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

fn uses_interactive_pty(args: &Args, interactive_tty: bool) -> bool {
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
    let argv = launch_argv(args, executable, selected.as_deref());
    let interactive_tty = crate::session::terminals_are_interactive();
    if uses_interactive_pty(args, interactive_tty) {
        return launch_interactive_pty(args, argv);
    }
    if is_interactive_session_command(args) {
        crate::session::warn_if_mintty_without_console();
    }
    crate::backend_bootstrap::interactive_command_status(CommandSpec::Argv(argv), None, None)
}

fn launch_interactive_pty(args: &Args, argv: Vec<String>) -> Result<i32, String> {
    let interrupted = crate::startup::install_ctrl_c_flag(args.verbose);
    let dnd_enabled = crate::startup::should_register_drop_target(args);
    let (_dnd_guard, dnd_rx) =
        crate::platform::runner_execution::register_dnd_pty_bracketed(dnd_enabled);
    let (rows, cols) = crate::runner::get_terminal_size();
    let process = NativePtyProcess::new(argv, None, None, rows, cols, None)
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
    let exit_code = crate::session::run_raw_pty_pump_with_extras(
        &process,
        interrupted.as_ref(),
        &mut hooks,
        io::stdin(),
        extra_rx,
        args.verbose,
        PumpExtras {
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

#[derive(Default)]
pub(crate) struct LaunchOptions<'a> {
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub conversation: Option<&'a str>,
    pub prompt: Option<&'a str>,
    pub last: bool,
}

impl LaunchOptions<'_> {
    pub(crate) fn argv(&self, executable: &str) -> Vec<String> {
        let mut argv = vec![executable.to_string()];
        for (name, value) in [
            ("--model", self.model),
            ("--effort", self.effort),
            ("--conversation", self.conversation),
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

fn launch_argv(args: &Args, executable: &str, conversation: Option<&str>) -> Vec<String> {
    let mut argv = LaunchOptions {
        model: args.model.as_deref(),
        effort: args.effort.as_deref(),
        conversation: conversation.or_else(|| args.resume.as_ref()?.as_deref()),
        prompt: args.prompt.as_deref(),
        last: args.last,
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
        assert_eq!(launch_argv(&last, "agy", None), ["agy", "--continue"]);
        for tail in [
            &["--safe", "--sandbox"][..],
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
}
