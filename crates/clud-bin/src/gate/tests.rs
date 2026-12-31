use super::*;

#[test]
fn clippy_error_outranks_warnings_and_notes() {
    assert_eq!(
        first_error(include_str!("../../tests/fixtures/gate/clippy.txt")).as_deref(),
        Some("error: unneeded `return` statement")
    );
}

#[test]
fn diagnostic_tool_fixtures_rank_candidates() {
    for (text, expected) in [
        (
            include_str!("../../tests/fixtures/gate/rustc.txt"),
            "error[E0308]: mismatched types",
        ),
        (
            include_str!("../../tests/fixtures/gate/clippy.txt"),
            "error: unneeded `return` statement",
        ),
        (
            include_str!("../../tests/fixtures/gate/ruff.txt"),
            "src/example.py:4:7: F821 Undefined name `missing`",
        ),
        (
            include_str!("../../tests/fixtures/gate/pytest.txt"),
            "tests/test_example.py:12: AssertionError",
        ),
        ("noise\n --> src/main.rs:3:2\n", "--> src/main.rs:3:2"),
        ("src/main.rs:3:2 — failure", "src/main.rs:3:2 — failure"),
    ] {
        assert_eq!(first_error(text).as_deref(), Some(expected));
    }
    assert_eq!(
        first_error("# t0=123\n# t0=2026-11-03T17:23:11\nduration:12:34\nChecking foo\nFAILED tests/test.py\n"),
        None
    );
}

fn fixture() -> (kernal_api::platform::fs::TemporaryDirectory, Vec<Element>) {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    for (name, contents) in [
        (
            "check.py",
            include_str!("../../tests/fixtures/gate/pass/check.py"),
        ),
        (
            "sum.py",
            include_str!("../../tests/fixtures/gate/pass/sum.py"),
        ),
    ] {
        fs::write(dir.path().join(name), contents).unwrap();
    }
    let python = which::which("python")
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let items = vec![
        element("lint", ElementKind::Lint, &[&python, "check.py"]),
        element("test", ElementKind::Test, &[&python, "check.py"]),
    ];
    (dir, items)
}

#[test]
fn green_fixture_emits_only_passed_names_under_400_bytes() {
    let (dir, items) = fixture();
    let logs = dir.path().join("logs");
    let payload = evaluate(
        Lane::Both,
        false,
        dir.path(),
        &logs,
        "20261103T000000-123456",
        &items,
    )
    .unwrap()
    .payload;
    assert_eq!(payload["status"], "pass");
    assert_eq!(payload["elements"], json!([]));
    assert_eq!(payload["passed_elements"], json!(["lint", "test"]));
    assert_eq!(payload["skipped"], json!([]));
    let bytes = payload.to_string().len();
    println!("green payload: {bytes} bytes\n{payload}");
    assert!(bytes < 400);
    assert!(logs.join("lint.log").is_file());
    assert!(logs.join("test.log").is_file());
}

#[test]
fn both_fast_fail_skips_test_with_reason_and_no_log() {
    let (dir, mut items) = fixture();
    items[0].argv = vec![
        items[0].argv[0].clone(),
        "-c".into(),
        "raise SystemExit(1)".into(),
    ];
    let logs = dir.path().join("logs");
    let payload = evaluate(Lane::Both, false, dir.path(), &logs, "red", &items)
        .unwrap()
        .payload;
    assert_eq!(payload["status"], "fail");
    assert_eq!(payload["fast_fail"], true);
    assert_eq!(payload["elements"].as_array().unwrap().len(), 1);
    assert_eq!(
        payload["skipped"],
        json!([{"id":"test", "reason":"fast_fail: previous element failed"}])
    );
    assert!(!logs.join("test.log").exists());
    assert!(payload["elements"][0].get("first_error").is_none());
    let continued = evaluate(Lane::Both, true, dir.path(), &logs, "continue", &items)
        .unwrap()
        .payload;
    assert_eq!(continued["passed_elements"], json!(["test"]));
    assert_eq!(continued["skipped"], json!([]));
}

#[test]
fn registry_detects_all_tools_and_orders_lint_first() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    fs::write(dir.path().join("Cargo.toml"), "").unwrap();
    fs::write(dir.path().join("pyproject.toml"), "").unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"devDependencies":{"eslint":"*","vitest":"*","jest":"*"}}"#,
    )
    .unwrap();
    let items = detect(dir.path());
    for id in ["soldr-lint", "ruff", "pytest", "eslint", "vitest", "jest"] {
        assert!(items.iter().any(|item| item.id == id));
    }
    let first_test = items
        .iter()
        .position(|item| item.kind == ElementKind::Test)
        .unwrap();
    assert!(items[first_test..]
        .iter()
        .all(|item| item.kind == ElementKind::Test));
    assert!(items
        .iter()
        .filter(|item| ["soldr-lint", "nextest", "cargo-test"].contains(&item.id))
        .all(|item| item.argv[0] == "soldr"));
}

/// The lint commands for a repo with this `Cargo.toml` and a `pyproject.toml`.
fn mixed_repo_lint(manifest: &str) -> Vec<String> {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    fs::write(dir.path().join("Cargo.toml"), manifest).unwrap();
    fs::write(dir.path().join("pyproject.toml"), "").unwrap();
    detect(dir.path())
        .into_iter()
        .filter(|item| item.kind == ElementKind::Lint)
        .map(|item| item.argv.join(" "))
        .collect()
}

#[test]
fn a_rust_repo_without_a_lint_table_gets_only_fmt_clippy_and_ruff() {
    for manifest in [
        "[package]\nname = \"x\"\n",
        "not toml",
        "[workspace.metadata.dylint]\nlibraries = [{ path = \"lints/*\" }]\n",
        "[workspace.metadata.soldr]\ntargets = [\"x86_64-pc-windows-msvc\"]\n",
        // soldr reads the package table only when the workspace has none.
        "[workspace.metadata.soldr]\ntargets = []\n[package.metadata.soldr.lint]\n",
    ] {
        assert_eq!(
            mixed_repo_lint(manifest),
            [
                "soldr lint rust --check --host-only --only fmt --only clippy",
                "ruff check ."
            ],
            "{manifest}"
        );
    }
}

#[test]
fn a_lint_table_runs_in_full_and_python_is_linted_once() {
    let full = "soldr lint rust --check --host-only";
    let table = "[workspace.metadata.soldr.lint]\n";
    for soldr_runs_ruff in [
        "",
        "steps = [\"fmt\", \"python\"]\n",
        "python = true\n",
        "python = { basedpyright = { mode = \"off\" } }\n",
        "steps = [\"fmt\"]\nextra = [[\"ruff\", \"check\", \".\"]]\n",
        "steps = [\"fmt\"]\nextra = [[\"uvx\", \"ruff@0.12.12\", \"check\"]]\n",
    ] {
        let manifest = format!("{table}{soldr_runs_ruff}");
        assert_eq!(mixed_repo_lint(&manifest), [full], "{manifest}");
    }
    for soldr_skips_ruff in [
        "steps = [\"fmt\", \"clippy\"]\n",
        "python = false\n",
        "python = { ruff = { check = false } }\n",
        "steps = [\"fmt\"]\nextra = [[\"ruff\", \"format\", \"--check\"]]\n",
    ] {
        let manifest = format!("{table}{soldr_skips_ruff}");
        assert_eq!(
            mixed_repo_lint(&manifest),
            [full, "ruff check ."],
            "{manifest}"
        );
    }
    assert_eq!(
        mixed_repo_lint("[package.metadata.soldr.lint]\nsteps = [\"python\"]\n"),
        [full]
    );
}

#[test]
fn a_python_repo_without_cargo_needs_no_soldr() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    fs::write(dir.path().join("pyproject.toml"), "").unwrap();
    let items = detect(dir.path());
    assert!(items.iter().any(|item| item.id == "ruff"));
    assert!(items.iter().all(|item| item.argv[0] != "soldr"));
}

#[test]
fn cli_dispatch_keeps_gate_options_out_of_backend_passthrough() {
    let args = crate::args::Args::parse_from_raw(vec![
        "clud".into(),
        "gate".into(),
        "both".into(),
        "--repo".into(),
        ".".into(),
        "--no-fast-fail".into(),
    ]);
    assert!(matches!(
        args.command,
        Some(crate::args::Command::Gate(options))
            if matches!(options.lane, Lane::Both) && options.no_fast_fail
    ));
}
