//! Issue #1632: reclaim jobs are serialized per repo root and only per repo
//! root. These drive `serialize_by_repo` with an injected job body, so they
//! run on every platform without git.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use super::super::repo_worktree::{RepoWorktreeState, RepoWorktreeVerdict};
use super::*;

fn job(repo_root: &str, path: &str) -> ReclaimJob {
    ReclaimJob {
        row: RepoWorktreeRow {
            path: path.to_string(),
            repo_root: repo_root.to_string(),
            branch: Some("feat".to_string()),
            tip: None,
            mtime_unix: 0,
            verdict: RepoWorktreeVerdict {
                state: RepoWorktreeState::Reclaimable,
                reason: "landed".to_string(),
            },
            reservation: false,
        },
        delete_remote: false,
        session_cwds: Vec::new(),
        wt_root: None,
    }
}

/// Run `jobs` on one thread each, released together, and return the most
/// bodies that were ever inside `serialize_by_repo` at once.
fn max_overlap(locks: &Arc<RepoLocks>, jobs: Vec<ReclaimJob>) -> usize {
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let start = Arc::new(crate::sync::Rendezvous::new(jobs.len()));
    let handles: Vec<_> = jobs
        .into_iter()
        .map(|job| {
            let (locks, active, peak, start) = (
                Arc::clone(locks),
                Arc::clone(&active),
                Arc::clone(&peak),
                Arc::clone(&start),
            );
            thread::spawn(move || {
                start
                    .wait(crate::sync::Deadline::after(
                        std::time::Duration::from_secs(5),
                    ))
                    .expect("test participants reached the rendezvous");
                serialize_by_repo(&locks, &job, || {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(100));
                    active.fetch_sub(1, Ordering::SeqCst);
                });
            })
        })
        .collect();
    for h in handles {
        crate::sync::join(
            h,
            crate::sync::Deadline::after(std::time::Duration::from_secs(5)),
        )
        .expect("worker finished before the test deadline")
        .unwrap();
    }
    peak.load(Ordering::SeqCst)
}

#[test]
fn two_reclaims_of_one_repo_never_overlap() {
    let repo = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let root = repo.path().to_string_lossy().to_string();
    let locks = Arc::new(RepoLocks::default());
    let jobs = (0..4).map(|i| job(&root, &format!("wt-{i}"))).collect();
    assert_eq!(
        max_overlap(&locks, jobs),
        1,
        "#1632: git worktree remove/branch -D/prune on one repo must not run concurrently"
    );
    assert!(
        crate::sync::lock_for_test(&locks.map).unwrap().is_empty(),
        "an idle repo keeps no lock entry"
    );
}

#[test]
fn two_spellings_of_one_repo_share_a_lock() {
    let repo = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let plain = repo.path().to_string_lossy().to_string();
    let dotted = repo.path().join(".").to_string_lossy().to_string();
    let locks = Arc::new(RepoLocks::default());
    let jobs = vec![job(&plain, "a"), job(&dotted, "b")];
    assert_eq!(max_overlap(&locks, jobs), 1);
}

#[test]
fn reclaims_of_different_repos_still_run_concurrently() {
    let a = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let b = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let locks = Arc::new(RepoLocks::default());
    // Each body waits until the other has started. Serialized, the first
    // would time out; concurrent, both see each other.
    let (tx_a, rx_a) = mpsc::channel::<()>();
    let (tx_b, rx_b) = mpsc::channel::<()>();
    let run = |root: &Path, tx: mpsc::Sender<()>, rx: mpsc::Receiver<()>| {
        let locks = Arc::clone(&locks);
        let job = job(&root.to_string_lossy(), "wt");
        thread::spawn(move || {
            serialize_by_repo(&locks, &job, || {
                tx.send(()).unwrap();
                rx.recv_timeout(Duration::from_secs(10)).is_ok()
            })
        })
    };
    let ha = run(a.path(), tx_a, rx_b);
    let hb = run(b.path(), tx_b, rx_a);
    assert!(
        crate::sync::join(
            ha,
            crate::sync::Deadline::after(std::time::Duration::from_secs(5))
        )
        .expect("worker finished before the test deadline")
        .unwrap(),
        "repo A waited behind repo B"
    );
    assert!(
        crate::sync::join(
            hb,
            crate::sync::Deadline::after(std::time::Duration::from_secs(5))
        )
        .expect("worker finished before the test deadline")
        .unwrap(),
        "repo B waited behind repo A"
    );
}

#[test]
fn reservation_rows_take_no_lock() {
    let locks = RepoLocks::default();
    let mut j = job("", "reserved");
    j.row.reservation = true;
    serialize_by_repo(&locks, &j, || {
        assert!(crate::sync::lock_for_test(&locks.map).unwrap().is_empty());
    });
}

#[test]
fn shared_cli_and_daemon_executor_spares_container_bound_source() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let source = tmp.path().join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("precious"), "work").unwrap();
    let job = job(&tmp.path().to_string_lossy(), &source.to_string_lossy());
    let result = run_reclaim_with_guard(
        &job,
        &|_| panic!("a bound source must be spared before Git or network probes"),
        &|| ProcessCwdSnapshot {
            available: true,
            cwds: Vec::new(),
        },
        &|_, _| Some("pinned: container bind references source tree"),
    );
    assert_eq!(
        result,
        ReclaimOutcome::Spared("pinned: container bind references source tree".into())
    );
    assert!(source.join("precious").exists());
}

/// Issue #2101: a `clud gc keep` that lands after dispatch still wins: the
/// pool spares the job before gathering any facts.
#[test]
fn a_kept_path_is_spared_on_the_pool_thread() {
    let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let wt_root = home.path().join("worktrees");
    let path = wt_root.join("repo-a").to_string_lossy().to_string();
    let keep = crate::gc::keep_list::keep_path_for(&wt_root);
    crate::gc::keep_list::update(&keep, &path, true).unwrap();
    let mut kept = job("/nonexistent-repo", &path);
    kept.wt_root = Some(wt_root);
    let outcome = run_reclaim_with_guard(
        &kept,
        &|_| panic!("a kept job must not look up PRs"),
        &|| panic!("a kept job must not sample processes"),
        &|_, _| None,
    );
    assert_eq!(
        outcome,
        ReclaimOutcome::Spared(crate::gc::keep_list::KEPT_REASON.to_string())
    );
}

// ---- #3035: submodule worktree removal escalation ----

#[test]
fn submodule_remove_helper_succeeds_without_force_on_clean_tree() {
    let mut calls: Vec<Vec<String>> = Vec::new();
    let result = remove_worktree_allowing_submodules_with(
        "/tmp/wt",
        || panic!("confirm_clean must not run when initial remove succeeds"),
        &mut |args| {
            calls.push(args.iter().map(|s| (*s).to_string()).collect());
            Ok(String::new())
        },
    );
    assert_eq!(result, Ok(String::new()));
    assert_eq!(calls, vec![vec!["worktree", "remove", "/tmp/wt"]]);
}

#[test]
fn submodule_remove_helper_escalates_once_when_submodule_error_and_clean() {
    for err_msg in [
        "git worktree remove /tmp/wt exited 128: fatal: working trees containing submodules cannot be moved or removed",
        "git worktree remove /tmp/wt exited 128: Fatal: Working Trees Containing Submodules Cannot Be Moved Or Removed",
    ] {
        let mut calls: Vec<Vec<String>> = Vec::new();
        let result = remove_worktree_allowing_submodules_with("/tmp/wt", || true, &mut |args| {
            calls.push(args.iter().map(|s| (*s).to_string()).collect());
            if calls.len() == 1 {
                Err(err_msg.to_string())
            } else {
                Ok(String::new())
            }
        });
        assert_eq!(result, Ok(String::new()));
        assert_eq!(
            calls,
            vec![
                vec!["worktree", "remove", "/tmp/wt"],
                vec!["worktree", "remove", "--force", "--force", "/tmp/wt"],
            ]
        );
    }
}

#[test]
fn submodule_remove_helper_does_not_escalate_when_not_clean() {
    let err_msg = "git worktree remove /tmp/wt exited 128: fatal: working trees containing submodules cannot be moved or removed";
    let mut calls: Vec<Vec<String>> = Vec::new();
    let result = remove_worktree_allowing_submodules_with("/tmp/wt", || false, &mut |args| {
        calls.push(args.iter().map(|s| (*s).to_string()).collect());
        Err(err_msg.to_string())
    });
    assert_eq!(result, Err(err_msg.to_string()));
    assert_eq!(calls, vec![vec!["worktree", "remove", "/tmp/wt"]]);
}

#[test]
fn submodule_remove_helper_never_escalates_on_non_submodule_errors() {
    for err_msg in [
        "git worktree remove /tmp/wt exited 128: fatal: '/tmp/wt' contains modified or untracked files, use --force to delete it",
        "git worktree remove /tmp/wt exited 128: fatal: '/tmp/wt' is a locked working tree",
        "git worktree remove /tmp/wt timed out or failed to start",
    ] {
        let mut calls: Vec<Vec<String>> = Vec::new();
        let result = remove_worktree_allowing_submodules_with(
            "/tmp/wt",
            || panic!("confirm_clean must not run for non-submodule error: {err_msg}"),
            &mut |args| {
                calls.push(args.iter().map(|s| (*s).to_string()).collect());
                Err(err_msg.to_string())
            },
        );
        assert_eq!(result, Err(err_msg.to_string()));
        assert_eq!(calls, vec![vec!["worktree", "remove", "/tmp/wt"]]);
    }
}

fn run_test_git(cwd: &Path, args: &[&str]) -> String {
    git(cwd, args, Duration::from_secs(30))
        .unwrap_or_else(|e| panic!("git {} in {} failed: {e}", args.join(" "), cwd.display()))
}

fn configure_test_repo(root: &Path) {
    for args in [
        &["config", "user.email", "t@example.com"][..],
        &["config", "user.name", "t"],
        &["config", "commit.gpgsign", "false"],
        &["config", "core.autocrlf", "false"],
        &["config", "core.hooksPath", ""],
        &["config", "maintenance.auto", "false"],
        &["config", "gc.auto", "0"],
    ] {
        run_test_git(root, args);
    }
}

/// Issue #3035: a worktree that becomes dirty in the last instant (non-submodule
/// error) must fail `git worktree remove` without escalating to `--force --force`.
#[test]
fn dirty_worktree_fails_safely_without_escalating_to_force() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    run_test_git(&repo, &["init", "--initial-branch=main"]);
    configure_test_repo(&repo);
    std::fs::write(repo.join("base.txt"), "base\n").unwrap();
    run_test_git(&repo, &["add", "-A"]);
    run_test_git(&repo, &["commit", "-m", "base"]);

    let wt = tmp.path().join("wt-dirty");
    run_test_git(
        &repo,
        &["worktree", "add", "-b", "feat", &wt.to_string_lossy()],
    );
    let tip = run_test_git(&wt, &["rev-parse", "HEAD"]).trim().to_string();

    // Simulate a file edited in the last instant after the probe passed.
    std::fs::write(wt.join("base.txt"), "unsaved edit\n").unwrap();

    let mut reclaim_job = job(&repo.to_string_lossy(), &wt.to_string_lossy());
    reclaim_job.row.tip = Some(tip);
    let outcome = remove_verified_worktree(&reclaim_job, &repo, &wt, reclaim_job.row.clone());
    assert!(
        matches!(outcome, ReclaimOutcome::Failed(ref err) if !is_submodule_worktree_remove_error(err)),
        "dirty worktree must fail without escalating to --force --force, got {outcome:?}"
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("base.txt")).unwrap(),
        "unsaved edit\n",
        "dirty worktree edits must survive untouched"
    );
}

/// Issue #3035: even when a worktree contains an initialized submodule, if it
/// becomes dirty in the last instant before removal, the fresh clean check
/// vetoes `--force --force` escalation and preserves the uncommitted work.
#[test]
fn dirty_submodule_worktree_refuses_force_escalation_in_last_instant() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let sub = tmp.path().join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    run_test_git(&sub, &["init", "--initial-branch=main"]);
    configure_test_repo(&sub);
    std::fs::write(sub.join("sub.txt"), "sub\n").unwrap();
    run_test_git(&sub, &["add", "-A"]);
    run_test_git(&sub, &["commit", "-m", "sub"]);

    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    run_test_git(&repo, &["init", "--initial-branch=main"]);
    configure_test_repo(&repo);
    std::fs::write(repo.join("base.txt"), "base\n").unwrap();
    run_test_git(&repo, &["add", "-A"]);
    run_test_git(&repo, &["commit", "-m", "base"]);
    run_test_git(
        &repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            &sub.to_string_lossy(),
            "sub",
        ],
    );
    run_test_git(&repo, &["commit", "-m", "add submodule"]);

    let wt = tmp.path().join("wt-sub-dirty");
    run_test_git(
        &repo,
        &["worktree", "add", "-b", "feat", &wt.to_string_lossy()],
    );
    run_test_git(
        &wt,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
        ],
    );
    let tip = run_test_git(&wt, &["rev-parse", "HEAD"]).trim().to_string();

    // Dirty the worktree right before removal (after probe_one would have passed).
    std::fs::write(wt.join("untracked.txt"), "precious work\n").unwrap();

    let mut reclaim_job = job(&repo.to_string_lossy(), &wt.to_string_lossy());
    reclaim_job.row.tip = Some(tip);
    let outcome = remove_verified_worktree(&reclaim_job, &repo, &wt, reclaim_job.row.clone());
    assert!(
        matches!(outcome, ReclaimOutcome::Failed(ref err) if is_submodule_worktree_remove_error(err)),
        "dirty submodule worktree must fail instead of escalating to --force --force, got {outcome:?}"
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("untracked.txt")).unwrap(),
        "precious work\n",
        "untracked file in submodule worktree must survive untouched"
    );
}
