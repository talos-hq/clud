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
/// Windows) and the password can be typed hidden (a terminal); `desktop` only
/// on a terminal (its question is answered there) with a desktop to drive.
#[test]
fn sudo_and_desktop_are_advertised_only_on_a_terminal() {
    let caps = |inline| super::caps(inline)["caps"].clone();
    assert_eq!(caps(false), serde_json::json!(["pty", "resume"]));
    let mut expected = vec!["pty", "resume"];
    if !crate::platform::host::WINDOWS {
        expected.push("sudo");
    }
    if super::desktop::advertised() {
        expected.push("desktop");
    }
    assert_eq!(caps(true), serde_json::json!(expected));
}

#[test]
fn clud_remote_defaults_to_clud_bot_and_restricts_override_to_loopback() {
    use super::{invoked_remote_alias_name, resolve_remote_alias, RemoteAliasCommand};
    use std::ffi::OsString;

    let empty: Vec<OsString> = Vec::new();
    assert_eq!(
        invoked_remote_alias_name(&[OsString::from("C:\\Downloads\\CLUD-REMOTE (1).EXE")]),
        "clud-remote"
    );
    assert_eq!(
        invoked_remote_alias_name(&[OsString::from("/tmp/zach-help-me (2)")]),
        "zach-help-me"
    );
    assert_eq!(
        resolve_remote_alias("clud-remote", &empty, None),
        Ok(RemoteAliasCommand::Connect("clud.bot".into()))
    );
    assert_eq!(
        resolve_remote_alias("clud-remote", &empty, Some("  ")),
        Ok(RemoteAliasCommand::Connect("clud.bot".into()))
    );
    assert_eq!(
        resolve_remote_alias("clud-remote", &empty, Some("https://clud.bot/")),
        Ok(RemoteAliasCommand::Connect("clud.bot".into()))
    );
    assert_eq!(
        resolve_remote_alias("clud-remote", &empty, Some("http://127.0.0.1:8765")),
        Ok(RemoteAliasCommand::Connect("http://127.0.0.1:8765".into()))
    );
    assert_eq!(
        resolve_remote_alias("clud-remote", &empty, Some("http://127.0.0.1:8765/")),
        Ok(RemoteAliasCommand::Connect("http://127.0.0.1:8765".into()))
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
            resolve_remote_alias("clud-remote", &empty, Some(rejected)).is_err(),
            "must reject {rejected:?}"
        );
    }
    for flag in ["-h", "--help"] {
        assert_eq!(
            resolve_remote_alias(
                "clud-remote",
                &[OsString::from(flag)],
                Some("https://evil.example"),
            ),
            Ok(RemoteAliasCommand::Help)
        );
    }
    for flag in ["-V", "--version"] {
        assert_eq!(
            resolve_remote_alias(
                "clud-remote",
                &[OsString::from(flag)],
                Some("https://evil.example"),
            ),
            Ok(RemoteAliasCommand::Version)
        );
    }
    let unexpected = resolve_remote_alias("clud-remote", &[OsString::from("evil.example")], None)
        .expect_err("unexpected arg must fail");
    assert!(unexpected.contains("clud-remote --help"), "{unexpected}");
    assert!(resolve_remote_alias(
        "clud-remote",
        &[OsString::from("--help"), OsString::from("extra")],
        None,
    )
    .is_err());
}

#[test]
fn operator_name_sanitizer_strips_ansi_controls_bidi_and_bounds_length() {
    use super::sanitize_operator_name;

    assert_eq!(
        sanitize_operator_name("Alice Contractor"),
        Some("Alice Contractor".into())
    );
    assert_eq!(
        sanitize_operator_name("  Aaron\t\nArmstrong  "),
        Some("Aaron Armstrong".into())
    );
    // CSI color/erase, OSC title (BEL & ST), C0/DEL/C1, and Bidi override.
    assert_eq!(
        sanitize_operator_name(
            "\x1b[31m\x1b[2KAlice\x1b]0;spoof\x07\u{202E} \x1b]8;;https://evil\x1b\\Contractor\x7f\u{009B}2J\x00"
        ),
        Some("Alice Contractor".into())
    );
    // Pure escape/control/whitespace input becomes None (triggers fallback).
    assert_eq!(sanitize_operator_name(""), None);
    assert_eq!(sanitize_operator_name("   \t\r\n  "), None);
    assert_eq!(sanitize_operator_name("\x1b[31m\x1b[0m\u{202E}\x07"), None);

    // Length cap at 64 Unicode scalar values without splitting multibyte chars.
    let long = "é".repeat(90);
    let sanitized = sanitize_operator_name(&long).unwrap();
    assert_eq!(sanitized.chars().count(), 64);
}

#[test]
fn operator_name_sanitizer_strips_invisibles_and_dcs_apc_string_sequences() {
    use super::sanitize_operator_name;

    // Invisible / zero-width / format / tag-only inputs return None (safe fallback).
    assert_eq!(sanitize_operator_name("\u{200B}"), None);
    assert_eq!(sanitize_operator_name("\u{FEFF}"), None);
    assert_eq!(sanitize_operator_name("\u{200D}"), None);
    assert_eq!(sanitize_operator_name("\u{E0041}\u{E0042}"), None);
    assert_eq!(
        sanitize_operator_name("\u{00AD}\u{034F}\u{115F}\u{180E}\u{2060}\u{3164}\u{FFA0}"),
        None
    );

    // Embedded zero-width / invisible characters cannot spoof displayed names.
    assert_eq!(
        sanitize_operator_name("Zach\u{200B} Vorhies"),
        Some("Zach Vorhies".into())
    );
    assert_eq!(
        sanitize_operator_name("\u{FEFF}Ali\u{200D}ce\u{E0041}"),
        Some("Alice".into())
    );

    // DCS / SOS / PM / APC string sequences (7-bit and 8-bit) must not leak payloads.
    assert_eq!(
        sanitize_operator_name("\x1bP+q544e\x1b\\Alice"),
        Some("Alice".into())
    );
    assert_eq!(
        sanitize_operator_name("\x1b_Ga=q,i=1;AAAA\x1b\\Alice"),
        Some("Alice".into())
    );
    assert_eq!(
        sanitize_operator_name("\x1bXsecret\x1b\\\x1b^private\x07Bob"),
        Some("Bob".into())
    );
    assert_eq!(
        sanitize_operator_name("\u{0090}+q544e\u{009C}\u{009F}apc-payload\x1b\\Carol"),
        Some("Carol".into())
    );
    assert_eq!(sanitize_operator_name("\x1bP+q544e\x1b\\"), None);
}

#[test]
fn control_consent_formats_dynamic_sanitized_operator_and_legacy_fallback() {
    let mut state = super::State::new(super::console::Console::with_sink(std::io::sink()));

    // Legacy server fallback when neither operator nor by is provided.
    assert_eq!(
        state.format_control_question(None),
        "Allow Remote Control by Zach Vorhies? [y/N]: "
    );
    assert_eq!(
        state.format_control_granted(),
        "Remote control granted to Zach Vorhies."
    );

    // Dynamic operator from hello/state persists into consent & grant formatting.
    state.note_operator(Some("Alice Contractor"));
    assert_eq!(
        state.format_control_question(None),
        "Allow Remote Control by Alice Contractor? [y/N]: "
    );
    assert_eq!(
        state.format_control_granted(),
        "Remote control granted to Alice Contractor."
    );

    // Explicit `by` on control_request overrides with sanitized value.
    assert_eq!(
        state.format_control_question(Some("\x1b[2K\rAaron Armstrong\x1b[0m")),
        "Allow Remote Control by Aaron Armstrong? [y/N]: "
    );

    // Blank/escape-only `by` falls back to remembered assigned operator.
    assert_eq!(
        state.format_control_question(Some("\x1b[2K   ")),
        "Allow Remote Control by Alice Contractor? [y/N]: "
    );
}

#[test]
fn the_grant_notice_names_the_operator_the_user_consented_to() {
    let mut state = super::State::new(super::console::Console::with_sink(std::io::sink()));
    state.note_operator(Some("Alice Contractor"));
    state.ask("req-1", Some("\x1b[31mAaron Armstrong\x1b[0m"));
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    tx.send("y\n".into()).unwrap();
    let reply = state.read_consent(&rx).expect("control_response");
    assert_eq!(reply["allow"], true);

    // A later frame naming someone else must not rename whom control went to.
    state.note_operator(Some("Mallory Impostor"));
    assert_eq!(
        state.format_control_granted(),
        "Remote control granted to Aaron Armstrong."
    );

    // Revoking forgets the consented name; the assigned operator is used again.
    state.revoke();
    assert_eq!(
        state.format_control_granted(),
        "Remote control granted to Mallory Impostor."
    );
}
