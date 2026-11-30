//! Direct Antigravity CLI launch and conversation selection.

use std::io::{self, IsTerminal, Write};
use std::time::Duration;

use running_process::CommandSpec;

use crate::args::Args;

pub fn run(args: &Args) -> i32 {
    if let Err(error) = validate_passthrough(args) {
        eprintln!("Antigravity CLI: {error}");
        return 2;
    }
    if args.dry_run {
        println!(
            "{}",
            serde_json::json!({
                "command": launch_argv(args, "agy", None),
                "select_history": args.continue_session,
                "history_index": args.continue_index,
            })
        );
        return 0;
    }
    let Ok(executable) = which::which("agy") else {
        eprintln!("Antigravity CLI (agy) is missing from PATH. Install it from https://antigravity.google/docs/getting-started?tab=cli");
        return 127;
    };
    match launch(args, &executable.to_string_lossy()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("Antigravity CLI: {error}");
            1
        }
    }
}

fn validate_passthrough(args: &Args) -> Result<(), &'static str> {
    for native_arg in &args.passthrough {
        let flag = native_arg
            .split_once('=')
            .map_or(native_arg.as_str(), |(flag, _)| flag);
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
        if args.continue_session
            && matches!(
                flag,
                "-c" | "--continue" | "-r" | "--resume" | "--conversation"
            )
        {
            return Err("-c selects the conversation; omit native resume flags");
        }
    }
    Ok(())
}

fn launch(args: &Args, executable: &str) -> Result<i32, String> {
    let selected = if args.continue_session {
        let Some(id) = select_conversation(executable, args.continue_index)? else {
            return Ok(0);
        };
        Some(id)
    } else {
        None
    };
    let argv = launch_argv(args, executable, selected.as_deref());
    crate::backend_bootstrap::interactive_command_status(CommandSpec::Argv(argv), None, None)
}

fn launch_argv(args: &Args, executable: &str, conversation: Option<&str>) -> Vec<String> {
    let mut argv = vec![executable.to_string()];
    if let Some(model) = &args.model {
        argv.extend(["--model".to_string(), model.clone()]);
    }
    if let Some(conversation) = conversation {
        argv.extend(["--conversation".to_string(), conversation.to_string()]);
    }
    if let Some(prompt) = &args.prompt {
        argv.extend(["--print".to_string(), prompt.clone()]);
        argv.extend(["--output-format".to_string(), "stream-json".to_string()]);
    }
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
    let rows = history_rows(&listing);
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
        .map(|(id, _)| Some((*id).to_string()))
        .ok_or_else(|| {
            format!(
                "history choice {index} is out of range (0–{})",
                rows.len() - 1
            )
        })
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

fn prompt_history(input: &io::Stdin, rows: &[(&str, &str)]) -> io::Result<Option<usize>> {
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
}
