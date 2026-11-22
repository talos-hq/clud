use super::*;

fn run(root: &Path, args: &[&str]) -> String {
    git(root, args).unwrap_or_else(|| panic!("git {args:?} failed"))
}

fn repo(gated: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    run(root, &["init", "-b", "feat"]);
    run(root, &["config", "user.email", "test@example.com"]);
    run(root, &["config", "user.name", "Test"]);
    run(root, &["config", "commit.gpgsign", "false"]);
    if gated {
        std::fs::write(root.join("push"), "#!/bin/sh\n").unwrap();
        crate::platform::optimize::make_executable(&root.join("push")).unwrap();
        std::fs::write(root.join("local-gate.toml"), "[gate]\n").unwrap();
    }
    std::fs::write(root.join("file"), "first").unwrap();
    run(root, &["add", "."]);
    run(root, &["commit", "-m", "initial"]);
    dir
}

fn attest(root: &Path) {
    let tree = run(root, &["rev-parse", "HEAD^{tree}"]);
    run(
        root,
        &[
            "commit",
            "--amend",
            "-m",
            &format!("attested\n\nLocal-Gate: v1 tree={tree}"),
        ],
    );
}

fn decision(root: &Path, command: &str) -> Option<Decision> {
    evaluate_with(command, root, |_| None)
}

#[test]
fn push_gate_detection_requires_executable_and_policy() {
    let plain = repo(false);
    assert_eq!(decision(plain.path(), "git push"), None);
    let gated = repo(true);
    let root = gated.path();
    std::fs::write(root.join("local-gate.toml"), "# no gate\n").unwrap();
    assert_eq!(decision(root, "git push"), None);
    std::fs::write(root.join("ci-attestations.yml"), "gates: []\n").unwrap();
    assert!(matches!(
        decision(root, "git push"),
        Some(Decision::Deny(_))
    ));
}

#[test]
fn push_gate_unattested_triggers_and_wrappers() {
    let dir = repo(true);
    for cmd in [
        "git push",
        "git push -u origin feat",
        "git push --force-with-lease",
        "git push --dry-run",
        "bash -c 'git push'",
        "gh pr create",
        "gh pr ready",
        "eval 'git push'",
        "echo $(git push)",
        "echo hi | git push",
        "tap git push",
        "tap gh pr ready",
    ] {
        let Some(Decision::Deny(reason)) = decision(dir.path(), cmd) else {
            panic!("{cmd}")
        };
        assert!(reason.contains("./push"));
        assert!(reason.contains(&run(dir.path(), &["rev-parse", "HEAD"])));
        assert!(reason.contains(&run(dir.path(), &["rev-parse", "HEAD^{tree}"])));
    }
}

#[test]
fn push_gate_excludes_script_tags_and_deletion() {
    let dir = repo(true);
    for cmd in [
        "./push",
        "git push --tags",
        "git push origin --delete feat",
        "git push origin refs/tags/v1",
        "git push origin v1:refs/tags/v1",
        "git push origin tag v1",
        "git push origin :feat",
        "gh pr view 1",
    ] {
        assert!(
            !matches!(decision(dir.path(), cmd), Some(Decision::Deny(_))),
            "{cmd}"
        );
    }
    assert!(matches!(
        decision(dir.path(), "git push --tags origin feat"),
        Some(Decision::Deny(_))
    ));
}

#[test]
fn push_gate_exact_tree_and_absent_prooft_fallback() {
    let dir = repo(true);
    attest(dir.path());
    assert_eq!(decision(dir.path(), "git push"), Some(Decision::Allow));
    std::fs::write(dir.path().join("file"), "changed").unwrap();
    run(dir.path(), &["add", "."]);
    run(dir.path(), &["commit", "--reuse-message=HEAD"]);
    assert!(matches!(
        decision(dir.path(), "git push"),
        Some(Decision::Deny(_))
    ));
}

#[test]
fn push_gate_prooft_required_when_present() {
    let dir = repo(true);
    attest(dir.path());
    assert_eq!(
        evaluate_with("git push", dir.path(), |_| Some(true)),
        Some(Decision::Allow)
    );
    assert!(matches!(
        evaluate_with("git push", dir.path(), |_| Some(false)),
        Some(Decision::Deny(_))
    ));
    for json in [
        r#"[]"#,
        "invalid",
        r#"[{"gate":"rust/host/clippy","state":"stale"}]"#,
        r#"[{"gate":"rust/host/clippy","state":"valid"},{"gate":"rust/host/dylint","state":"missing"}]"#,
    ] {
        assert!(!lint_gates_valid(json.as_bytes()));
    }
    assert!(lint_gates_valid(br#"[{"gate":"rust/host/fmt","state":"valid"},{"gate":"rust/host/clippy","state":"valid"},{"gate":"rust/host/dylint","state":"valid"},{"gate":"test/host","state":"missing"}]"#));
}

#[test]
fn push_gate_effective_cwd_and_default_branch() {
    let dir = repo(true);
    let root = dir.path();
    run(
        root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    assert_eq!(
        decision(root, "git push origin HEAD:refs/heads/main"),
        Some(Decision::Allow)
    );
    assert!(matches!(
        decision(root, "git push origin main feat"),
        Some(Decision::Deny(_))
    ));
    let plain = repo(false);
    for cmd in [
        format!("cd '{}' && git push", root.display()),
        format!("git -C '{}' push", root.display()),
        format!("bash -c 'cd \"{}\" && git push'", root.display()),
    ] {
        assert!(
            matches!(decision(plain.path(), &cmd), Some(Decision::Deny(_))),
            "{cmd}"
        );
    }
}

#[test]
fn push_gate_tags_and_mixed_branch_pushes() {
    let dir = repo(true);
    let root = dir.path();
    run(root, &["tag", "v1"]);
    assert_eq!(decision(root, "git push origin v1"), Some(Decision::Allow));
    assert!(matches!(
        decision(root, "git push origin v1:refs/heads/new"),
        Some(Decision::Deny(_))
    ));
    assert!(matches!(
        decision(root, "git push --tags --all"),
        Some(Decision::Deny(_))
    ));
    run(
        root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/feat",
        ],
    );
    assert_eq!(
        decision(root, "git push origin HEAD"),
        Some(Decision::Allow)
    );
}

#[test]
fn push_gate_git_errors_fail_open() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(decision(dir.path(), "git push"), None);
    let repo = repo(true);
    run(repo.path(), &["symbolic-ref", "HEAD", "refs/heads/unborn"]);
    assert_eq!(decision(repo.path(), "git push"), Some(Decision::Allow));
}

#[test]
fn push_gate_override_is_accepted_and_logged() {
    let dir = repo(true);
    super::super::tests::temp_env("CLUD_BAD_CMD_OVERRIDE", "push-gate:test emergency", || {
        assert_eq!(decision(dir.path(), "git push"), Some(Decision::Allow));
        assert!(matches!(
            super::super::classify_override(RULE_ID),
            super::super::OverrideOutcome::Accepted(_)
        ));
        let log = super::super::block_bad_cmd_io::log_path().unwrap();
        let text = std::fs::read_to_string(log).unwrap();
        assert!(text.lines().any(|line| line.contains("bad_cmd_override")
            && line.contains("push-gate")
            && line.contains("test emergency")
            && line.contains("\"accepted\":true")));
    });
}

#[test]
fn push_gate_matching_branches_and_mixed_tag_shorthand() {
    let dir = repo(true);
    run(dir.path(), &["tag", "v1"]);
    for command in [
        "git push origin :",
        "git push origin +:",
        "git push origin tag v1 feat",
    ] {
        assert!(
            matches!(decision(dir.path(), command), Some(Decision::Deny(_))),
            "{command}"
        );
    }
}

#[test]
fn push_gate_preserves_receipts_for_other_projects() {
    let gated = repo(true);
    let plain = repo(false);
    std::fs::create_dir(plain.path().join(".clud")).unwrap();
    std::fs::write(
        plain.path().join(".clud/settings.json"),
        r#"{"pr_checks":{"commands":["false"]}}"#,
    )
    .unwrap();
    for command in [
        format!("git -C '{}' status; git push", gated.path().display()),
        format!("git -C '{}' push; git push", gated.path().display()),
    ] {
        let result = evaluate_with(&command, plain.path(), |_| Some(true));
        if command.contains("status") {
            assert!(matches!(result, Some(Decision::ReceiptDeny(_))));
        } else {
            assert!(matches!(result, Some(Decision::Deny(_))));
        }
    }
    attest(gated.path());
    let command = format!("git -C '{}' push; git push", gated.path().display());
    assert!(matches!(
        evaluate_with(&command, plain.path(), |_| Some(true)),
        Some(Decision::ReceiptDeny(_))
    ));
}
