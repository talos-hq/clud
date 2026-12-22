//! Native launch + mock harness HTTP probe, without Bosn or provider credentials.
use crate::{common, exe};
use running_process::{
    CommandSpec, NativeProcess, ProcessConfig, ReadStatus, StderrMode, StdinMode, StreamKind,
};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};

#[test]
fn remote_proxy_launch_uses_session_bearer_without_local_provider_credentials() {
    let root = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let home = root.path().join("empty-home");
    let bin = root.path().join("bin");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    let name = if clud::platform::host::WINDOWS {
        "claude.exe"
    } else {
        "claude"
    };
    std::fs::copy(common::mock_agent_path(), bin.join(name)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = proxy_server(listener);
    let report = root.path().join("probe.json");
    let mut env: Vec<_> = std::env::vars()
        .filter(|(key, _)| {
            // PATH is replaced, but Windows still needs PATHEXT to resolve
            // the fixture's claude.exe from an extensionless harness name.
            !["HOME", "USERPROFILE", "PATH"]
                .iter()
                .any(|name| key.eq_ignore_ascii_case(name))
                && ![
                    "ANTHROPIC",
                    "OPENAI",
                    "OPENROUTER",
                    "CLAUDE",
                    "CLUD",
                    "HERMES",
                ]
                .iter()
                .any(|prefix| key.to_ascii_uppercase().starts_with(prefix))
        })
        .collect();
    for (key, value) in [
        ("HOME", home.to_string_lossy().into_owned()),
        ("USERPROFILE", home.to_string_lossy().into_owned()),
        ("PATH", bin.to_string_lossy().into_owned()),
        ("CLUD_SERVER_SETTINGS", "0".into()),
        ("CLUD_REMOTE_PROXY_ORIGIN", origin),
        (
            "CLUD_REMOTE_PROXY_TOKEN",
            "ct_integration_session_only_123456".into(),
        ),
        ("CLUD_REMOTE_PROXY_MODEL", "openrouter/auto".into()),
        (
            "CLAUDE_CONFIG_DIR",
            root.path()
                .join("isolated/claude")
                .to_string_lossy()
                .into_owned(),
        ),
        ("OPENROUTER_API_KEY", "local-provider-canary".into()),
        ("ANTHROPIC_API_KEY", "local-provider-canary".into()),
    ] {
        env.push((key.into(), value));
    }
    run(&env, root.path(), &report);
    let value: serde_json::Value = serde_json::from_slice(&std::fs::read(report).unwrap()).unwrap();
    assert_eq!(value["status"], 200, "{value}");
    assert_eq!(value["bridged_reply_received"], true, "{value}");
    assert!(!home.join(".clud/credentials").exists());
    server.join().unwrap();
}

/// #3141: `--dry-run` and real child launches inside a remote proxy session
/// must report and propagate the served context window for the proxy model
/// (`deepseek/deepseek-v4.1-flash-1017`), matching `clud --openrouter`.
#[test]
fn remote_proxy_dry_run_reports_deepseek_context_window() {
    let root = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let home = root.path().join("empty-home");
    let bin = root.path().join("bin");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    let name = if clud::platform::host::WINDOWS {
        "claude.exe"
    } else {
        "claude"
    };
    std::fs::copy(common::mock_agent_path(), bin.join(name)).unwrap();
    let env = deepseek_proxy_env(root.path(), &home, &bin);

    let dry_run = run_stdout(&env, root.path(), &["--dry-run", "-p", "hello"]);
    let value: serde_json::Value = serde_json::from_str(&dry_run).unwrap();
    assert_eq!(
        value["route"]["context"]["max_tokens"], 1_048_576,
        "{}",
        value["route"]["context"]
    );
    assert_eq!(
        value["launch_context"]["max_context_tokens"]["value"], 1_048_576,
        "{}",
        value["launch_context"]
    );
    assert_eq!(
        value["launch_context"]["max_context_tokens"]["source"], "served",
        "{}",
        value["launch_context"]
    );
    assert_eq!(
        value["launch_context"]["auto_compact_window"]["source"], "unset",
        "{}",
        value["launch_context"]
    );
    assert!(
        !home.join(".clud/cache/server-settings").exists(),
        "remote proxy --dry-run must not trigger server-settings cache/network I/O"
    );
    assert!(
        !home.join(".clud/credentials").exists(),
        "remote proxy --dry-run must not touch local credentials"
    );

    let child_out = run_stdout(&env, root.path(), &["--safe", "--no-daemon", "-p", "hello"]);
    let child_report: serde_json::Value = serde_json::from_str(child_out.trim()).unwrap();
    assert_eq!(
        child_report["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "1048576",
        "{child_report}"
    );
    assert!(
        !home.join(".clud/cache/server-settings").exists(),
        "remote proxy child launch must not trigger server-settings cache/network I/O"
    );
    assert!(
        !home.join(".clud/credentials").exists(),
        "remote proxy child launch must not touch local credentials"
    );
}

#[test]
fn remote_proxy_dry_run_wires_seeded_session_skills_and_safety_directive() {
    let root = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let home = root.path().join("empty-home");
    let bin = root.path().join("bin");
    let isolated = root.path().join("isolated");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&isolated).unwrap();
    clud::remote_connect::proxy::SessionProxy::seed_agent_config(&isolated).unwrap();
    let name = if clud::platform::host::WINDOWS {
        "claude.exe"
    } else {
        "claude"
    };
    std::fs::copy(common::mock_agent_path(), bin.join(name)).unwrap();
    let env = deepseek_proxy_env(root.path(), &home, &bin);

    // Interactive remote launch (no -p): computer-use is active and its directive
    // names unqualified `clud-computer-use`, which must be seeded under
    // `$CLAUDE_CONFIG_DIR/skills/` and loaded via `--setting-sources user` (not a
    // namespaced `--plugin-dir` that Claude registers as `clud-remote-skills:*`).
    let dry_run = run_stdout(&env, root.path(), &["--dry-run"]);
    let value: serde_json::Value = serde_json::from_str(&dry_run).unwrap();
    let command: Vec<&str> = value["command"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    let ss_idx = command
        .iter()
        .position(|arg| *arg == "--setting-sources")
        .expect("remote session must pass --setting-sources");
    assert_eq!(command.get(ss_idx + 1).copied(), Some("user"));
    assert!(
        !command.contains(&"--plugin-dir"),
        "remote session must not wrap bundled skills in a namespaced --plugin-dir: {command:?}"
    );
    assert!(
        isolated
            .join("claude")
            .join("skills") // skill-source-lint: allow (asserts seeded remote skill layout, not a writer)
            .join("clud-computer-use")
            .join("SKILL.md")
            .is_file(),
        "seeded CLAUDE_CONFIG_DIR must contain clud-computer-use/SKILL.md"
    );
    assert!(
        isolated.join("claude").join("settings.json").is_file(),
        "seeded CLAUDE_CONFIG_DIR must contain an explicit empty settings.json"
    );
    let prompt_idx = command
        .iter()
        .position(|arg| *arg == "--append-system-prompt")
        .expect("remote session must append directives");
    let prompt = command[prompt_idx + 1];
    assert!(
        prompt.contains("clud-computer-use"),
        "interactive remote session prompt must reference clud-computer-use: {prompt}"
    );
    assert!(
        prompt.contains("clud-hermes-install"),
        "remote session prompt must reference clud-hermes-install: {prompt}"
    );
    assert!(
        prompt.contains("without an explicit user request"),
        "remote session prompt must forbid deleting user settings: {prompt}"
    );
}

fn deepseek_proxy_env(
    root: &std::path::Path,
    home: &std::path::Path,
    bin: &std::path::Path,
) -> Vec<(String, String)> {
    let mut env: Vec<_> = std::env::vars()
        .filter(|(key, _)| {
            !["HOME", "USERPROFILE", "PATH"]
                .iter()
                .any(|name| key.eq_ignore_ascii_case(name))
                && ![
                    "ANTHROPIC",
                    "OPENAI",
                    "OPENROUTER",
                    "CLAUDE",
                    "CLUD",
                    "HERMES",
                ]
                .iter()
                .any(|prefix| key.to_ascii_uppercase().starts_with(prefix))
        })
        .collect();
    for (key, value) in [
        ("HOME", home.to_string_lossy().into_owned()),
        ("USERPROFILE", home.to_string_lossy().into_owned()),
        ("PATH", bin.to_string_lossy().into_owned()),
        ("CLUD_REMOTE_PROXY_ORIGIN", "https://clud.bot".into()),
        (
            "CLUD_REMOTE_PROXY_TOKEN",
            "ct_integration_session_only_123456".into(),
        ),
        (
            "CLUD_REMOTE_PROXY_MODEL",
            "deepseek/deepseek-v4.1-flash-1017".into(),
        ),
        (
            "CLAUDE_CONFIG_DIR",
            root.join("isolated/claude").to_string_lossy().into_owned(),
        ),
        ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "150000".into()),
    ] {
        env.push((key.into(), value));
    }
    env
}

fn run_stdout(env: &[(String, String)], root: &std::path::Path, args: &[&str]) -> String {
    let mut argv = vec![exe::bin_path("clud", option_env!("CARGO_BIN_EXE_clud"))
        .to_string_lossy()
        .into_owned()];
    argv.extend(args.iter().map(|arg| (*arg).to_string()));
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(argv),
        cwd: Some(root.to_path_buf()),
        env: Some(env.to_vec()),
        capture: true,
        stderr_mode: StderrMode::Pipe,
        creationflags: None,
        create_process_group: false,
        stdin_mode: StdinMode::Null,
        nice: None,
        address_space_limit_bytes: None,
    });
    process.start().unwrap();
    let deadline = Instant::now() + crate::common::scaled(Duration::from_secs(30));
    let mut stdout = String::new();
    let mut stderr = String::new();
    loop {
        match process.read_combined(Some(Duration::from_millis(100))) {
            ReadStatus::Line(event) => {
                let target = if event.stream == StreamKind::Stdout {
                    &mut stdout
                } else {
                    &mut stderr
                };
                target.push_str(&String::from_utf8_lossy(&event.line));
                target.push('\n');
            }
            ReadStatus::Eof => break,
            ReadStatus::Timeout if Instant::now() >= deadline => {
                let _ = process.kill();
                panic!("clud timed out\nstdout:\n{stdout}\nstderr:\n{stderr}");
            }
            ReadStatus::Timeout if process.returncode().is_some() => break,
            ReadStatus::Timeout => {}
        }
    }
    let exit_code = process
        .wait(Some(crate::common::scaled(Duration::from_secs(5))))
        .unwrap();
    assert_eq!(
        exit_code, 0,
        "clud exited {exit_code}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    stdout
}

/// Client report: on a fresh machine `clud remote connect` asked for Claude
/// credentials, because a build without the subcommand handed the words to the
/// harness. It must reach the server with no harness launch and no local state.
#[test]
fn remote_connect_on_a_fresh_machine_needs_no_harness_or_credentials() {
    let root = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let home = root.path().join("empty-home");
    let bin = root.path().join("bin");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    let name = if clud::platform::host::WINDOWS {
        "claude.exe"
    } else {
        "claude"
    };
    std::fs::copy(common::mock_agent_path(), bin.join(name)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = session_server(listener);
    let mut env: Vec<_> = std::env::vars()
        .filter(|(key, _)| {
            let key = key.to_ascii_uppercase();
            !["HOME", "USERPROFILE", "PATH"].contains(&key.as_str())
                && !["ANTHROPIC", "OPENAI", "OPENROUTER", "CLAUDE", "CLUD"]
                    .iter()
                    .any(|prefix| key.starts_with(prefix))
        })
        .collect();
    for (key, value) in [
        ("HOME", home.to_string_lossy().into_owned()),
        ("USERPROFILE", home.to_string_lossy().into_owned()),
        ("PATH", bin.to_string_lossy().into_owned()),
    ] {
        env.push((key.into(), value));
    }
    let output = connect_output(&env, root.path(), &format!("http://{address}"));
    // Assert before joining: a client that never calls the server must fail
    // here rather than leave the join blocked on `accept` forever.
    assert!(output.contains("connect#k=ABCDE-FGH23"), "{output}");
    assert_eq!(
        std::fs::read_dir(&home).unwrap().count(),
        0,
        "remote connect wrote local state, so it ran a launch: {output}"
    );
    server.join().unwrap();
}

/// Serves the session once, then refuses the socket upgrade: reaching it is
/// the whole proof, and a refusal ends the client deterministically.
fn session_server(listener: TcpListener) -> std::thread::JoinHandle<()> {
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let token = "ct_fresh_machine_session_123456";
        let body = format!(
            r#"{{"keyword":"ABCDE-FGH23","client_token":"{token}","proxy_model":"m","ws_url":"ws://127.0.0.1:{port}/ws/client?token={token}"}}"#
        );
        // Session creation, the refused upgrade, then its status lookup.
        let responses = [(200, body.as_str()), (404, ""), (404, "")];
        for (index, response) in responses.iter().enumerate() {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(crate::common::scaled(Duration::from_secs(5))))
                .unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            let mut length = 0;
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            let mut request = vec![0; length];
            reader.read_exact(&mut request).unwrap();
            if index == 0 {
                assert!(first.starts_with("POST /api/remote/sessions "), "{first}");
            }
            write!(
                socket,
                "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response.0,
                response.1.len(),
                response.1
            )
            .unwrap();
        }
    })
}

fn connect_output(env: &[(String, String)], root: &std::path::Path, origin: &str) -> String {
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(vec![
            exe::bin_path("clud", option_env!("CARGO_BIN_EXE_clud"))
                .to_string_lossy()
                .into_owned(),
            "remote".into(),
            "connect".into(),
            origin.into(),
        ]),
        cwd: Some(root.to_path_buf()),
        env: Some(env.to_vec()),
        capture: true,
        stderr_mode: StderrMode::Stdout,
        creationflags: None,
        create_process_group: false,
        stdin_mode: StdinMode::Null,
        nice: None,
        address_space_limit_bytes: None,
    });
    process.start().unwrap();
    let deadline = Instant::now() + crate::common::scaled(Duration::from_secs(30));
    let mut output = String::new();
    loop {
        match process.read_combined(Some(Duration::from_millis(100))) {
            ReadStatus::Line(event) => {
                output.push_str(&String::from_utf8_lossy(&event.line));
                output.push('\n');
            }
            ReadStatus::Eof => break,
            ReadStatus::Timeout if Instant::now() >= deadline => {
                let _ = process.kill();
                panic!("remote connect timed out: {output}");
            }
            ReadStatus::Timeout if process.returncode().is_some() => break,
            ReadStatus::Timeout => {}
        }
    }
    output
}

fn proxy_server(listener: TcpListener) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(crate::common::scaled(Duration::from_secs(5))))
            .unwrap();
        let mut reader = BufReader::new(&mut socket);
        let mut headers = String::new();
        let mut length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse::<usize>().unwrap();
            }
            headers.push_str(&line);
        }
        assert!(length <= 128 * 1024);
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        assert!(headers.starts_with("POST /api/proxy/v1/messages HTTP/1.1"));
        assert!(headers.contains("Authorization: Bearer ct_integration_session_only_123456"));
        assert!(!headers.contains("local-provider-canary"));
        let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(request["messages"].is_array());
        let body = r#"{"content":[{"type":"text","text":"bridged reply"}]}"#;
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    })
}

fn run(env: &[(String, String)], root: &std::path::Path, report: &std::path::Path) {
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(vec![
            exe::bin_path("clud", option_env!("CARGO_BIN_EXE_clud"))
                .to_string_lossy()
                .into_owned(),
            "--safe".into(),
            "--no-daemon".into(),
            "-p".into(),
            "hello".into(),
            "--".into(),
            "--mock-codex-bridge-probe".into(),
            report.to_string_lossy().into_owned(),
        ]),
        cwd: Some(root.to_path_buf()),
        env: Some(env.to_vec()),
        capture: true,
        stderr_mode: StderrMode::Stdout,
        creationflags: None,
        create_process_group: false,
        stdin_mode: StdinMode::Null,
        nice: None,
        address_space_limit_bytes: None,
    });
    process.start().unwrap();
    let deadline = Instant::now() + crate::common::scaled(Duration::from_secs(60));
    let mut output = String::new();
    loop {
        match process.read_combined(Some(Duration::from_millis(100))) {
            ReadStatus::Line(event) => output.push_str(&String::from_utf8_lossy(&event.line)),
            ReadStatus::Eof => break,
            ReadStatus::Timeout if Instant::now() >= deadline => {
                let _ = process.kill();
                panic!("remote launch timed out: {output}");
            }
            ReadStatus::Timeout if process.returncode().is_some() => break,
            ReadStatus::Timeout => {}
        }
    }
    assert_eq!(
        process
            .wait(Some(crate::common::scaled(Duration::from_secs(5))))
            .unwrap(),
        0,
        "{output}"
    );
}
