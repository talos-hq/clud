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

const HERMES_ENV_GROUND_TRUTH: &str =
    "OPENROUTER_API_KEY=sk-or-user-ground-truth\nTELEGRAM_BOT_TOKEN=123:user-bot\n";
const HERMES_CONFIG_GROUND_TRUTH: &str = "model:\n  default: deepseek-v4-flash\n";
const HERMES_AUTH_GROUND_TRUTH: &str = r#"{"user":"kept"}"#;

#[derive(serde::Deserialize)]
struct RemoteDryRunPlan {
    command: Vec<String>,
}

fn test_skills_dir(parent: &std::path::Path) -> std::path::PathBuf {
    parent.join("skills") // skill-source-lint: allow (asserts skill layout, not a writer)
}

fn seed_hermes_ground_truth(home: &std::path::Path) {
    let hermes = home.join(".hermes");
    std::fs::create_dir_all(&hermes).unwrap();
    std::fs::write(hermes.join(".env"), HERMES_ENV_GROUND_TRUTH).unwrap();
    std::fs::write(hermes.join("config.yaml"), HERMES_CONFIG_GROUND_TRUTH).unwrap();
    std::fs::write(hermes.join("auth.json"), HERMES_AUTH_GROUND_TRUTH).unwrap();
}

fn assert_hermes_ground_truth_unchanged(home: &std::path::Path) {
    let hermes = home.join(".hermes");
    assert_eq!(
        std::fs::read(hermes.join(".env")).unwrap(),
        HERMES_ENV_GROUND_TRUTH.as_bytes(),
        "~/.hermes/.env must remain byte-for-byte unchanged"
    );
    assert_eq!(
        std::fs::read(hermes.join("config.yaml")).unwrap(),
        HERMES_CONFIG_GROUND_TRUTH.as_bytes(),
        "~/.hermes/config.yaml must remain byte-for-byte unchanged"
    );
    assert_eq!(
        std::fs::read(hermes.join("auth.json")).unwrap(),
        HERMES_AUTH_GROUND_TRUTH.as_bytes(),
        "~/.hermes/auth.json must remain byte-for-byte unchanged"
    );
}

fn clean_local_env(home: &std::path::Path) -> Vec<(String, String)> {
    let mut env: Vec<_> = std::env::vars()
        .filter(|(key, _)| {
            !["HOME", "USERPROFILE"]
                .iter()
                .any(|name| key.eq_ignore_ascii_case(name))
                && !["CLAUDE", "CLUD", "HERMES"]
                    .iter()
                    .any(|prefix| key.to_ascii_uppercase().starts_with(prefix))
        })
        .collect();
    let home_str = home.to_string_lossy().into_owned();
    env.push(("HOME".into(), home_str.clone()));
    env.push(("USERPROFILE".into(), home_str));
    env
}

fn remote_proxy_env_for_config(
    home: &std::path::Path,
    bin: &std::path::Path,
    claude_config_dir: &std::path::Path,
) -> Vec<(String, String)> {
    let mut env = deepseek_proxy_env(home, home, bin);
    env.retain(|(key, _)| !key.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR"));
    env.push((
        "CLAUDE_CONFIG_DIR".into(),
        claude_config_dir.to_string_lossy().into_owned(),
    ));
    env
}

fn assert_hermes_install_skill_covers_os_tiers(body: &str) {
    let lower = body.to_ascii_lowercase();
    for exact in [
        "managed-by: clud",
        "OPENROUTER_API_KEY",
        "TELEGRAM_BOT_TOKEN",
        "CLUD_REMOTE_PROXY_ORIGIN",
        "22621",
        "install.ps1",
        "win32-x64-win7-candidate",
        "mac-arm64.dmg",
        "darwin-x64",
        "10.15",
        ".frankenstein-manifest.json",
        "install.sh",
        "hermes-slim",
    ] {
        assert!(
            body.contains(exact),
            "deployed clud-hermes-install SKILL.md missing required token {exact:?}"
        );
    }
    for lowered in [
        "frankenstein",
        "appimage",
        "hermes-slim.pkg",
        "hermesbundled",
        "without an explicit user request",
    ] {
        assert!(
            lower.contains(lowered),
            "deployed clud-hermes-install SKILL.md missing required guidance {lowered:?}"
        );
    }
    assert!(
        lower.contains("msix") || lower.contains("microsoft store"),
        "deployed clud-hermes-install SKILL.md must document Win11 >= 22621 Microsoft Store/MSIX route"
    );
}

/// #3625: `clud install-assets --home <home>` (local mode) installs normal
/// bundled skills into `$HOME/.claude`, excludes remote-only
/// `clud-hermes-install`, purges stale clud-managed copies, preserves
/// user-owned copies, and leaves `$HOME/.hermes` untouched byte-for-byte.
#[test]
fn local_install_assets_excludes_and_purges_remote_only_hermes_skill() {
    let root = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    seed_hermes_ground_truth(&home);

    let claude_skills = test_skills_dir(&home.join(".claude"));
    let codex_skills = test_skills_dir(&home.join(".codex"));
    let agy_skills = test_skills_dir(&home.join(".gemini").join("config"));
    std::fs::create_dir_all(claude_skills.join("clud-hermes-install")).unwrap();
    std::fs::create_dir_all(codex_skills.join("clud-hermes-install")).unwrap();
    std::fs::create_dir_all(home.join(".gemini").join("config")).unwrap();

    let stale_claude = claude_skills.join("clud-hermes-install").join("SKILL.md");
    std::fs::write(
        &stale_claude,
        "---\nname: clud-hermes-install\n---\n<!-- managed-by: clud -->\nstale\n",
    )
    .unwrap();
    let user_codex = codex_skills.join("clud-hermes-install").join("SKILL.md");
    let user_body = "---\nname: clud-hermes-install\n---\n# User-owned copy\n";
    std::fs::write(&user_codex, user_body).unwrap();

    let home_arg = home.to_string_lossy().into_owned();
    let env = clean_local_env(&home);
    run_stdout(&env, root.path(), &["install-assets", "--home", &home_arg]);

    assert!(
        !stale_claude.exists(),
        "local install-assets must purge stale clud-managed clud-hermes-install"
    );
    assert!(
        !agy_skills
            .join("clud-hermes-install")
            .join("SKILL.md")
            .exists(),
        "local install-assets must not install remote-only clud-hermes-install for Antigravity"
    );
    assert_eq!(
        std::fs::read_to_string(&user_codex).unwrap(),
        user_body,
        "user-owned clud-hermes-install copy must be preserved verbatim"
    );
    for normal in ["clud-git", "clud-secret"] {
        assert!(
            claude_skills.join(normal).join("SKILL.md").is_file(),
            "local install-assets must install normal skill {normal}"
        );
    }
    assert_hermes_ground_truth_unchanged(&home);
}

/// #3625: Remote sessions seed `clud-hermes-install` (with all OS tiers) into
/// the isolated `$CLAUDE_CONFIG_DIR`, wire `--setting-sources user` and the
/// remote safety directive, leave `$HOME/.claude` and `$HOME/.hermes`
/// untouched, and clean up `$CLAUDE_CONFIG_DIR` on drop.
#[test]
fn remote_session_deploys_hermes_install_skill_and_cleans_up_on_drop() {
    let root = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let home = root.path().join("home");
    let bin = root.path().join("bin");
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    seed_hermes_ground_truth(&home);

    let claude_exe = if clud::platform::host::WINDOWS {
        "claude.exe"
    } else {
        "claude"
    };
    std::fs::copy(common::mock_agent_path(), bin.join(claude_exe)).unwrap();

    let isolated = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    clud::remote_connect::proxy::SessionProxy::seed_agent_config(isolated.path()).unwrap();
    let isolated_claude = isolated.path().join("claude");
    let deployed_skill = test_skills_dir(&isolated_claude)
        .join("clud-hermes-install")
        .join("SKILL.md");
    let body = std::fs::read_to_string(&deployed_skill)
        .expect("remote session must seed clud-hermes-install/SKILL.md");
    assert_hermes_install_skill_covers_os_tiers(&body);

    let env = remote_proxy_env_for_config(&home, &bin, &isolated_claude);
    let dry_run = run_stdout(&env, root.path(), &["--dry-run"]);
    let plan: RemoteDryRunPlan = serde_json::from_str(&dry_run).unwrap();
    let ss_idx = plan
        .command
        .iter()
        .position(|arg| arg == "--setting-sources")
        .expect("remote session must pass --setting-sources");
    assert_eq!(
        plan.command.get(ss_idx + 1).map(String::as_str),
        Some("user")
    );
    assert!(
        !plan.command.iter().any(|arg| arg == "--plugin-dir"),
        "remote session must not use --plugin-dir: {:?}",
        plan.command
    );
    let prompt_idx = plan
        .command
        .iter()
        .position(|arg| arg == "--append-system-prompt")
        .expect("remote session must append remote safety directive");
    let prompt = &plan.command[prompt_idx + 1];
    assert!(
        prompt.contains("Remote session safety:")
            && prompt.contains("clud-hermes-install")
            && prompt.contains("without an explicit user request"),
        "remote session prompt must include REMOTE_SESSION_DIRECTIVE: {prompt}"
    );

    assert!(
        !test_skills_dir(&home.join(".claude"))
            .join("clud-hermes-install")
            .exists(),
        "remote seeding must not write clud-hermes-install into user home Claude skills"
    );
    assert_hermes_ground_truth_unchanged(&home);

    drop(isolated);
    assert!(
        !isolated_claude.exists(),
        "isolated remote CLAUDE_CONFIG_DIR must be cleaned up on drop"
    );
}

#[derive(serde::Deserialize)]
struct OpenCodeRemoteProviderOptions {
    #[serde(rename = "baseURL")]
    base_url: String,
    #[serde(rename = "apiKey")]
    api_key: String,
}

#[derive(serde::Deserialize)]
struct OpenCodeRemoteProvider {
    options: OpenCodeRemoteProviderOptions,
}

#[derive(serde::Deserialize)]
struct OpenCodeRemoteProviders {
    clud: OpenCodeRemoteProvider,
}

#[derive(serde::Deserialize)]
struct OpenCodeRemoteConfigContent {
    provider: OpenCodeRemoteProviders,
    model: String,
    #[serde(default)]
    instructions: Vec<String>,
}

fn assert_opencode_child_overlay_wires_instructions(
    isolated: &std::path::Path,
    instructions_file: &std::path::Path,
    deployed_skill: &std::path::Path,
) {
    let proxy = clud::remote_connect::proxy::SessionProxy::new(
        "https://clud.bot",
        "ct_integration_session_only_123456",
        "deepseek/deepseek-v4.1-flash-1017",
    )
    .unwrap();
    let mut child_env = proxy.environment(Vec::new(), isolated);
    let args = clud::args::Args::parse_from([
        "clud",
        "--claude",
        "--harness",
        "opencode",
        "--model",
        "deepseek/deepseek-v4.1-flash-1017",
        "-p",
        "hello",
    ]);
    let target =
        clud::backend::resolve_launch_target(true, false, false, args.harness, None, None).unwrap();
    let launch_plan = clud::command::build_launch_plan_for_target(&args, target, "opencode");
    clud::opencode_harness::prepare_child(&launch_plan, &mut child_env).unwrap();
    let oc_json = child_env
        .iter()
        .find(|(k, _)| k == "OPENCODE_CONFIG_CONTENT")
        .map(|(_, v)| v.as_str())
        .expect("OPENCODE_CONFIG_CONTENT must be populated");
    let parsed: OpenCodeRemoteConfigContent = serde_json::from_str(oc_json).unwrap();
    assert_eq!(
        parsed.provider.clud.options.base_url,
        "https://clud.bot/api/proxy/v1"
    );
    assert_eq!(
        parsed.provider.clud.options.api_key,
        "ct_integration_session_only_123456"
    );
    assert_eq!(parsed.model, "clud/deepseek/deepseek-v4.1-flash-1017");
    assert_eq!(
        parsed.instructions,
        vec![
            instructions_file.to_string_lossy().into_owned(),
            deployed_skill.to_string_lossy().into_owned(),
        ]
    );
}

/// #3637: Remote OpenCode sessions seed `clud-hermes-install` and
/// `remote-session-instructions.md` into the isolated `$OPENCODE_CONFIG_DIR`,
/// wire both paths into `OPENCODE_CONFIG_CONTENT`'s `instructions` array,
/// launch `opencode` without touching `$HOME`, and clean up on drop.
#[test]
fn remote_opencode_session_seeds_instructions_and_cleans_up_without_touching_home() {
    let root = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let home = root.path().join("home");
    let bin = root.path().join("bin");
    let user_opencode = home.join(".config").join("opencode");
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::create_dir_all(&user_opencode).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    seed_hermes_ground_truth(&home);

    let opencode_exe = if clud::platform::host::WINDOWS {
        "opencode.exe"
    } else {
        "opencode"
    };
    std::fs::copy(common::mock_agent_path(), bin.join(opencode_exe)).unwrap();

    let isolated = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    clud::remote_connect::proxy::SessionProxy::seed_agent_config(isolated.path()).unwrap();
    let isolated_claude = isolated.path().join("claude");
    let isolated_opencode = isolated.path().join("opencode");
    let deployed_skill = test_skills_dir(&isolated_opencode)
        .join("clud-hermes-install")
        .join("SKILL.md");
    let skill_body = std::fs::read_to_string(&deployed_skill)
        .expect("remote session must seed clud-hermes-install/SKILL.md for OpenCode");
    assert_hermes_install_skill_covers_os_tiers(&skill_body);

    let instructions_file = isolated_opencode.join("remote-session-instructions.md");
    let instructions_body = std::fs::read_to_string(&instructions_file)
        .expect("remote session must seed opencode/remote-session-instructions.md");
    assert!(
        instructions_body.contains("Remote session safety:")
            && instructions_body.contains("clud-hermes-install")
            && instructions_body.contains("without an explicit user request")
            && instructions_body.contains(&deployed_skill.display().to_string()),
        "seeded OpenCode remote instructions missing required guidance: {instructions_body}"
    );

    let env = remote_proxy_env_for_config(&home, &bin, &isolated_claude);
    let dry_run = run_stdout(
        &env,
        root.path(),
        &["--harness", "opencode", "--dry-run", "-p", "hello"],
    );
    let plan: RemoteDryRunPlan = serde_json::from_str(&dry_run).unwrap();
    assert!(
        plan.command.iter().any(|arg| arg == "--model")
            && plan
                .command
                .iter()
                .any(|arg| arg == "clud/deepseek/deepseek-v4.1-flash-1017"),
        "OpenCode remote dry-run must target the session proxy model: {:?}",
        plan.command
    );
    assert!(
        !plan.command.iter().any(|arg| arg == "--setting-sources")
            && !plan.command.iter().any(|arg| arg == "--plugin-dir"),
        "OpenCode remote launch must omit Claude-only flags: {:?}",
        plan.command
    );

    assert_opencode_child_overlay_wires_instructions(
        isolated.path(),
        &instructions_file,
        &deployed_skill,
    );

    let _child_out = run_stdout(
        &env,
        root.path(),
        &[
            "--harness",
            "opencode",
            "--safe",
            "--no-daemon",
            "-p",
            "hello",
        ],
    );
    assert_eq!(std::fs::read_dir(&user_opencode).unwrap().count(), 0);
    assert!(!test_skills_dir(&home.join(".claude"))
        .join("clud-hermes-install")
        .exists());
    assert!(!home.join(".clud/credentials").exists());
    assert_hermes_ground_truth_unchanged(&home);

    drop(isolated);
    assert!(!isolated_opencode.exists());
}
