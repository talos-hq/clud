use super::*;
use std::path::PathBuf;

fn args(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_string).collect()
}

fn on(branch: &str, exact_lease: bool) -> Checkout {
    Checkout {
        branch: branch.into(),
        default_remote: "origin".into(),
        exact_lease,
    }
}

fn flags(text: &str) -> Option<Vec<String>> {
    replacement(&args(text), &on("feat/x", true))
}

#[test]
fn pushes_of_the_current_branch_to_origin_have_a_replacement() {
    for push in [
        "",
        "origin",
        "-u origin feat/x",
        "origin HEAD",
        "origin HEAD:feat/x",
        "origin HEAD:refs/heads/feat/x",
        "origin feat/x:feat/x",
        "--force-with-lease",
        "--force-with-lease origin feat/x",
        "--force-with-lease=feat/x origin feat/x",
        "-f origin +feat/x",
        "--no-verify -q",
    ] {
        assert_eq!(flags(push), Some(args("--no-pr")), "{push:?}");
    }
}

#[test]
fn an_exact_lease_is_kept_or_the_push_is_left_alone() {
    let sha = "d52049493eb1afb2e9a95f19768583e15abe6b9c";
    let push = args(&format!("--force-with-lease=feat/x:{sha} origin feat/x"));
    assert_eq!(
        replacement(&push, &on("feat/x", true)),
        Some(args(&format!("--no-pr --replace-remote-head {sha}")))
    );
    assert_eq!(replacement(&push, &on("feat/x", false)), None);
    assert_eq!(flags("--force-with-lease=feat/x: origin feat/x"), None);
}

#[test]
fn tags_deletion_and_other_targets_are_not_touched() {
    for push in [
        "origin v1.2.3",
        "origin refs/tags/v1.2.3",
        "--tags",
        "--follow-tags origin feat/x",
        "origin tag v1",
        "--delete origin feat/x",
        "-d origin old",
        "origin :old",
        "origin :refs/tags/v1",
        "--mirror",
        "--all",
        "--dry-run",
        "-n",
        "--push-option=ci.skip",
        "fork feat/x",
        "https://github.com/o/r.git feat/x",
        "origin other",
        "origin feat/x:other",
        "origin feat/x feat/y",
        "origin main",
    ] {
        assert_eq!(flags(push), None, "{push:?}");
    }
}

#[test]
fn protected_detached_and_foreign_default_remote_are_not_touched() {
    for branch in ["main", "master", "HEAD", ""] {
        assert_eq!(replacement(&[], &on(branch, true)), None, "{branch:?}");
    }
    let fork = Checkout {
        default_remote: "fork".into(),
        ..on("feat/x", true)
    };
    assert_eq!(replacement(&[], &fork), None);
}

// The tests below drive the rule against a real checkout. Only Unix has the
// execute bit the rule asks for, so they write it through the same helper.

const ATTESTING: &str = "#!/usr/bin/env bash\nexec uvx prooft --push \"$@\"\n";

fn repo(push_script: Option<&str>) -> (kernal_api::platform::fs::TemporaryDirectory, PathBuf) {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let git = |args: &[&str]| crate::worktrees::run_git(&root, args).unwrap();
    git(&["init", "-q", "-b", "feat/x"]);
    if let Some(text) = push_script {
        let script = root.join("push");
        std::fs::write(&script, text).unwrap();
        crate::platform::shim_fs::set_mode(&script, 0o755).unwrap();
    }
    (tmp, root)
}

/// Windows has no execute bit, so the rule never fires there.
fn no_execute_bit() -> bool {
    crate::platform::host::host_os() == crate::platform::host::HostOs::Windows
}

fn run(command: &str, cwd: &Path) -> Decision {
    evaluate(command, cwd, ShellDialect::Posix, None)
}

#[test]
fn a_plain_push_is_refused_and_names_the_replacement() {
    if no_execute_bit() {
        return;
    }
    let (_tmp, root) = repo(Some(ATTESTING));
    let Decision::Deny(reason) = run("git push -u origin feat/x", &root) else {
        panic!("expected deny");
    };
    assert!(reason.contains("`./push --no-pr`"), "{reason}");
    assert!(reason.contains("CLUD_PLAIN_PUSH="), "{reason}");
    assert!(!reason.contains('\n'), "one line: {reason}");
}

#[test]
fn the_replacement_names_the_checkout_when_the_push_runs_elsewhere() {
    if no_execute_bit() {
        return;
    }
    let (_tmp, root) = repo(Some(ATTESTING));
    let elsewhere = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let command = format!("git -C {} push", root.display());
    let Decision::Deny(reason) = run(&command, elsewhere.path()) else {
        panic!("expected deny");
    };
    assert!(
        reason.contains(&format!("(cd {} && ./push --no-pr)", root.display())),
        "{reason}"
    );
}

#[test]
fn the_repository_comes_from_the_command_not_the_session_directory() {
    if no_execute_bit() {
        return;
    }
    let (_tmp, root) = repo(Some(ATTESTING));
    let (_other, session) = repo(None);
    let dir = root.display();
    for command in [
        format!("git -C {dir} push"),
        format!("(cd {dir} && git push origin HEAD)"),
        format!("cd {dir} && git push -u origin feat/x"),
    ] {
        assert!(
            matches!(run(&command, &session), Decision::Deny(_)),
            "{command:?}"
        );
    }
    // The session's repository attests; the one the command names does not.
    let away = format!("git -C {} push", session.display());
    assert_eq!(run(&away, &root), Decision::Allow);
    // A directory only known at run time: not judged by the session's.
    for command in ["git -C \"$DIR\" push", "cd \"$DIR\" && git push"] {
        assert_eq!(run(command, &root), Decision::Allow, "{command:?}");
    }
}

#[test]
fn the_reason_variable_lets_one_push_through_and_is_reported() {
    if no_execute_bit() {
        return;
    }
    let (_tmp, root) = repo(Some(ATTESTING));
    assert_eq!(
        run("CLUD_PLAIN_PUSH='fleet down' git push", &root),
        Decision::Skipped("fleet down".into())
    );
    assert!(matches!(
        run("CLUD_PLAIN_PUSH= git push", &root),
        Decision::Deny(_)
    ));
    // It covers only the command it prefixes.
    assert!(matches!(
        run("CLUD_PLAIN_PUSH=x git status && git push", &root),
        Decision::Deny(_)
    ));
}

#[test]
fn running_push_itself_and_mentioning_git_push_are_allowed() {
    if no_execute_bit() {
        return;
    }
    let (_tmp, root) = repo(Some(ATTESTING));
    for command in [
        "./push",
        "./push --no-pr",
        "soldr lint",
        "echo git push",
        "git commit -m 'git push'",
        "git stash push",
    ] {
        assert_eq!(run(command, &root), Decision::Allow, "{command:?}");
    }
}

#[test]
fn repositories_without_an_attesting_push_are_not_touched() {
    if no_execute_bit() {
        return;
    }
    for script in [
        None,
        Some("#!/bin/sh\nrsync -a . host:/srv\n"),
        Some("prooft"),
    ] {
        let (_tmp, root) = repo(script);
        assert_eq!(run("git push", &root), Decision::Allow, "{script:?}");
    }
    let (_tmp, root) = repo(None);
    std::fs::write(root.join("push"), ATTESTING).unwrap();
    assert_eq!(
        run("git push", &root),
        Decision::Allow,
        "a script without the execute bit"
    );
}
