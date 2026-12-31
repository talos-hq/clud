//! End-to-end CLI integration tests for Antigravity Phase 2 parity (#3052):
//! - Canonical `LaunchPlan` `--dry-run` JSON (DD-005)
//! - Piped stdin prompt forwarding & hook-payload guard
//! - Host preparation (`prepare_launch_host`: `IN_CLUD`, `CLUD_EXE`, bundled tools)
//! - Unified `session_history` recording for foreground Antigravity sessions
//! - Unified `clud doctor` reporting alongside `clud --antigravity doctor`

use crate::{common, exe};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use running_process::{
    CommandSpec, NativeProcess, ProcessConfig, ReadStatus, StderrMode, StdinMode,
};

struct Fixture {
    _root: kernal_api::platform::fs::TemporaryDirectory,
    root: PathBuf,
    home: PathBuf,
    bin: PathBuf,
    state_dir: PathBuf,
    session_db: PathBuf,
}

fn fixture(install_mock_agy: bool) -> Fixture {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let root = dir.path().to_path_buf();
    let home = root.join("home");
    let bin = root.join("bin");
    let state_dir = root.join("daemon-state");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    if install_mock_agy {
        let agy = bin.join(if clud::platform::host::WINDOWS {
            "agy.exe"
        } else {
            "agy"
        });
        fs::copy(common::mock_agent_path(), &agy).unwrap();
    }
    Fixture {
        _root: dir,
        session_db: root.join("sessions"),
        root,
        home,
        bin,
        state_dir,
    }
}

fn clud_path() -> String {
    exe::bin_path("clud", option_env!("CARGO_BIN_EXE_clud"))
        .to_string_lossy()
        .into_owned()
}

fn run(fx: &Fixture, args: &[&str], stdin: Option<&str>) -> (i32, String) {
    let mut argv = vec![clud_path()];
    argv.extend(args.iter().map(|s| (*s).to_string()));
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(key, _)| {
            ![
                "HOME",
                "USERPROFILE",
                "LOCALAPPDATA",
                "PATH",
                "IN_CLUD",
                "CLUD_EXE",
                "CLUD_SESSION_ID",
                "CLUD_BOARD_ID",
                "CLUD_BOARD_OWNER",
            ]
            .iter()
            .any(|name| key.eq_ignore_ascii_case(name))
        })
        .collect();
    let home = fx.home.to_string_lossy().into_owned();
    env.push(("HOME".to_string(), home.clone()));
    env.push(("USERPROFILE".to_string(), home.clone()));
    env.push(("LOCALAPPDATA".to_string(), home));
    env.push(("PATH".to_string(), fx.bin.to_string_lossy().into_owned()));
    env.push(("CLUD_SERVER_SETTINGS".to_string(), "0".to_string()));
    env.push((
        "CLUD_SESSION_DB".to_string(),
        fx.session_db.to_string_lossy().into_owned(),
    ));
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(argv),
        cwd: Some(fx.root.clone()),
        env: Some(env),
        capture: true,
        stderr_mode: StderrMode::Pipe,
        creationflags: None,
        create_process_group: false,
        stdin_mode: if stdin.is_some() {
            StdinMode::Piped
        } else {
            StdinMode::Null
        },
        nice: None,
        address_space_limit_bytes: None,
    });
    process.start().expect("spawn clud");
    if let Some(input) = stdin {
        process.write_stdin(input.as_bytes()).expect("write stdin");
    }
    let mut stdout = String::new();
    let mut stderr = String::new();
    loop {
        match process.read_combined(Some(Duration::from_millis(100))) {
            ReadStatus::Line(event) => {
                let target = if matches!(event.stream, running_process::StreamKind::Stderr) {
                    &mut stderr
                } else {
                    &mut stdout
                };
                target.push_str(&String::from_utf8_lossy(&event.line));
                target.push('\n');
            }
            ReadStatus::Timeout if process.returncode().is_some() => break,
            ReadStatus::Timeout => {}
            ReadStatus::Eof => break,
        }
    }
    let exit = process
        .wait(Some(crate::common::scaled(Duration::from_secs(60))))
        .expect("wait for clud");
    for event in process.drain_combined() {
        let target = if matches!(event.stream, running_process::StreamKind::Stderr) {
            &mut stderr
        } else {
            &mut stdout
        };
        target.push_str(&String::from_utf8_lossy(&event.line));
        target.push('\n');
    }
    if stdout.trim().is_empty() && !stderr.trim().is_empty() {
        (exit, stderr)
    } else {
        (exit, stdout)
    }
}

#[test]
fn antigravity_dry_run_emits_canonical_launch_plan_json() {
    let fx = fixture(false);
    for flags in [
        &["--antigravity", "--dry-run"][..],
        &["--agy", "--dry-run"][..],
        &["--harness", "agy", "--dry-run"][..],
        &["--harness", "antigravity", "--dry-run"][..],
    ] {
        let (exit, out) = run(&fx, flags, None);
        assert_eq!(exit, 0, "{flags:?}: {out}");
        let json: Value = serde_json::from_str(&out)
            .unwrap_or_else(|e| panic!("invalid JSON for {flags:?}: {e}\n{out}"));
        assert_eq!(json["backend"], "agy", "{flags:?}: {json}");
        assert_eq!(json["effective_harness"], "agy", "{flags:?}: {json}");
        assert_eq!(
            json["requested_harness"], "antigravity",
            "{flags:?}: {json}"
        );
        assert_eq!(json["harness_source"], "cli", "{flags:?}: {json}");
        assert_eq!(json["routing_mode"], "direct", "{flags:?}: {json}");
        assert_eq!(json["iterations"], 1, "{flags:?}: {json}");
        assert_eq!(json["launch_mode"], "subprocess", "{flags:?}: {json}");
        assert!(json.get("route").is_some(), "{flags:?}: {json}");
        assert!(
            json.get("select_history").is_none(),
            "legacy bespoke dry-run JSON must be gone: {json}"
        );
        let cmd: Vec<&str> = json["command"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(cmd, ["agy", "--dangerously-skip-permissions"], "{flags:?}");
    }
}

#[test]
fn antigravity_piped_stdin_prompt_feeds_launch_plan_and_guards_hook_payloads() {
    let fx = fixture(true);
    let (exit, out) = run(&fx, &["--antigravity", "--dry-run"], Some("fix phase 2\n"));
    assert_eq!(exit, 0, "{out}");
    let json: Value = serde_json::from_str(&out).expect("dry-run JSON");
    let cmd: Vec<&str> = json["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        cmd.windows(4)
            .any(|w| w == ["--print", "fix phase 2", "--output-format", "stream-json"]),
        "piped stdin prompt must populate --print: {cmd:?}"
    );

    // A misrouted hook payload on stdin must NEVER launch agy.
    let hook_payload = r#"{"session_id":"s","hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"echo hi"}}"#;
    let (exit, output) = run(&fx, &["--antigravity", "--no-daemon"], Some(hook_payload));
    assert_eq!(exit, 0, "{output}");
    assert!(
        !output.contains("[done]"),
        "hook payload must never spawn mock agy:\n{output}"
    );
    assert!(
        !fx.session_db.exists(),
        "hook payload must not register a session:\n{output}"
    );
}

#[test]
fn antigravity_foreground_launch_prepares_host_and_records_session_history() {
    let fx = fixture(true);
    let state_dir = fx.state_dir.to_string_lossy().into_owned();
    let report_path = fx.root.join("agy-report.json");
    let report_str = report_path.to_string_lossy().into_owned();
    let (exit, out) = run(
        &fx,
        &[
            "--antigravity",
            "--no-daemon",
            "--no-cpu-banner",
            "--daemon-state-dir",
            &state_dir,
            "-p",
            "verify host prep",
            "--",
            "--mock-report-file",
            &report_str,
        ],
        None,
    );
    assert_eq!(exit, 0, "{out}");

    // Host prep: IN_CLUD=1, CLUD_EXE, and bundled tools under ~/.clud/tools.
    let report_text = fs::read_to_string(&report_path).expect("mock agy wrote report file");
    let report: Value = serde_json::from_str(&report_text).expect("valid mock-agent report JSON");
    assert_eq!(report["env"]["IN_CLUD"], "1", "{report}");
    assert!(
        report["env"]["CLUD_EXE"]
            .as_str()
            .is_some_and(|exe| !exe.is_empty()),
        "CLUD_EXE missing from child env:\n{report}"
    );
    assert!(
        fx.home.join(".clud/tools").is_dir(),
        "prepare_launch_host must install bundled tools into ~/.clud/tools"
    );

    // Unified session_history: recorded under canonical cwd with Route::Antigravity.
    let canonical = clud::session_history::index::canonical_cwd(&fx.root);
    let idx = clud::session_history::index::read(&fx.state_dir, &canonical);
    assert_eq!(
        idx.sessions.len(),
        1,
        "expected 1 recorded session: {idx:?}"
    );
    let entry = &idx.sessions[0];
    assert_eq!(
        entry.route,
        clud::session_history::index::Route::Antigravity
    );
    assert_eq!(entry.title.as_deref(), Some("verify host prep"));
}

#[test]
fn clud_doctor_reports_antigravity_and_antigravity_doctor_keeps_working() {
    let fx = fixture(true);

    // Top-level `clud doctor --json` includes the `antigravity` report.
    // Doctor exits 1 for a stale alias beside the binary, or an orphaned or
    // unregistered process anywhere on the host, so on a shared machine only
    // the rule can be asserted.
    let (exit, out) = run(&fx, &["doctor", "--json"], None);
    let json: Value = serde_json::from_str(&out).expect("doctor JSON");
    let listed = |value: &Value| {
        value.as_array().is_some_and(|items| !items.is_empty())
            || value.as_object().is_some_and(|items| !items.is_empty())
    };
    let census = &json["session_census"];
    let found = listed(&json["findings"])
        || listed(&census["orphans_by_session"])
        || listed(&census["stale_sessions"])
        || listed(&census["unregistered_children"]);
    assert_eq!(exit, i32::from(found), "{out}");
    assert_eq!(json["antigravity"]["installed"], true, "{json}");
    assert!(
        json["antigravity"]["executable"]
            .as_str()
            .is_some_and(|p| p.contains("agy")),
        "{json}"
    );
    assert!(json["antigravity"]["mcp"].is_object(), "{json}");

    // `clud --antigravity doctor` continues to report the CLI path.
    let (exit, agy_doc) = run(&fx, &["--antigravity", "doctor"], None);
    assert_eq!(exit, 0, "{agy_doc}");
    assert!(
        agy_doc.contains("Antigravity CLI at "),
        "unexpected agy doctor output:\n{agy_doc}"
    );
}

#[test]
fn phase4_dry_run_covers_transcript_unsafe_do_and_loop() {
    let fx = fixture(true);
    let transcript = fx.root.join("agy-session.log");
    let transcript_str = transcript.to_string_lossy().into_owned();

    // --transcript + --unsafe + -p --dry-run
    let (exit, out) = run(
        &fx,
        &[
            "--antigravity",
            "--unsafe",
            "--transcript",
            &transcript_str,
            "-p",
            "hello",
            "--dry-run",
        ],
        None,
    );
    assert_eq!(exit, 0, "{out}");
    let json: Value = serde_json::from_str(&out).expect("valid dry-run JSON");
    assert_eq!(json["backend"], "agy");
    assert_eq!(json["unsafe_mode"], true);
    assert_eq!(json["transcript"], transcript_str);

    // `clud --antigravity do`
    let (exit, out) = run(
        &fx,
        &["--antigravity", "--dry-run", "do", "implement phase 4"],
        None,
    );
    assert_eq!(exit, 0, "{out}");
    let json: Value = serde_json::from_str(&out).expect("do dry-run JSON");
    assert_eq!(json["effective_harness"], "agy");
    let cmd: Vec<&str> = json["command"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        cmd.windows(2)
            .any(|w| w[0] == "--prompt-interactive" && w[1].contains("/goal")),
        "do should seed --prompt-interactive /goal: {cmd:?}"
    );

    // `clud --harness agy loop`
    let (exit, out) = run(
        &fx,
        &[
            "--harness",
            "agy",
            "--dry-run",
            "loop",
            "--loop-count",
            "2",
            "smoke test",
        ],
        None,
    );
    assert_eq!(exit, 0, "{out}");
    let json: Value = serde_json::from_str(&out).expect("loop dry-run JSON");
    assert_eq!(json["effective_harness"], "agy");
    assert_eq!(json["iterations"], 2);
    assert!(json["loop_markers"].is_object(), "{json}");
}

#[test]
fn phase4_dry_run_covers_grind_fix_and_video() {
    let fx = fixture(true);

    // `clud --agy grind`
    let (exit, out) = run(
        &fx,
        &[
            "--agy",
            "--dry-run",
            "grind",
            "https://github.com/talos-hq/clud/issues",
        ],
        None,
    );
    assert_eq!(exit, 0, "{out}");
    let json: Value = serde_json::from_str(&out).expect("grind dry-run JSON");
    assert_eq!(json["effective_harness"], "agy");
    assert_eq!(json["iterations"], 1);
    assert!(json["loop_markers"].is_null(), "{json}");
    let cmd: Vec<&str> = json["command"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        cmd.windows(2).any(|w| {
            w == [
                "--prompt-interactive",
                "/grind https://github.com/talos-hq/clud/issues",
            ]
        }),
        "grind should seed --prompt-interactive /grind: {cmd:?}"
    );

    // `clud --antigravity fix`
    let (exit, out) = run(&fx, &["--antigravity", "--dry-run", "fix"], None);
    assert_eq!(exit, 0, "{out}");
    let json: Value = serde_json::from_str(&out).expect("fix dry-run JSON");
    assert_eq!(json["effective_harness"], "agy");
    assert_eq!(json["launch_mode"], "subprocess");

    // `clud --agy video`
    let (exit, out) = run(&fx, &["--agy", "--dry-run", "video"], None);
    assert_eq!(exit, 0, "{out}");
    let json: Value = serde_json::from_str(&out).expect("video dry-run JSON");
    assert_eq!(json["effective_harness"], "agy");
    let cmd: Vec<&str> = json["command"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        cmd.windows(2)
            .any(|w| w[0] == "--prompt-interactive" && w[1].contains("/video-use")),
        "video should seed --prompt-interactive /video-use: {cmd:?}"
    );
}

#[test]
fn saved_antigravity_default_harness_allows_daemon_session_commands() {
    let fx = fixture(true);
    let clud_dir = fx.home.join(".clud");
    fs::create_dir_all(&clud_dir).unwrap();
    fs::write(
        clud_dir.join("settings.json"),
        r#"{"backend":{"default":"claude"},"harness":{"default":"antigravity"}}"#,
    )
    .unwrap();

    // Prove the saved setting actually activates Antigravity on a bare launch.
    let (dry_exit, dry_out) = run(&fx, &["--dry-run"], None);
    assert_eq!(dry_exit, 0, "bare dry-run failed:\n{dry_out}");
    let dry_json: Value = serde_json::from_str(&dry_out).expect("dry-run JSON");
    assert_eq!(
        dry_json["effective_harness"], "agy",
        "settings.json must actually select Antigravity: {dry_json}"
    );

    let state_dir = fx.state_dir.to_string_lossy().into_owned();
    let (exit, out) = run(&fx, &["--daemon-state-dir", &state_dir, "list"], None);
    assert_eq!(
        exit, 0,
        "clud list must succeed when global harness is antigravity:\n{out}"
    );

    let (exit, out) = run(
        &fx,
        &[
            "--daemon-state-dir",
            &state_dir,
            "daemon",
            "api-info",
            "--json",
            "--dry-run",
        ],
        None,
    );
    assert_eq!(
        exit, 0,
        "clud daemon api-info --dry-run must succeed when global harness is antigravity:\n{out}"
    );

    let (exit, out) = run(
        &fx,
        &[
            "--daemon-state-dir",
            &state_dir,
            "daemon",
            "running-process",
            "--json",
        ],
        None,
    );
    assert_eq!(
        exit, 0,
        "clud daemon running-process must succeed when global harness is antigravity:\n{out}"
    );

    // Daemon commands bypass launch resolution, so provider flags do not
    // conflict with saved Antigravity default either.
    let (exit, out) = run(
        &fx,
        &["--claude", "--daemon-state-dir", &state_dir, "list"],
        None,
    );
    assert_eq!(
        exit, 0,
        "clud --claude list must bypass launch target validation:\n{out}"
    );

    let (exit, out) = run(
        &fx,
        &["--daemon-state-dir", &state_dir, "top", "--once", "--json"],
        None,
    );
    assert_eq!(
        exit, 0,
        "clud top --once --json must succeed when global harness is antigravity:\n{out}"
    );
}

#[test]
fn saved_antigravity_default_harness_allows_explicit_cli_providers() {
    let fx = fixture(true);
    let clud_dir = fx.home.join(".clud");
    fs::create_dir_all(&clud_dir).unwrap();
    fs::write(
        clud_dir.join("settings.json"),
        r#"{"backend":{"default":"claude"},"harness":{"default":"antigravity"}}"#,
    )
    .unwrap();

    let (dry_exit, dry_out) = run(&fx, &["--dry-run"], None);
    assert_eq!(dry_exit, 0, "bare dry-run failed:\n{dry_out}");
    let dry_json: Value = serde_json::from_str(&dry_out).expect("bare dry-run JSON");
    assert_eq!(dry_json["effective_harness"], "agy", "{dry_json}");

    let (claude_exit, claude_out) = run(&fx, &["--claude", "--dry-run"], None);
    assert_eq!(
        claude_exit, 0,
        "clud --claude --dry-run must succeed when saved harness is antigravity:\n{claude_out}"
    );
    let claude_json: Value = serde_json::from_str(&claude_out).expect("claude dry-run JSON");
    assert_eq!(claude_json["effective_harness"], "claude", "{claude_json}");
    assert_eq!(claude_json["model_provider"], "claude", "{claude_json}");

    let (codex_exit, codex_out) = run(&fx, &["--codex", "--dry-run"], None);
    assert_eq!(
        codex_exit, 0,
        "clud --codex --dry-run must succeed when saved harness is antigravity:\n{codex_out}"
    );
    let codex_json: Value = serde_json::from_str(&codex_out).expect("codex dry-run JSON");
    assert_eq!(codex_json["effective_harness"], "codex", "{codex_json}");
    assert_eq!(codex_json["model_provider"], "codex", "{codex_json}");

    // Explicit CLI contradiction still fails loudly.
    let (bad_exit, bad_out) = run(
        &fx,
        &["--claude", "--harness", "antigravity", "--dry-run"],
        None,
    );
    assert_ne!(
        bad_exit, 0,
        "explicit --claude --harness antigravity must fail:\n{bad_out}"
    );
    assert!(
        bad_out.contains("unavailable with --antigravity")
            || bad_out.contains("Antigravity uses its own Google sign-in"),
        "{bad_out}"
    );
}
