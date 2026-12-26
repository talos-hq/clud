use super::*;

fn write(path: &Path, len: usize) {
    std::fs::write(path, vec![b'x'; len]).unwrap();
}

fn names(list: &[&str]) -> Vec<String> {
    file_names(list)
}

#[test]
fn current_aliases_are_clean_and_stale_or_retired_ones_are_reported() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let reference = dir.path().join("clud-ref");
    write(&reference, 10);
    let own = fingerprint(&reference).unwrap();
    let fresh = dir.path().join(crate::shim_registry::file_name("fresh"));
    write(&fresh, 10);
    let stale = dir.path().join(crate::shim_registry::file_name("stale"));
    write(&stale, 7);
    let retired = dir
        .path()
        .join(crate::shim_registry::file_name("old-alias"));
    write(&retired, 10);
    let files = names(&["fresh", "stale", "absent"]);
    let report = inspect_dir(
        dir.path(),
        &files,
        &names(&["old-alias", "older-alias"]),
        &own,
        false,
    );
    assert_eq!(
        report.findings,
        vec![
            Finding::Stale {
                path: stale,
                found: format!("{}+7", env!("CARGO_PKG_VERSION")),
            },
            Finding::Retired { path: retired },
        ]
    );
    assert!(report.unknown.is_empty(), "a shared dir lists no unknowns");
}

#[test]
fn an_owned_dir_reports_missing_aliases_and_lists_foreign_files() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let reference = dir.path().join(".ref");
    write(&reference, 4);
    let own = fingerprint(&reference).unwrap();
    write(&dir.path().join(crate::shim_registry::file_name("rm")), 4);
    let foreign = dir.path().join("leftover-tool");
    write(&foreign, 99);
    // Another installer's staging copy is in flight, not an orphan.
    write(&dir.path().join(".gh.123.0.tmp"), 4);
    let report = inspect_dir(dir.path(), &names(&["rm", "gh"]), &[], &own, true);
    assert_eq!(
        report.findings,
        vec![Finding::Missing {
            path: dir.path().join(crate::shim_registry::file_name("gh")),
        }]
    );
    assert_eq!(report.unknown, vec![foreign.clone()]);
    assert!(
        foreign.exists(),
        "doctor never deletes what it does not own"
    );
}

#[test]
fn an_absent_owned_dir_is_not_a_missing_alias() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let report = inspect_dir(
        &dir.path().join("never-made"),
        &names(&["rm"]),
        &[],
        "x",
        true,
    );
    assert_eq!(report, DirReport::default());
}

#[test]
fn findings_read_as_one_line_each() {
    let line = Finding::Retired {
        path: PathBuf::from("/h/.clud/state/shims/old-alias"),
    }
    .to_string();
    assert_eq!(line, "retired alias /h/.clud/state/shims/old-alias remains");
}

#[test]
fn matchers_reach_tools_by_name_alias_or_catch_all() {
    assert!(matcher_reaches("*", "ScheduleWakeup"));
    assert!(matcher_reaches("", "Agent"));
    assert!(matcher_reaches("Bash|Agent", "Agent"));
    assert!(
        !matcher_reaches("Bash", "BashOutput"),
        "matchers are anchored"
    );
    // Codex's aliases (#1954).
    assert!(matcher_reaches("Edit", "apply_patch"));
    assert!(matcher_reaches("Agent", "spawn_agent"));
    assert!(matcher_reaches("Bash", "exec_command"));
    assert!(!matcher_reaches("Bash", "apply_patch"));
}

#[test]
fn the_launch_fragment_covers_every_guarded_tool() {
    let report = coverage_report(None, None);
    assert_eq!(report.len(), 1);
    assert!(report[0].uncovered.is_empty(), "{:?}", report[0].uncovered);
}

#[test]
fn a_bash_only_config_reports_what_it_misses() {
    let root = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(root.path().join(".codex")).unwrap();
    std::fs::write(
        root.path().join(".codex/hooks.json"),
        r#"{"hooks":{"PreToolUse":[
            {"matcher":"Bash","hooks":[{"type":"command","command":"clud-cmd-scan"}]},
            {"matcher":"*","hooks":[{"type":"command","command":"python other.py"}]}
        ]}}"#,
    )
    .unwrap();
    let report = coverage_report(None, Some(root.path()));
    assert_eq!(report.len(), 2);
    let codex = &report[1];
    assert_eq!(codex.matchers, vec!["Bash".to_string()]);
    assert!(codex.uncovered.contains(&"apply_patch"));
    assert!(codex.uncovered.contains(&"spawn_agent"));
    assert!(!codex.uncovered.contains(&"exec_command"));
}

/// `clud doctor --fix` on a stale helper-bin alias: a finding before, none
/// after, and the entry is now the running binary.
#[test]
fn fix_replaces_a_stale_helper_bin_alias() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let exe = tmp.path().join("install").join("clud");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    write(&exe, 20);
    let own = fingerprint(&exe).unwrap();
    let home = tmp.path().join("home");
    let helper_bin = crate::version_dir::locate(&home, &exe).unwrap().helper();
    std::fs::create_dir_all(&helper_bin).unwrap();
    for name in [
        crate::multicall::CMD_SCAN,
        crate::multicall::LEGACY_CMD_SCAN,
    ] {
        write(&helper_bin.join(crate::shim_registry::file_name(name)), 7);
    }

    let before = inspect(&exe, &own, Some(&home), "");
    assert_eq!(i32::from(!before.findings.is_empty()), 1, "{before:?}");

    let actions = repair(&exe, &before, Some(&home));
    assert!(
        actions.iter().all(|a| a.starts_with("fixed:")),
        "{actions:?}"
    );

    let after = inspect(&exe, &own, Some(&home), "");
    assert_eq!(i32::from(!after.findings.is_empty()), 0, "{after:?}");
    let scan = helper_bin.join(crate::shim_registry::file_name(crate::multicall::CMD_SCAN));
    assert_eq!(fingerprint(&scan).unwrap(), own);
}

/// A foreign `clud-cmd-scan` the user owns is reported, never touched.
#[test]
fn fix_leaves_a_foreign_scanner_outside_clud_dirs_alone() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let exe = tmp.path().join("install").join("clud");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    write(&exe, 20);
    let own = fingerprint(&exe).unwrap();
    let home = tmp.path().join("home");
    let venv = tmp.path().join("venv");
    std::fs::create_dir_all(&venv).unwrap();
    let foreign = venv.join(crate::shim_registry::file_name(crate::multicall::CMD_SCAN));
    write(&foreign, 7);
    crate::platform::shim_fs::set_mode(&foreign, 0o755).unwrap();
    let path_env = std::env::join_paths([&venv])
        .unwrap()
        .into_string()
        .unwrap();

    let report = inspect(&exe, &own, Some(&home), &path_env);
    assert!(matches!(
        report.findings.as_slice(),
        [Finding::ForeignScanner { .. }]
    ));
    let actions = repair(&exe, &report, Some(&home));
    assert!(actions[0].starts_with("left alone:"), "{actions:?}");
    assert_eq!(std::fs::read(&foreign).unwrap(), vec![b'x'; 7]);
}

#[test]
fn a_script_first_on_path_is_reported_and_left_alone() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let home = dir.path().join("home");
    let exe_dir = dir.path().join("exe");
    let path_dir = dir.path().join("path");
    for sub in [&home, &exe_dir, &path_dir] {
        std::fs::create_dir_all(sub).unwrap();
    }
    let exe = exe_dir.join(crate::shim_registry::file_name("clud"));
    write(&exe, 10);
    let own = fingerprint(&exe).unwrap();
    let stub = path_dir.join(crate::shim_registry::file_name(crate::multicall::CMD_SCAN));
    let body = b"#!/bin/sh\nexec clud \"$@\"\n";
    std::fs::write(&stub, body).unwrap();
    crate::platform::shim_fs::set_mode(&stub, 0o755).unwrap();
    let path_env = std::env::join_paths([&path_dir])
        .unwrap()
        .into_string()
        .unwrap();

    let report = inspect(&exe, &own, Some(&home), &path_env);
    assert_eq!(
        report.findings,
        vec![Finding::ScriptScanner { path: stub.clone() }]
    );
    let actions = repair(&exe, &report, Some(&home));
    assert!(actions[0].starts_with("left alone:"), "{actions:?}");
    assert_eq!(std::fs::read(&stub).unwrap(), body);
}

#[test]
fn hook_skew_count_is_in_json_even_without_alias_findings() {
    let report = json_report(
        "build",
        Path::new("clud"),
        None,
        &DirReport::default(),
        &[],
        &AntigravityReport::default(),
        &crate::repo_doc_guard::RepoDocReport::default(),
    );
    assert_eq!(report["hook_skew"]["relayed_invocations"], 0);
    assert_eq!(report["repo_doc_warnings"], json!([]));
}

#[test]
fn hook_skew_count_includes_rotated_log_and_ignores_other_events() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let log = tmp.path().join(".clud/tools/hooks/block-bad-cmd.log");
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    std::fs::write(
        &log,
        concat!(
            "[123] pid=42 {\"event\":\"HOOK-SKEW\",\"hook_build\":\"old\"}\n",
            "[124] pid=42 {\"event\":\"other\",\"message\":\"HOOK-SKEW\"}\n",
            "[125] pid=42 {broken HOOK-SKEW\n",
        ),
    )
    .unwrap();
    std::fs::write(
        log.with_extension("log.1"),
        "[122] pid=41 {\"event\":\"HOOK-SKEW\"}\n",
    )
    .unwrap();
    let aliases = inspect(Path::new("missing-clud"), "build", Some(tmp.path()), "");
    let report = json_report(
        "build",
        Path::new("clud"),
        None,
        &aliases,
        &[],
        &AntigravityReport::default(),
        &crate::repo_doc_guard::RepoDocReport::default(),
    );
    assert_eq!(report["hook_skew"]["relayed_invocations"], 2);
    assert_eq!(
        report["hook_skew"]["scope"],
        "retained hook logs (current + .1)"
    );
}

#[test]
fn daemon_version_mismatch_reports_newer_and_older_live_daemons_without_repairing() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let pid = std::process::id();
    let pid_start = crate::process_identity::self_start_time();
    let info_path = tmp.path().join("daemon.json");

    // Matching version -> no finding.
    std::fs::write(
        &info_path,
        serde_json::json!({
            "pid": pid,
            "pid_start": pid_start,
            "port": 12345,
            "version": "2.8.71",
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(daemon_version_mismatch(tmp.path(), "2.8.71"), None);

    // Newer running daemon than this CLI (#2981) -> finding with upgrade guidance, never auto-restarted.
    let finding = daemon_version_mismatch(tmp.path(), "2.8.65").expect("newer daemon mismatch");
    assert_eq!(finding.kind(), "daemon_version_mismatch");
    let text = finding.to_string();
    assert!(text.contains("2.8.71"), "{text}");
    assert!(text.contains("2.8.65"), "{text}");
    assert!(text.contains("uv tool upgrade clud"), "{text}");
    assert!(text.contains("do not restart"), "{text}");

    let report = DirReport {
        findings: vec![finding],
        ..DirReport::default()
    };
    assert!(
        repair(Path::new("clud"), &report, None).is_empty(),
        "--fix must never restart or downgrade a live daemon"
    );
    let rendered = json_report(
        "build",
        Path::new("clud"),
        None,
        &report,
        &[],
        &AntigravityReport::default(),
        &crate::repo_doc_guard::RepoDocReport::default(),
    );
    assert_eq!(rendered["findings"][0]["kind"], "daemon_version_mismatch");

    // Older running daemon than this CLI -> finding with restart guidance.
    let older = daemon_version_mismatch(tmp.path(), "2.8.99").expect("older daemon mismatch");
    let older_text = older.to_string();
    assert!(older_text.contains("clud daemon restart"), "{older_text}");

    // Dead PID -> ignored (stale daemon.json is not a live mismatch).
    std::fs::write(
        &info_path,
        serde_json::json!({
            "pid": 999_999_999_u32,
            "pid_start": 1_u64,
            "port": 12345,
            "version": "2.8.71",
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(daemon_version_mismatch(tmp.path(), "2.8.65"), None);
}

#[test]
fn antigravity_doctor_reports_installed_version_and_mcp_health() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    let user_mcp = home.join(".gemini/config/mcp_config.json");
    let repo_mcp = repo.join(".agents/mcp_config.json");
    std::fs::create_dir_all(user_mcp.parent().unwrap()).unwrap();
    std::fs::create_dir_all(repo_mcp.parent().unwrap()).unwrap();
    std::fs::write(&user_mcp, "{}").unwrap();
    std::fs::write(&repo_mcp, "{}").unwrap();

    let installed = inspect_antigravity_with(
        Some(PathBuf::from("/opt/agy")),
        Some("1.5.20".to_string()),
        Some(&home),
        Some(&repo),
        None,
    );
    assert!(installed.installed);
    assert_eq!(installed.version.as_deref(), Some("1.5.20"));
    assert!(installed.mcp.bridge_available);
    assert_eq!(
        installed.mcp.user_config.as_deref(),
        Some(user_mcp.as_path())
    );
    assert_eq!(
        installed.mcp.workspace_config.as_deref(),
        Some(repo_mcp.as_path())
    );

    let json = json_report(
        "build",
        Path::new("clud"),
        None,
        &DirReport::default(),
        &[],
        &installed,
        &crate::repo_doc_guard::RepoDocReport::default(),
    );
    assert_eq!(json["antigravity"]["installed"], true);
    assert_eq!(json["antigravity"]["executable"], "/opt/agy");
    assert_eq!(json["antigravity"]["version"], "1.5.20");
    assert_eq!(json["antigravity"]["mcp"]["bridge_available"], true);
    assert!(json["antigravity"]["mcp"]["bridge_notice"].is_null());

    let lines = format_antigravity_lines(&installed);
    assert!(
        lines.iter().any(|l| l.contains("/opt/agy (1.5.20)")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("antigravity mcp: clud bridge ready")),
        "{lines:?}"
    );

    let missing = inspect_antigravity_with(
        None,
        None,
        Some(&home),
        Some(&repo),
        Some("mcp bridge script missing".to_string()),
    );
    assert!(!missing.installed);
    assert_eq!(missing.version, None);
    assert!(!missing.mcp.bridge_available);
    assert_eq!(
        format_antigravity_lines(&missing),
        vec!["antigravity: not installed (run `clud --antigravity install`)"]
    );
}

#[test]
fn coverage_report_includes_agents_hooks_json_when_scanner_is_registered() {
    let root = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(root.path().join(".agents")).unwrap();
    std::fs::write(
        root.path().join(".agents/hooks.json"),
        r#"{"hooks":{"PreToolUse":[
            {"matcher":"*","hooks":[{"type":"command","command":"clud-cmd-scan"}]}
        ]}}"#,
    )
    .unwrap();
    let report = coverage_report(None, Some(root.path()));
    assert_eq!(report.len(), 2);
    assert!(
        report[1].source.ends_with(".agents/hooks.json")
            || report[1].source.ends_with(".agents\\hooks.json")
    );
    assert!(report[1].uncovered.is_empty());
}

#[test]
fn coverage_report_parses_native_antigravity_named_hooks_and_global_gemini_config() {
    let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let repo = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(home.path().join(".gemini/config")).unwrap();
    std::fs::create_dir_all(repo.path().join(".agents")).unwrap();

    let compiled = crate::antigravity_cli::hooks::build_hooks_document(false);
    let json_text = serde_json::to_string_pretty(&compiled).unwrap();
    std::fs::write(home.path().join(".gemini/config/hooks.json"), &json_text).unwrap();
    std::fs::write(repo.path().join(".agents/hooks.json"), &json_text).unwrap();

    let report = coverage_report(Some(home.path()), Some(repo.path()));
    assert_eq!(report.len(), 3, "{report:?}");
    assert!(report[1].uncovered.is_empty());
    assert!(report[2].uncovered.is_empty());
}

#[test]
fn issue_3521_doctor_json_surfaces_repo_doc_warnings_without_alias_findings() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
    std::fs::write(tmp.path().join("CLAUDE.md"), "x".repeat(25 * 1024)).unwrap();

    let repo_docs =
        crate::repo_doc_guard::inspect_at(tmp.path(), crate::repo_doc_guard::DEFAULT_WARN_BYTES);
    let aliases = DirReport::default();
    let json = json_report(
        "build",
        Path::new("clud"),
        None,
        &aliases,
        &[],
        &AntigravityReport::default(),
        &repo_docs,
    );

    // Repo-doc warnings appear in `repo_doc_warnings` without polluting `findings`.
    assert!(aliases.findings.is_empty());
    assert_eq!(json["findings"], json!([]));
    let warnings = json["repo_doc_warnings"].as_array().expect("array");
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0]["kind"], "oversized");
    assert_eq!(warnings[0]["severity"], "critical");
    assert_eq!(warnings[0]["file"], "CLAUDE.md");
    assert_eq!(warnings[0]["bytes"], 25 * 1024);
    assert_eq!(warnings[0]["fix_prompt"], crate::repo_doc_guard::FIX_PROMPT);
}
