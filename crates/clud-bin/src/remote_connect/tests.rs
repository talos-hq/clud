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
    expected.push("peer");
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

#[test]
fn issue_3353_revoke_clears_held_sudo_and_desktop_events() {
    let mut state = super::State::new(super::console::Console::with_sink(std::io::sink()));
    state.hold_event(serde_json::json!({"type": "sudo_state", "state": "active"}));
    state.hold_event(serde_json::json!({"type": "desktop_state", "state": "active"}));
    assert!(state.sudo_held.is_some());
    assert!(state.desktop_held.is_some());

    state.revoke();
    assert!(state.sudo_held.is_none(), "revoke() must clear sudo_held");
    assert!(
        state.desktop_held.is_none(),
        "revoke() must clear desktop_held"
    );
}

#[test]
fn issue_3353_proxy_model_updates_from_hello_and_state_accepted() {
    let (mut sock, mut server) = super::transport::Socket::loopback_pair();
    let mut state = super::State::new(super::console::Console::with_sink(std::io::sink()));
    state.proxy = Some(
        super::proxy::SessionProxy::new(
            "https://clud.bot",
            "ct_ephemeral_session_bearer_only_123456",
            "default/server-model",
        )
        .unwrap(),
    );

    // 1. Initial hello updates proxy_model before PTY spawn.
    let hello = serde_json::json!({
        "type": "hello",
        "state": "pending",
        "proxy_model": "hello/override-model",
        "resume": {},
    });
    assert!(!state.event(&hello, &mut sock).unwrap());
    let _ = server.read(); // drain caps frame
    assert_eq!(
        state.proxy.as_ref().map(|p| p.model()),
        Some("hello/override-model")
    );
    let env_val = |st: &super::State, key: &str| -> Option<String> {
        st.terminal
            .environment()?
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(
        env_val(&state, "ANTHROPIC_MODEL").as_deref(),
        Some("hello/override-model")
    );
    assert_eq!(
        env_val(&state, "CLUD_REMOTE_PROXY_MODEL").as_deref(),
        Some("hello/override-model")
    );

    // 2. Operator claims session -> state: "accepted" with operator's preferred_model refreshes terminal env!
    let accepted = serde_json::json!({
        "type": "state",
        "state": "accepted",
        "operator": "Aaron Armstrong",
        "proxy_model": "anthropic/claude-sonnet-4",
    });
    assert!(!state.event(&accepted, &mut sock).unwrap());
    assert_eq!(
        state.proxy.as_ref().map(|p| p.model()),
        Some("anthropic/claude-sonnet-4")
    );
    assert_eq!(
        env_val(&state, "ANTHROPIC_MODEL").as_deref(),
        Some("anthropic/claude-sonnet-4")
    );
    assert_eq!(
        env_val(&state, "CLUD_REMOTE_PROXY_MODEL").as_deref(),
        Some("anthropic/claude-sonnet-4")
    );
}

#[test]
fn issue_3353_state_pending_and_control_revoked_and_prompt_mutex() {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let (mut sock, mut _server) = super::transport::Socket::loopback_pair();
    let buf = SharedBuf::default();
    let mut state = super::State::new(super::console::Console::with_sink(buf.clone()));
    state.connected = true;
    state.operator_name = Some("Aaron Armstrong".into());

    // 1. control_request opens pending prompt; control_revoked must print withdrawal notice.
    let cr = serde_json::json!({"type": "control_request", "request_id": "cr-1", "by": "Aaron Armstrong"});
    assert!(!state.event(&cr, &mut sock).unwrap());
    assert_eq!(state.pending.as_deref(), Some("cr-1"));

    // While pending control consent is open, desktop_request must be rejected by the prompt mutex!
    state.granted = true;
    state.desktop =
        super::desktop::Desktop::with(Box::new(|| Box::new(|| Err("unused".into()))), true);
    let dr = serde_json::json!({"type": "desktop_request", "request_id": "dr-1", "by": "Aaron Armstrong"});
    assert!(!state.event(&dr, &mut sock).unwrap());
    assert!(
        !state.desktop.is_prompting(),
        "desktop_request must not steal stdin while pending control consent is open"
    );

    let revoked = serde_json::json!({"type": "control_revoked"});
    assert!(!state.event(&revoked, &mut sock).unwrap());
    assert!(state.pending.is_none());
    state.console.settle();
    let out = String::from_utf8_lossy(&buf.0.lock().unwrap()).into_owned();
    assert!(
        out.contains("withdrew the control request"),
        "expected withdrawal notice, got: {out:?}"
    );

    // 2. While desktop is prompting, control_request and sudo_request must not overwrite or steal stdin.
    state.connected = true;
    state.granted = true;
    assert!(!state.event(&dr, &mut sock).unwrap());
    assert!(state.desktop.is_prompting());
    assert!(!state.event(&cr, &mut sock).unwrap());
    assert!(
        state.pending.is_none(),
        "control_request must not open while desktop prompt is active"
    );
    let sr =
        serde_json::json!({"type": "sudo_request", "request_id": "sr-1", "by": "Aaron Armstrong"});
    assert!(!state.event(&sr, &mut sock).unwrap());
    assert!(
        !state.sudo.is_prompting(),
        "sudo_request must not open while desktop prompt is active"
    );

    // 3. state: "pending" resets connected & operator_name and prints return-to-queue notice.
    let back_to_queue = serde_json::json!({"type": "state", "state": "pending"});
    assert!(!state.event(&back_to_queue, &mut sock).unwrap());
    assert!(!state.connected);
    assert!(state.operator_name.is_none());
    assert!(!state.desktop.is_prompting());
    state.console.settle();
    let out2 = String::from_utf8_lossy(&buf.0.lock().unwrap()).into_owned();
    assert!(
        out2.contains("returned to the operator queue"),
        "expected return-to-queue notice, got: {out2:?}"
    );
}

#[test]
fn issue_3380_standalone_console_pauses_only_on_non_ctrl_c_error_exit() {
    let mut out = Vec::new();
    let mut waited = false;
    super::pause_before_close_if_needed(0, true, &mut out, || waited = true);
    assert!(out.is_empty() && !waited, "must not pause on clean exit");

    super::pause_before_close_if_needed(130, true, &mut out, || waited = true);
    assert!(out.is_empty() && !waited, "must not pause on Ctrl+C exit");

    super::pause_before_close_if_needed(1, false, &mut out, || waited = true);
    assert!(
        out.is_empty() && !waited,
        "must not pause in shared/non-standalone console"
    );

    super::pause_before_close_if_needed(1, true, &mut out, || waited = true);
    let shown = String::from_utf8(out).unwrap();
    assert!(waited, "must wait for Enter on standalone console failure");
    assert!(shown.contains("Press Enter to close"), "{shown:?}");
}
