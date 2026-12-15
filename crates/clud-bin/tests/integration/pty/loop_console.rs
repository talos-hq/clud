//! Real terminal acceptance through the launching shell, including ConPTY.
use std::path::Path;
use std::time::{Duration, Instant};

use running_process::pty::NativePtyProcess;

fn launch(shell: &str, binary: &Path, root: &Path) -> Vec<String> {
    let binary = binary.to_string_lossy();
    let args = "--no-daemon --claude --subprocess loop --loop-count 1 test-dashboard -- --mock-sleep-ms 60000 --mock-started-file backend-started.json";
    match shell {
        "cmd" => {
            // ConPTY's argv encoder quotes strings for normal Windows argv,
            // while cmd /c parses a shell command. A relative script avoids
            // sending nested command quotes through that extra argv layer.
            std::fs::write(
                root.join("loop-console.cmd"),
                format!("@echo off\r\n\"{binary}\" {args}\r\nexit /b %errorlevel%\r\n"),
            )
            .unwrap();
            vec![
                "cmd.exe".into(),
                "/d".into(),
                "/c".into(),
                "loop-console.cmd".into(),
            ]
        }
        "powershell" => vec![
            "powershell.exe".into(),
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-Command".into(),
            format!(
                "& '{}' {args}; exit $LASTEXITCODE",
                binary.replace('\'', "''")
            ),
        ],
        _ => vec![
            super::platform::bash_executable()
                .to_string_lossy()
                .into_owned(),
            "--noprofile".into(),
            "--norc".into(),
            "-c".into(),
            format!(
                "exec '{}' {args}{}",
                clud::path_norm::slash_separators(&binary).replace('\'', "'\\''"),
                // #2815: install.sh runs clud with stdin opened from
                // /dev/tty, which macOS kqueue cannot register.
                if shell == "bash-dev-tty" {
                    " </dev/tty"
                } else {
                    ""
                }
            ),
        ],
    }
}

fn wait_text(process: &NativePtyProcess, screen: &mut vt100::Parser, text: &str) -> String {
    let deadline = Instant::now() + crate::common::scaled(Duration::from_secs(45));
    let mut bytes = Vec::new();
    let mut answered = 0;
    while Instant::now() < deadline {
        match process.read_chunk_impl(Some(0.1)) {
            Ok(Some(chunk)) => {
                screen.process(&chunk);
                bytes.extend_from_slice(&chunk);
            }
            Ok(None) => {}
            Err(error) => panic!(
                "terminal closed waiting for {text}: {error}: {}",
                String::from_utf8_lossy(&bytes)
            ),
        }
        let queries = bytes.windows(4).filter(|w| *w == b"\x1b[6n").count();
        while answered < queries {
            process.write_impl(b"\x1b[1;1R", false).unwrap();
            answered += 1;
        }
        let output = String::from_utf8_lossy(&bytes);
        if output.contains(text) || screen.screen().contents().contains(text) {
            return output.into_owned();
        }
    }
    panic!(
        "timed out waiting for {text}: {}",
        String::from_utf8_lossy(&bytes)
    );
}

/// One write of text plus Enter is a paste, which must not submit.
fn type_then_enter(process: &NativePtyProcess, screen: &mut vt100::Parser, text: &str) {
    process.write_impl(text.as_bytes(), false).unwrap();
    wait_text(process, screen, &format!("> {text}"));
    std::thread::sleep(Duration::from_millis(120));
    process.write_impl(b"\r", false).unwrap();
}

fn started_pid(path: &Path) -> Option<u64> {
    let body = std::fs::read(path).ok()?;
    let report: serde_json::Value = serde_json::from_slice(&body).ok()?;
    report["pid"].as_u64()
}

fn isolated_env(root: &Path) -> Vec<(String, String)> {
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let ext = if clud::platform::host::WINDOWS {
        ".exe"
    } else {
        ""
    };
    let mock = crate::common::mock_agent_path();
    for name in ["claude", "codex"] {
        std::fs::copy(&mock, root.join(format!("{name}{ext}"))).unwrap();
    }
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| {
            !matches!(
                k.as_str(),
                "HOME" | "USERPROFILE" | "PATH" | "CLUD_PROVIDER" | "CLUD_SUBSCRIPTION_PROVIDER"
            )
        })
        .collect();
    let path = std::env::join_paths(
        std::iter::once(root.to_owned()).chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )),
    )
    .unwrap();
    env.extend([
        ("PATH".into(), path.to_string_lossy().into_owned()),
        ("HOME".into(), home.to_string_lossy().into_owned()),
        ("USERPROFILE".into(), home.to_string_lossy().into_owned()),
        ("CLUD_HOOK_HOME".into(), home.to_string_lossy().into_owned()),
        ("CLUD_NO_UNLOCK".into(), "1".into()),
        ("SOLDR_BROKER_AUTOSPAWN".into(), "0".into()),
        ("TERM".into(), "xterm-256color".into()),
    ]);
    env
}

fn exercise(shell: &str) {
    let temp = kernal_api::platform::fs::TemporaryDirectory::in_directory(
        &std::env::temp_dir(),
        "loop console spaces ",
    )
    .unwrap();
    let root = temp.path();
    let env = isolated_env(root);
    let binary = crate::exe::bin_path("clud", option_env!("CARGO_BIN_EXE_clud"));
    let process = NativePtyProcess::new(
        launch(shell, &binary, root),
        Some(root.to_string_lossy().into_owned()),
        Some(env),
        24,
        140,
        None,
    )
    .unwrap();
    process.set_echo(false);
    process.start_impl().unwrap();
    let mut screen = vt100::Parser::new(24, 140, 0);
    wait_text(&process, &mut screen, "Interrupt with message");
    let started = root.join("backend-started.json");
    assert!(crate::common::wait_until(Duration::from_secs(15), || {
        started_pid(&started).is_some()
    }));
    let initial_pid = started_pid(&started).unwrap();
    process.write_impl(b"q", false).unwrap();
    wait_text(&process, &mut screen, "Enter: save");
    type_then_enter(
        &process,
        &mut screen,
        "literal café 🦀 $HOME %PATH% & message",
    );
    wait_text(&process, &mut screen, "Message queued for next iteration");
    let inbox = root.join(".clud/loop/inbox");
    assert_eq!(std::fs::read_dir(&inbox).unwrap().count(), 1);
    assert_eq!(started_pid(&started), Some(initial_pid));
    process.write_impl(b"i", false).unwrap();
    wait_text(&process, &mut screen, "Enter: review");
    type_then_enter(&process, &mut screen, "restart message");
    wait_text(&process, &mut screen, "Are you sure?");
    // Enter is safe; cancellation never queues another message.
    process.write_impl(b"\r", false).unwrap();
    wait_text(&process, &mut screen, "Enter: review");
    assert_eq!(std::fs::read_dir(&inbox).unwrap().count(), 1);
    assert_eq!(started_pid(&started), Some(initial_pid));
    process.write_impl(b"\r", false).unwrap();
    wait_text(&process, &mut screen, "Are you sure?");
    process.write_impl(b"y", false).unwrap();
    wait_text(&process, &mut screen, "Interrupt with message");
    assert!(
        crate::common::wait_until(Duration::from_secs(15), || {
            started_pid(&started).is_some_and(|pid| pid != initial_pid)
        }),
        "confirmed interrupt did not launch a replacement backend"
    );
    let delivered = std::fs::read_to_string(root.join(".clud/loop/NEXT_MESSAGE.md")).unwrap();
    assert!(delivered.contains("literal café 🦀 $HOME %PATH% & message"));
    assert!(delivered.contains("restart message"));
    // A one-iteration budget still permits restarting that same iteration.
    let info: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.join(".clud/loop/info.json")).unwrap()).unwrap();
    assert_eq!(info["current_iteration"], 1);
    process.write_impl(b"\x03", false).unwrap();
    let output = wait_text(&process, &mut screen, "\x1b[?1049l");
    assert!(
        output.contains("\x1b[?25h"),
        "cursor was not restored: {output:?}"
    );
    // ConPTY can combine resets as CSI ?1003;1006l. Seed enabled modes
    // so missing resets still fail, then verify their terminal semantics.
    let mut restored = vt100::Parser::new(24, 140, 0);
    restored.process(b"\x1b[?1003h\x1b[?1006h");
    restored.process(output.as_bytes());
    assert_eq!(
        restored.screen().mouse_protocol_mode(),
        vt100::MouseProtocolMode::None,
        "mouse capture not restored: {output:?}"
    );
    assert_eq!(
        restored.screen().mouse_protocol_encoding(),
        vt100::MouseProtocolEncoding::Default,
        "mouse encoding not restored: {output:?}"
    );
    assert_eq!(
        process.wait_impl(Some(10.0)).unwrap(),
        130,
        "Ctrl+C must return to the shell without a restart picker"
    );
    process.close_impl().unwrap();
}

#[test]
fn bash_queue_confirm_restart_and_restore() {
    require_pty_or_skip!("bash_queue_confirm_restart_and_restore");
    exercise("bash");
}

/// #2815: the same flow with stdin opened from `/dev/tty`, as install.sh
/// and connect.sh run clud. Before the fix crossterm's macOS event source
/// failed with "Failed to initialize input reader".
#[test]
fn bash_dev_tty_stdin_queue_confirm_restart_and_restore() {
    if clud::platform::host::WINDOWS {
        return;
    }
    require_pty_or_skip!("bash_dev_tty_stdin_queue_confirm_restart_and_restore");
    exercise("bash-dev-tty");
}

#[test]
fn cmd_queue_confirm_restart_and_restore() {
    if !clud::platform::host::WINDOWS {
        return;
    }
    require_pty_or_skip!("cmd_queue_confirm_restart_and_restore");
    exercise("cmd");
}

#[test]
fn powershell_queue_confirm_restart_and_restore() {
    if !clud::platform::host::WINDOWS {
        return;
    }
    require_pty_or_skip!("powershell_queue_confirm_restart_and_restore");
    exercise("powershell");
}

#[test]
fn codex_dashboard_scrolls_history_with_keys_and_mouse_without_screen_clears() {
    require_pty_or_skip!(
        "codex_dashboard_scrolls_history_with_keys_and_mouse_without_screen_clears"
    );
    let temp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let root = temp.path();
    let env = isolated_env(root);
    let binary = crate::exe::bin_path("clud", option_env!("CARGO_BIN_EXE_clud"));
    let lines: String = (0..50).map(|n| format!("history-{n:03}\n")).collect();
    std::fs::write(root.join("history.txt"), lines).unwrap();
    let process = NativePtyProcess::new(
        vec![
            binary.to_string_lossy().into_owned(),
            "--no-daemon".into(),
            "--codex".into(),
            "--subprocess".into(),
            "loop".into(),
            "--loop-count".into(),
            "1".into(),
            "test-scrolling".into(),
            "--".into(),
            "--mock-ansi-script".into(),
            "history.txt".into(),
            "--mock-sleep-ms".into(),
            "60000".into(),
        ],
        Some(root.to_string_lossy().into_owned()),
        Some(env),
        10,
        140,
        None,
    )
    .unwrap();
    process.set_echo(false);
    process.start_impl().unwrap();
    let mut screen = vt100::Parser::new(10, 140, 0);
    wait_text(&process, &mut screen, "history-049");
    for (input, expected) in [
        (b"\x1b[5~".as_slice(), "history-036"),
        (b"\x1b[H".as_slice(), "history-000"),
        (b"\x1b[F".as_slice(), "history-049"),
        (b"\x1b[<64;2;2M".as_slice(), "3 lines above live"),
    ] {
        process.write_impl(input, false).unwrap();
        let output = wait_text(&process, &mut screen, expected);
        assert!(
            !output.contains("\x1b[2J"),
            "scroll cleared the screen: {output:?}"
        );
    }
    process.write_impl(b"\x03", false).unwrap();
    wait_text(&process, &mut screen, "\x1b[?1049l");
    assert_eq!(process.wait_impl(Some(10.0)).unwrap(), 130);
    process.close_impl().unwrap();
}

#[test]
fn dashboard_wraps_strips_escapes_and_a_pasted_burst_cannot_activate_actions() {
    require_pty_or_skip!(
        "dashboard_wraps_strips_escapes_and_a_pasted_burst_cannot_activate_actions"
    );
    let temp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let root = temp.path();
    let env = isolated_env(root);
    let binary = crate::exe::bin_path("clud", option_env!("CARGO_BIN_EXE_clud"));
    std::fs::write(
        root.join("colored.txt"),
        format!("\x1b[31mcolored-text\x1b[0m\n{}END\n", "w".repeat(170)),
    )
    .unwrap();
    let process = NativePtyProcess::new(
        vec![
            binary.to_string_lossy().into_owned(),
            "--no-daemon".into(),
            "--codex".into(),
            "--subprocess".into(),
            "loop".into(),
            "--loop-count".into(),
            "1".into(),
            "test-rendering".into(),
            "--".into(),
            "--mock-ansi-script".into(),
            "colored.txt".into(),
            "--mock-sleep-ms".into(),
            "60000".into(),
        ],
        Some(root.to_string_lossy().into_owned()),
        Some(env),
        12,
        110,
        None,
    )
    .unwrap();
    process.set_echo(false);
    process.start_impl().unwrap();
    let mut screen = vt100::Parser::new(12, 110, 0);
    wait_text(&process, &mut screen, "END");
    let contents = screen.screen().contents();
    assert!(contents.contains("colored-text"), "{contents}");
    assert!(!contents.contains("[31m"), "{contents}");
    // A pasted burst holding every hotkey and Enter leaves the dashboard watching.
    process.write_impl(b"qiyqiy\r", false).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    process.write_impl(b"\x1b[5~", false).unwrap();
    wait_text(&process, &mut screen, "lines above live");
    let inbox = root.join(".clud/loop/inbox");
    let queued = std::fs::read_dir(&inbox).map_or(0, Iterator::count);
    assert_eq!(queued, 0, "a paste queued a message");
    process.write_impl(b"\x03", false).unwrap();
    wait_text(&process, &mut screen, "\x1b[?1049l");
    assert_eq!(process.wait_impl(Some(10.0)).unwrap(), 130);
    process.close_impl().unwrap();
}

#[test]
fn multi_iteration_loop_keeps_one_alternate_screen_and_keeps_the_transcript() {
    require_pty_or_skip!(
        "multi_iteration_loop_keeps_one_alternate_screen_and_keeps_the_transcript"
    );
    let temp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let root = temp.path();
    let env = isolated_env(root);
    let binary = crate::exe::bin_path("clud", option_env!("CARGO_BIN_EXE_clud"));
    std::fs::write(root.join("out.txt"), "chat-line\n").unwrap();
    let process = NativePtyProcess::new(
        vec![
            binary.to_string_lossy().into_owned(),
            "--no-daemon".into(),
            "--codex".into(),
            "--subprocess".into(),
            "loop".into(),
            "--loop-count".into(),
            "3".into(),
            "test-iterations".into(),
            "--".into(),
            "--mock-ansi-script".into(),
            "out.txt".into(),
        ],
        Some(root.to_string_lossy().into_owned()),
        Some(env),
        24,
        120,
        None,
    )
    .unwrap();
    process.set_echo(false);
    process.start_impl().unwrap();
    let mut screen = vt100::Parser::new(24, 120, 0);
    let output = wait_text(&process, &mut screen, "\x1b[?1049l");
    assert_eq!(output.matches("\x1b[?1049h").count(), 1, "{output:?}");
    wait_text(&process, &mut screen, "chat-line");
    process.close_impl().unwrap();
}
