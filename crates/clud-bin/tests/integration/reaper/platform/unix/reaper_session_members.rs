//! A live Unix session leader cannot protect ordinary tagged workers.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

use clud::orphan_reaper;

use crate::reaper::reaper_orphan_sweep_survival::{
    a_dead_originator_pid, quiet, sweep_until_selected,
};

#[test]
fn exit_scan_reaps_a_tagged_worker_in_a_live_foreign_session() {
    let me = std::process::id();
    assert_tagged_session_worker_is_reaped(me, |_| orphan_reaper::scan_and_report(me, &quiet()));
}

#[test]
fn orphan_sweep_reaps_a_tagged_worker_in_a_live_foreign_session() {
    assert_tagged_session_worker_is_reaped(a_dead_originator_pid(), |worker| {
        orphan_reaper::reap_orphans_filtered(&quiet(), &mut |pid| pid == worker)
    });
}

fn assert_tagged_session_worker_is_reaped(
    originator: u32,
    mut sweep: impl FnMut(u32) -> orphan_reaper::ReapOutcome,
) {
    let _guard = crate::reaper::lock_reaper_tests();
    // Keep the session leader alive and tag only its worker. The shell stays
    // the leader because it waits for the background job.
    let mut leader = Command::new("setsid")
        .args([
            "sh",
            "-c",
            r#"RUNNING_PROCESS_ORIGINATOR="$1" sleep 30 & printf '%s\n' "$!"; wait "$!""#,
            "sh",
            &format!("CLUD:{originator}"),
        ])
        .env_remove(running_process::ORIGINATOR_ENV_VAR)
        .env_remove(running_process::DAEMON_MARKER_ENV_VAR)
        .stdout(Stdio::piped())
        .spawn()
        .expect("start a separate session");
    let mut line = String::new();
    BufReader::new(leader.stdout.take().expect("worker PID pipe"))
        .read_line(&mut line)
        .expect("read worker PID");
    let worker = line.trim().parse::<u32>().expect("parse worker PID");

    // SAFETY: getsid queries the kernel for a PID, without using pointers.
    let worker_session = unsafe { libc::getsid(worker as libc::pid_t) };
    let outcome = sweep_until_selected(worker, || sweep(worker));
    if !outcome.reaped_pids.contains(&worker) {
        // Only this test's process tree, even if the assertion below fails.
        clud::process_tree::kill_tree(worker);
    }
    let worker_status = clud::sync::wait_child(
        &mut leader,
        clud::sync::Deadline::after(std::time::Duration::from_secs(5)),
    )
    .expect("wait for session leader");

    assert!(
        outcome.reaped_pids.contains(&worker),
        "tagged worker was not reaped: {outcome:?}"
    );
    assert_eq!(worker_session as u32, leader.id());
    assert!(!worker_status.success(), "the worker exited normally");
}

fn unshare_mount_ns_supported() -> bool {
    Command::new("unshare")
        .args(["-rm", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// #3063: a `setsid()` session leader (such as `libfuse` / `erofsfuse`) left
/// alone inside an abandoned private mount namespace (`unshare -rm`) has no
/// external process able to reach it and must be reaped rather than spared as
/// `session_leader`.
#[test]
fn orphan_sweep_reaps_session_leader_in_abandoned_private_mount_namespace() {
    if !unshare_mount_ns_supported() {
        return;
    }
    let _guard = crate::reaper::REAPER_TEST_LOCK
        .lock()
        .expect("reaper test lock poisoned");
    let originator = a_dead_originator_pid();
    let mut launcher = Command::new("unshare")
        .args([
            "-rm",
            "sh",
            "-c",
            r#"RUNNING_PROCESS_ORIGINATOR="$1" setsid sh -c 'printf "%s\n" "$$"; exec sleep 30 </dev/null >/dev/null 2>&1' </dev/null &"#,
            "sh",
            &format!("CLUD:{originator}"),
        ])
        .env_remove(running_process::ORIGINATOR_ENV_VAR)
        .env_remove(running_process::DAEMON_MARKER_ENV_VAR)
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn unshare private mount namespace");
    let mut line = String::new();
    BufReader::new(launcher.stdout.take().expect("child PID pipe"))
        .read_line(&mut line)
        .expect("read detached child PID");
    let detached = line.trim().parse::<u32>().expect("parse detached PID");
    // Wait for `unshare` + `sh` to exit so `detached` is the sole occupant of
    // the private mount namespace.
    let status = launcher.wait().expect("wait for unshare launcher");
    assert!(status.success(), "unshare launcher failed: {status}");

    let outcome = sweep_until_selected(detached, || {
        orphan_reaper::reap_orphans_filtered(&quiet(), &mut |pid| pid == detached)
    });
    if !outcome.reaped_pids.contains(&detached) {
        clud::process_tree::kill_tree(detached);
    }

    assert!(
        outcome.reaped_pids.contains(&detached),
        "abandoned private mount-ns session leader was not reaped: {outcome:?}"
    );
    assert!(
        outcome.spared.is_empty(),
        "abandoned private mount-ns session leader must not be spared: {:?}",
        outcome.spared
    );
}

/// #3063 counterweight: if another live non-candidate process still occupies
/// the private mount namespace, the namespace is active and its detached
/// session leader stays spared.
#[test]
fn orphan_sweep_spares_session_leader_in_active_private_mount_namespace() {
    if !unshare_mount_ns_supported() {
        return;
    }
    let _guard = crate::reaper::REAPER_TEST_LOCK
        .lock()
        .expect("reaper test lock poisoned");
    let originator = a_dead_originator_pid();
    let mut holder = Command::new("unshare")
        .args([
            "-rm",
            "sh",
            "-c",
            r#"RUNNING_PROCESS_ORIGINATOR="$1" setsid sh -c 'printf "%s\n" "$$"; exec sleep 30 </dev/null >/dev/null 2>&1' </dev/null & sleep 30 >/dev/null 2>&1"#,
            "sh",
            &format!("CLUD:{originator}"),
        ])
        .env_remove(running_process::ORIGINATOR_ENV_VAR)
        .env_remove(running_process::DAEMON_MARKER_ENV_VAR)
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn active unshare private mount namespace");
    let mut line = String::new();
    BufReader::new(holder.stdout.take().expect("child PID pipe"))
        .read_line(&mut line)
        .expect("read detached child PID");
    let detached = line.trim().parse::<u32>().expect("parse detached PID");

    let outcome = sweep_until_selected(detached, || {
        orphan_reaper::reap_orphans_filtered(&quiet(), &mut |pid| pid == detached)
    });
    clud::process_tree::kill_tree(detached);
    clud::process_tree::kill_tree(holder.id());
    let _ = holder.wait();

    assert!(
        !outcome.reaped_pids.contains(&detached),
        "active private mount-ns session leader must not be reaped: {outcome:?}"
    );
    assert!(
        outcome.spared.iter().any(|s| {
            s.pid == detached && s.reason == clud::reaper_facts::SpareReason::SessionLeader
        }),
        "expected active private mount-ns session leader to be spared as session_leader: {:?}",
        outcome.spared
    );
}
