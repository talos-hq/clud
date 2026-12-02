//! The command advertised by clud.bot must be consumed by clud itself.
use crate::args::Args;

#[test]
fn advertised_remote_connect_is_not_backend_passthrough() {
    let args = Args::try_parse_from(["clud", "remote", "connect", "clud.bot"]);
    assert!(args.is_ok(), "advertised command must parse: {args:?}");
    let args = Args::parse_from_raw(
        ["clud", "remote", "connect", "clud.bot"]
            .map(str::to_owned)
            .to_vec(),
    );
    assert!(args.command.is_some());
    assert!(args.passthrough.is_empty());
}

#[test]
fn the_operator_hears_once_per_run_of_dropped_input() {
    use super::terminal::Delivery::{Dropped, Queued};
    let mut state = super::State::new(super::console::Console::with_sink(std::io::sink()));
    assert!(state.input_notice(Queued).is_none());
    let notice = state.input_notice(Dropped).expect("first drop is reported");
    assert_eq!(notice["code"], "input_dropped");
    assert!(state.input_notice(Dropped).is_none());
    assert!(state.input_notice(Queued).is_none());
    assert!(state.input_notice(Dropped).is_some());
}

/// On Windows, `is_terminal` on a piped stdin waits behind the stdin reader
/// thread's pending read, so the client hung before the consent question.
/// The terminal check must run once, before `stdin_lines` starts reading.
#[test]
fn stdin_terminal_check_happens_before_stdin_is_read() {
    let source = include_str!("mod.rs");
    let body = source.split("fn run_session(").nth(1).unwrap();
    let check = body
        .find("answers_inline()")
        .expect("checked in run_session");
    let reader = body.find("stdin_lines()").expect("reader started");
    assert!(
        check < reader,
        "check stdin before the reader thread starts"
    );
    assert_eq!(
        source.matches("answers_inline()").count(),
        2,
        "definition + one call"
    );
}

/// #3039: stale lines typed while watching a TTY session must be drained before
/// a prompt opens, without eating pre-fed piped stdin or an active prompt's line.
#[test]
fn stale_lines_before_a_tty_prompt_are_drained_while_piped_input_is_kept() {
    let mut state = super::State::new(super::console::Console::with_sink(std::io::sink()));
    state.inline = true;
    let (tx, rx) = std::sync::mpsc::channel();
    tx.send("sudo\n".into()).unwrap();
    state.drain_stale_input(&rx);
    assert!(rx.try_recv().is_err(), "stale TTY line must be drained");

    // Once a prompt is open, queued input belongs to that prompt.
    state.pending = Some("req-1".into());
    tx.send("y\n".into()).unwrap();
    state.drain_stale_input(&rx);
    assert_eq!(rx.try_recv().unwrap(), "y\n");

    // Piped stdin (`!inline`) is never drained.
    state.pending = None;
    state.inline = false;
    tx.send("y\n".into()).unwrap();
    state.drain_stale_input(&rx);
    assert_eq!(rx.try_recv().unwrap(), "y\n");
}

/// `sudo` is offered only where a session leader can share the ticket (not
/// Windows) and the password can be typed hidden (a terminal).
#[test]
fn sudo_is_advertised_only_on_a_terminal_off_windows() {
    let caps = |inline| super::caps(inline)["caps"].clone();
    assert_eq!(caps(false), serde_json::json!(["pty", "resume"]));
    if crate::platform::host::WINDOWS {
        assert_eq!(caps(true), serde_json::json!(["pty", "resume"]));
    } else {
        assert_eq!(caps(true), serde_json::json!(["pty", "resume", "sudo"]));
    }
}

#[test]
fn zach_help_me_defaults_to_clud_bot_and_restricts_override_to_loopback() {
    use super::{resolve_zach_help_me, ZachHelpMeCommand};
    use std::ffi::OsString;

    let empty: Vec<OsString> = Vec::new();
    assert_eq!(
        resolve_zach_help_me(&empty, None),
        Ok(ZachHelpMeCommand::Connect("clud.bot".into()))
    );
    assert_eq!(
        resolve_zach_help_me(&empty, Some("  ")),
        Ok(ZachHelpMeCommand::Connect("clud.bot".into()))
    );
    assert_eq!(
        resolve_zach_help_me(&empty, Some("https://clud.bot/")),
        Ok(ZachHelpMeCommand::Connect("clud.bot".into()))
    );
    assert_eq!(
        resolve_zach_help_me(&empty, Some("http://127.0.0.1:8765")),
        Ok(ZachHelpMeCommand::Connect("http://127.0.0.1:8765".into()))
    );
    assert_eq!(
        resolve_zach_help_me(&empty, Some("http://127.0.0.1:8765/")),
        Ok(ZachHelpMeCommand::Connect("http://127.0.0.1:8765".into()))
    );
    for rejected in [
        "https://evil.example",
        "https://clud.bot.evil.example",
        "http://127.0.0.1",
        "http://127.0.0.1:8765/path",
        "http://127.0.0.1:8765?x=1",
        "http://localhost:8765",
        "http://10.0.0.1:8080",
        "https://user:pass@clud.bot",
        "clud.bot",
    ] {
        assert!(
            resolve_zach_help_me(&empty, Some(rejected)).is_err(),
            "must reject {rejected:?}"
        );
    }
    for flag in ["-h", "--help"] {
        assert_eq!(
            resolve_zach_help_me(&[OsString::from(flag)], Some("https://evil.example")),
            Ok(ZachHelpMeCommand::Help)
        );
    }
    for flag in ["-V", "--version"] {
        assert_eq!(
            resolve_zach_help_me(&[OsString::from(flag)], Some("https://evil.example")),
            Ok(ZachHelpMeCommand::Version)
        );
    }
    assert!(resolve_zach_help_me(&[OsString::from("evil.example")], None).is_err());
    assert!(
        resolve_zach_help_me(&[OsString::from("--help"), OsString::from("extra")], None).is_err()
    );
}
