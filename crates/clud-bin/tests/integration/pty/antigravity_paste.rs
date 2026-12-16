//! PTY integration tests for Antigravity (`clud --antigravity` / `--agy`)
//! interactive image-paste, drag-and-drop quoting, and terminal-mode cleanup
//! (issue #3034).

use std::io::Cursor;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::time::Duration;

use running_process::pty::NativePtyProcess;

use crate::common::{drain_reader, mock_agent_path, through_pty_input, wait_for_mock_ready};

struct NoopHooks;
impl clud::session::InteractiveHooks for NoopHooks {}

/// Dragging an image file path with spaces into an Antigravity PTY session
/// must normalize terminal-specific drop syntax (`file://`, `\ `) AND wrap
/// the path in double quotes inside bracketed paste so `agy` attaches it as
/// media instead of inserting literal text.
#[test]
fn antigravity_pty_quotes_dropped_spaced_image_paths_in_bracketed_paste() {
    require_pty_or_skip!("antigravity_pty_quotes_dropped_spaced_image_paths_in_bracketed_paste");

    let agent = mock_agent_path();
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().expect("tempdir");
    let raw_stdin = tmp.path().join("stdin_raw.bin");
    let ready = tmp.path().join("ready");

    let argv = vec![
        agent.to_string_lossy().to_string(),
        // A ceiling only: the read ends at the closing paste marker plus newline, so a
        // loaded runner cannot outlast a fixed window before the pump delivers input.
        "--mock-read-stdin-ms".to_string(),
        "45000".to_string(),
        "--mock-read-stdin-until".to_string(),
        "\x1b[201~\n".to_string(),
        "--mock-stdin-raw-to".to_string(),
        raw_stdin.to_string_lossy().to_string(),
        "--mock-ready-file".to_string(),
        ready.to_string_lossy().to_string(),
    ];

    let process = NativePtyProcess::new(argv, None, None, 24, 80, None).expect("new pty");
    process.set_echo(false);
    process.start_impl().expect("start");
    wait_for_mock_ready(&process, &ready);

    let payload = b"\x1b[200~file:///home/me/my%20photo.png\x1b[201~\n";
    let interrupted = AtomicBool::new(false);
    let mut hooks = NoopHooks;

    let _exit = clud::session::run_raw_pty_pump_with_extras(
        &process,
        &interrupted,
        &mut hooks,
        Cursor::new(payload.to_vec()),
        None,
        false,
        clud::session::PumpExtras {
            paste: clud::session::PasteInputOptions::antigravity(),
            ..clud::session::PumpExtras::default()
        },
    );

    let _ = process.wait_impl(Some(5.0));
    let _ = drain_reader(&process, Duration::from_millis(300));
    let _ = process.close_impl();

    let got = std::fs::read(&raw_stdin).unwrap_or_default();
    let expected = through_pty_input(b"\x1b[200~\"/home/me/my photo.png\"\x1b[201~\n");
    assert_eq!(got, expected);
}

/// Bracketed OLE drag-and-drop chunks delivered over `extra_rx` (including
/// multiple files and spaces) must reach the child intact with quotes preserved.
#[test]
fn antigravity_extra_rx_bracketed_drops_preserve_multiple_quoted_paths() {
    require_pty_or_skip!("antigravity_extra_rx_bracketed_drops_preserve_multiple_quoted_paths");

    let agent = mock_agent_path();
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().expect("tempdir");
    let raw_stdin = tmp.path().join("stdin_raw.bin");
    let ready = tmp.path().join("ready");

    let argv = vec![
        agent.to_string_lossy().to_string(),
        // A ceiling only: the read ends at the closing paste marker plus newline, so a
        // loaded runner cannot outlast a fixed window before the pump delivers input.
        "--mock-read-stdin-ms".to_string(),
        "45000".to_string(),
        "--mock-read-stdin-until".to_string(),
        "\x1b[201~\n".to_string(),
        "--mock-stdin-raw-to".to_string(),
        raw_stdin.to_string_lossy().to_string(),
        "--mock-ready-file".to_string(),
        ready.to_string_lossy().to_string(),
    ];

    let process = NativePtyProcess::new(argv, None, None, 24, 80, None).expect("new pty");
    process.set_echo(false);
    process.start_impl().expect("start");
    wait_for_mock_ready(&process, &ready);

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let dropped = clud::dnd::injectors::format_paths_for_bracketed_pty_injection(&[
        "/tmp/first.png".to_string(),
        "/tmp/my second.png".to_string(),
    ]);
    tx.send(dropped.clone()).expect("send dropped paths");
    tx.send(b"\n".to_vec()).expect("send trailing newline");
    drop(tx);

    let interrupted = AtomicBool::new(false);
    let mut hooks = NoopHooks;

    let _exit = clud::session::run_raw_pty_pump_with_extras(
        &process,
        &interrupted,
        &mut hooks,
        Cursor::new(Vec::<u8>::new()),
        Some(rx),
        false,
        clud::session::PumpExtras {
            paste: clud::session::PasteInputOptions::antigravity(),
            ..clud::session::PumpExtras::default()
        },
    );

    let _ = process.wait_impl(Some(5.0));
    let _ = drain_reader(&process, Duration::from_millis(300));
    let _ = process.close_impl();

    let got = std::fs::read(&raw_stdin).unwrap_or_default();
    let mut raw_expected = dropped;
    raw_expected.push(b'\n');
    let expected = through_pty_input(&raw_expected);
    assert_eq!(got, expected);
}

/// An Antigravity-like child that enables alternate screen, bracketed paste,
/// hidden cursor, Kitty keyboard protocol (`>5u`), and `modifyOtherKeys`
/// (`>4;2m`) and is killed by Ctrl+C must have every mode undone on restore.
#[test]
fn antigravity_ctrl_c_restores_kitty_keyboard_and_modify_other_keys_modes() {
    require_pty_or_skip!("antigravity_ctrl_c_restores_kitty_keyboard_and_modify_other_keys_modes");

    let agent = mock_agent_path();
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().expect("tempdir");
    let script = tmp.path().join("agy_modes.ansi");
    std::fs::write(
        &script,
        b"\x1b[>4;2m\x1b[>5u\x1b[?1049h\x1b[?2004h\x1b[?25lready",
    )
    .expect("write ansi script");

    let started = tmp.path().join("started.json");
    let argv = vec![
        agent.to_string_lossy().to_string(),
        "--mock-ansi-script".to_string(),
        script.to_string_lossy().to_string(),
        "--mock-started-file".to_string(),
        started.to_string_lossy().to_string(),
        "--mock-sleep-ms".to_string(),
        "20000".to_string(),
    ];
    let process = NativePtyProcess::new(argv, None, None, 24, 80, None).expect("new pty");
    process.set_echo(false);
    process.start_impl().expect("start");

    let mut keyboard = clud::session::KeyboardEnhancementGuard::with_pushed(false);
    let interrupted = std::sync::Arc::new(AtomicBool::new(false));
    let flag = std::sync::Arc::clone(&interrupted);
    let started_for_thread = started.clone();
    std::thread::spawn(move || {
        // Wait for mock-agent to emit and flush its ANSI script (written
        // before `--mock-started-file`), then let the pump reader drain those
        // bytes into the tracker before signalling Ctrl+C.
        let deadline = std::time::Instant::now() + crate::common::scaled(Duration::from_secs(15));
        while !started_for_thread.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        std::thread::sleep(Duration::from_millis(300));
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let mut hooks = NoopHooks;
    let _exit = clud::session::run_raw_pty_pump_with_extras(
        &process,
        &interrupted,
        &mut hooks,
        Cursor::new(Vec::<u8>::new()),
        None,
        false,
        clud::session::PumpExtras {
            keyboard_enhancement_tracker: Some(keyboard.child_tracker()),
            paste: clud::session::PasteInputOptions::antigravity(),
            ..clud::session::PumpExtras::default()
        },
    );
    let _ = process.close_impl();

    let mut restore = Vec::new();
    keyboard.unwind_to(&mut restore);
    let has = |seq: &[u8]| restore.windows(seq.len()).any(|w| w == seq);
    let mut expected: Vec<&[u8]> = vec![b"\x1b[?1049l", b"\x1b[?2004l", b"\x1b[?25h"];
    if clud::platform::host::UNIX {
        expected.extend([&b"\x1b[>4m"[..], b"\x1b[<1u"]);
    }
    for seq in expected {
        assert!(
            has(seq),
            "restore after Ctrl+C must contain {seq:?}; got {:?}",
            String::from_utf8_lossy(&restore)
        );
    }
}
