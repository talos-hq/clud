use super::super::session_tmp_live::LiveSignals;
use super::*;
use std::time::Duration;

const KIB: u64 = 1024;

/// Write `len` bytes to `root/<rel>/data` and age every mtime in the session
/// dir to `age`. Returns the session dir (`root/<rel>`).
fn session(root: &Path, rel: &str, len: u64, age: Duration, now: SystemTime) -> PathBuf {
    let dir = root.join(rel);
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("data");
    fs::write(&file, vec![0u8; len as usize]).unwrap();
    let when = now - age;
    for path in [&file, &dir] {
        set_mtime(path, when);
    }
    dir
}

/// Set `path`'s mtime. Not `File::open(..).set_modified(..)`: on Windows
/// that handle is read-only, so `SetFileTime` fails with "Access is denied"
/// (and a directory cannot be opened at all without
/// `FILE_FLAG_BACKUP_SEMANTICS`). `filetime` opens the handle correctly on
/// every platform.
fn set_mtime(path: &Path, when: SystemTime) {
    filetime::set_file_mtime(path, filetime::FileTime::from_system_time(when)).unwrap();
}

fn hours(n: u64) -> Duration {
    Duration::from_secs(n * 3600)
}

#[test]
fn readonly_parent_of_an_idle_leaf_is_reclaimed_without_changing_shared_file_mode() {
    if !crate::platform::host::UNIX {
        return;
    }
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().join("managed");
    let parent = root.join("skill_batch/hermes-agent");
    fs::create_dir_all(&parent).unwrap();
    let file = parent.join("SKILL.md");
    let cached = tmp.path().join("protected-cache-file");
    fs::write(&cached, vec![0u8; 2 * KIB as usize]).unwrap();
    fs::hard_link(&cached, &file).unwrap();
    let now = SystemTime::now();
    for path in [&file, &parent] {
        set_mtime(path, now - hours(30));
    }
    crate::platform::gc_test_fs::set_mode(&cached, 0o444).unwrap();
    crate::platform::gc_test_fs::set_mode(&parent, 0o555).unwrap();
    let report = enforce_cap_at(&root, KIB, now, false, LiveSignals::nothing_live);
    crate::platform::gc_test_fs::set_mode(&parent, 0o700).unwrap();
    assert_eq!(report.evicted, 1, "{report:?}");
    assert_eq!(report.failed, 0, "{report:?}");
    assert!(!file.exists());
    assert!(fs::metadata(&cached).unwrap().permissions().readonly());
    assert_eq!(fs::read(cached).unwrap(), vec![0u8; 2 * KIB as usize]);
}

#[test]
fn a_live_cwd_inside_the_root_protects_flattened_leaf_units() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let parent = session(
        tmp.path(),
        "skill_batch/hermes-agent",
        2 * KIB,
        hours(30),
        now,
    );
    let live = LiveSignals::new(Some(vec![parent.clone()]), Some(Default::default()));
    let report = enforce_cap_at(tmp.path(), KIB, now, false, || live);
    assert_eq!(report.evicted, 0, "{report:?}");
    assert_eq!(report.kept_live, 1, "{report:?}");
    assert!(parent.join("data").exists());
}

#[test]
fn live_or_unknown_readonly_leaf_is_not_chmodded_or_unlinked() {
    if !crate::platform::host::UNIX {
        return;
    }
    for unknown in [false, true] {
        let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let now = SystemTime::now();
        let parent = session(
            tmp.path(),
            "skill_batch/hermes-agent",
            2 * KIB,
            hours(30),
            now,
        );
        let file = parent.join("data");
        crate::platform::gc_test_fs::set_mode(&file, 0o444).unwrap();
        crate::platform::gc_test_fs::set_mode(&parent, 0o555).unwrap();
        let identity = crate::platform::rm_tool::file_identity(&fs::metadata(&file).unwrap());
        let paths = if unknown {
            None
        } else {
            Some(vec![parent.clone()])
        };
        let live = LiveSignals::new(paths, Some(Default::default()));
        let report = enforce_cap_at(tmp.path(), KIB, now, false, || live);
        let parent_unchanged = fs::metadata(&parent).unwrap().permissions().readonly();
        crate::platform::gc_test_fs::set_mode(&parent, 0o700).unwrap();
        assert_eq!(report.evicted, 0, "{report:?}");
        assert_eq!(report.failed, 0, "{report:?}");
        assert!(parent_unchanged);
        let metadata = fs::metadata(&file).unwrap();
        assert_eq!(crate::platform::rm_tool::file_identity(&metadata), identity);
        assert!(metadata.permissions().readonly());
    }
}

#[test]
fn readonly_parent_repair_leaves_live_sibling_directories_sealed() {
    if !crate::platform::host::UNIX {
        return;
    }
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let parent = session(
        tmp.path(),
        "skill_batch/hermes-agent",
        2 * KIB,
        hours(30),
        now,
    );
    let sibling = session(
        tmp.path(),
        "skill_batch/hermes-agent/live",
        2 * KIB,
        hours(30),
        now,
    );
    crate::platform::gc_test_fs::set_mode(&sibling, 0o555).unwrap();
    crate::platform::gc_test_fs::set_mode(&parent, 0o555).unwrap();
    let live = LiveSignals::new(Some(vec![sibling.clone()]), Some(Default::default()));
    let report = enforce_cap_at(tmp.path(), KIB, now, false, || live);
    let sibling_unchanged = fs::metadata(&sibling).unwrap().permissions().readonly();
    crate::platform::gc_test_fs::set_mode(&parent, 0o700).unwrap();
    crate::platform::gc_test_fs::set_mode(&sibling, 0o700).unwrap();
    assert_eq!(report.evicted, 1, "{report:?}");
    assert_eq!(report.failed, 0, "{report:?}");
    assert!(!parent.join("data").exists());
    assert!(sibling.join("data").exists());
    assert!(sibling_unchanged);
}

#[test]
fn global_root_or_ancestor_paths_do_not_pin_all_flattened_scratch() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let parent = session(
        tmp.path(),
        "skill_batch/hermes-agent",
        2 * KIB,
        hours(30),
        now,
    );
    let live = LiveSignals::new(
        Some(vec![
            tmp.path().to_path_buf(),
            tmp.path().parent().unwrap().into(),
        ]),
        Some(Default::default()),
    );
    let report = enforce_cap_at(tmp.path(), KIB, now, false, || live);
    assert_eq!(report.evicted, 1, "{report:?}");
    assert!(!parent.join("data").exists());
}

#[test]
fn under_cap_removes_nothing() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let s = session(tmp.path(), "claude-1/p/old", 10 * KIB, hours(100), now);
    let report = enforce_cap_at(tmp.path(), 100 * KIB, now, false, LiveSignals::nothing_live);
    assert_eq!(report.evicted, 0);
    assert!(s.exists());
}

#[test]
fn cap_zero_disables() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let s = session(tmp.path(), "claude-1/p/old", 10 * KIB, hours(100), now);
    let report = enforce_cap_at(tmp.path(), 0, now, false, LiveSignals::nothing_live);
    assert_eq!(
        report,
        CapReport {
            cap: 0,
            ..Default::default()
        }
    );
    assert!(s.exists());
}

#[test]
fn evicts_oldest_first_until_within_cap() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let oldest = session(tmp.path(), "claude-1/p/a", 10 * KIB, hours(30), now);
    let middle = session(tmp.path(), "claude-1/p/b", 10 * KIB, hours(20), now);
    let newer = session(tmp.path(), "claude-1/p/c", 10 * KIB, hours(10), now);
    let report = enforce_cap_at(tmp.path(), 15 * KIB, now, false, LiveSignals::nothing_live);
    assert_eq!(report.evicted, 2, "{report:?}");
    assert!(!oldest.exists() && !middle.exists());
    assert!(newer.exists(), "stops once within the cap");
}

#[test]
fn a_live_session_survives_even_when_far_over_cap() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    // Huge and actively written: must never be evicted.
    let live = session(
        tmp.path(),
        "claude-1/p/live",
        500 * KIB,
        Duration::from_secs(30),
        now,
    );
    let idle = session(tmp.path(), "claude-1/p/idle", 10 * KIB, hours(50), now);
    let report = enforce_cap_at(tmp.path(), KIB, now, false, LiveSignals::nothing_live);
    assert!(live.join("data").exists(), "live session data deleted");
    assert!(!idle.exists());
    assert_eq!(report.kept_live, 1);
    assert!(report.total_bytes > report.cap);
}

#[test]
fn old_dir_mtime_with_a_fresh_file_inside_is_live() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let s = session(tmp.path(), "claude-1/p/s", 50 * KIB, hours(80), now);
    // The dir mtime is ancient; a nested file was just written.
    let nested = s.join("deep");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("fresh"), b"x").unwrap();
    set_mtime(&s, now - hours(80));
    enforce_cap_at(tmp.path(), KIB, now, false, LiveSignals::nothing_live);
    assert!(s.exists());
}

#[test]
fn a_future_mtime_is_treated_as_live() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let s = session(tmp.path(), "claude-1/p/s", 50 * KIB, Duration::ZERO, now);
    set_mtime(&s.join("data"), now + hours(5));
    enforce_cap_at(tmp.path(), KIB, now, false, LiveSignals::nothing_live);
    assert!(s.exists());
}

#[test]
fn dry_run_reports_without_deleting() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let s = session(tmp.path(), "claude-1/p/old", 50 * KIB, hours(50), now);
    let report = enforce_cap_at(tmp.path(), KIB, now, true, LiveSignals::nothing_live);
    assert_eq!(report.evicted, 1);
    assert!(s.exists());
    assert!(report.summary_line().contains("would evict"));
}

#[test]
fn flat_files_are_units_and_siblings_of_live_sessions_go() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let live = session(
        tmp.path(),
        "claude-1/p/live",
        5 * KIB,
        Duration::from_secs(1),
        now,
    );
    let flat = tmp.path().join("scratch.bin");
    fs::write(&flat, vec![0u8; 50 * KIB as usize]).unwrap();
    set_mtime(&flat, now - hours(40));
    enforce_cap_at(tmp.path(), 10 * KIB, now, false, LiveSignals::nothing_live);
    assert!(!flat.exists());
    assert!(live.exists());
    assert!(tmp.path().join("claude-1/p").exists(), "parents stay");
}

#[test]
fn missing_root_is_empty() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let report = enforce_cap_at(
        &tmp.path().join("nope"),
        KIB,
        SystemTime::now(),
        false,
        LiveSignals::nothing_live,
    );
    assert_eq!(report.total_bytes, 0);
}

#[test]
fn idle_unit_with_a_live_process_inside_survives() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let parked = session(tmp.path(), "claude-1/p/parked", 50 * KIB, hours(30), now);
    let dead = session(tmp.path(), "claude-1/p/dead", 50 * KIB, hours(40), now);
    let signals = || LiveSignals::new(Some(vec![parked.join("work")]), Some(Default::default()));
    let report = enforce_cap_at(tmp.path(), KIB, now, false, signals);
    assert!(parked.join("data").exists(), "parked live session evicted");
    assert!(!dead.exists(), "the pass continues past a live unit");
    assert_eq!(report.kept_live, 1);
}

#[test]
fn idle_unit_with_a_tracked_session_id_survives() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let tracked = session(tmp.path(), "claude-1/p/sess-42", 50 * KIB, hours(30), now);
    let ids = std::collections::HashSet::from(["sess-42".to_string()]);
    let report = enforce_cap_at(tmp.path(), KIB, now, false, || {
        LiveSignals::new(Some(Vec::new()), Some(ids))
    });
    assert!(tracked.join("data").exists());
    assert_eq!(report.evicted, 0);
}

#[test]
fn unconsultable_signals_fail_safe() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let idle = session(tmp.path(), "claude-1/p/idle", 50 * KIB, hours(30), now);
    let report = enforce_cap_at(tmp.path(), KIB, now, false, LiveSignals::default);
    assert!(idle.join("data").exists());
    assert_eq!(report.kept_live, 0);
    assert_eq!(report.kept_unknown, 1);
    assert!(report
        .summary_line()
        .contains("Eviction blocked: process cwd/environment references unavailable"));
}

#[test]
fn foreign_uid_only_skips_report_warning_and_exit_zero() {
    let mut report = CapReport {
        cap: KIB,
        total_bytes: 10 * KIB,
        evicted: 3,
        reclaimed_bytes: 8 * KIB,
        unremovable_foreign: 2,
        ..Default::default()
    };
    assert_eq!(report.exit_code(), 0);
    let summary = report.summary_line();
    assert!(
        summary.contains("0 failed, 2 foreign-uid skipped."),
        "{summary}"
    );

    report.failed = 1;
    assert_eq!(report.exit_code(), 1);

    report.failed = 0;
    report.liveness_unavailable = Some("signals unavailable");
    assert_eq!(report.exit_code(), 1);
}

#[test]
fn an_idle_unit_holding_a_mode_000_directory_is_reclaimed() {
    if !crate::platform::host::UNIX {
        return;
    }
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let unit = session(tmp.path(), "claude-1/p/sess", 2 * KIB, hours(30), now);
    let sealed = unit.join("work");
    fs::create_dir_all(&sealed).unwrap();
    for path in [&sealed, &unit] {
        set_mtime(path, now - hours(30));
    }
    crate::platform::gc_test_fs::set_mode(&sealed, 0o000).unwrap();
    let report = enforce_cap_at(tmp.path(), KIB, now, false, LiveSignals::nothing_live);
    let _ = crate::platform::gc_test_fs::set_mode(&sealed, 0o700);
    assert_eq!(report.evicted, 1, "{report:?}");
    assert!(!unit.exists());
}

#[test]
fn a_fresh_file_hidden_in_a_mode_000_directory_keeps_the_unit() {
    if !crate::platform::host::UNIX {
        return;
    }
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let unit = session(tmp.path(), "claude-1/p/sess", 2 * KIB, hours(30), now);
    let sealed = unit.join("work");
    fs::create_dir_all(&sealed).unwrap();
    fs::write(sealed.join("fresh"), "just written").unwrap();
    for path in [&sealed, &unit] {
        set_mtime(path, now - hours(30));
    }
    crate::platform::gc_test_fs::set_mode(&sealed, 0o000).unwrap();
    let report = enforce_cap_at(tmp.path(), KIB, now, false, LiveSignals::nothing_live);
    let _ = crate::platform::gc_test_fs::set_mode(&sealed, 0o700);
    assert_eq!(report.evicted, 0, "{report:?}");
    assert!(sealed.join("fresh").exists());
}

#[test]
fn a_live_or_tracked_unit_with_a_mode_000_directory_is_never_touched() {
    if !crate::platform::host::UNIX {
        return;
    }
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let unit = session(tmp.path(), "claude-1/p/sess-9", 2 * KIB, hours(30), now);
    let sealed = unit.join("work");
    fs::create_dir_all(&sealed).unwrap();
    for path in [&sealed, &unit] {
        set_mtime(path, now - hours(30));
    }
    crate::platform::gc_test_fs::set_mode(&sealed, 0o000).unwrap();
    for live in [
        LiveSignals::new(Some(vec![unit.clone()]), Some(Default::default())),
        LiveSignals::new(
            Some(Vec::new()),
            Some(["sess-9".to_string()].into_iter().collect()),
        ),
    ] {
        let report = enforce_cap_at(tmp.path(), KIB, now, false, || live);
        assert_eq!(report.evicted, 0, "{report:?}");
        assert!(unit.join("data").exists());
        assert!(fs::read_dir(&sealed).is_err(), "live unit was chmodded");
    }
    crate::platform::gc_test_fs::set_mode(&sealed, 0o700).unwrap();
}

#[test]
fn an_uninspectable_sudo_process_does_not_block_eviction() {
    use super::super::session_tmp_live::{paths_from_facts, ProcFacts};
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let unit = session(tmp.path(), "claude-1/p/sess", 2 * KIB, hours(30), now);
    let shell = ProcFacts {
        cwd: Some(PathBuf::from("/somewhere/else")),
        environ: vec!["A=b".into()],
        same_user: true,
        ..Default::default()
    };
    // Real uid ours, effective uid root: cwd and environ are unreadable.
    let sudo = ProcFacts {
        cmd: vec!["sudo".into(), "true".into()],
        same_user: true,
        setuid_root_child: true,
        ..Default::default()
    };
    let paths = paths_from_facts(&shell, &[shell.clone(), sudo]);
    let live = LiveSignals::new(paths, Some(Default::default()));
    let report = enforce_cap_at(tmp.path(), KIB, now, false, || live);
    assert_eq!(report.evicted, 1, "{report:?}");
    assert!(!unit.exists());
}

#[test]
fn opening_sealed_directories_never_follows_a_symlink() {
    if !crate::platform::host::UNIX {
        return;
    }
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().join("managed");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    let now = SystemTime::now();
    let unit = session(&root, "claude-1/p/sess", 2 * KIB, hours(30), now);
    let sealed = unit.join("work");
    fs::create_dir_all(&sealed).unwrap();
    let link = unit.join("link");
    crate::platform::gc_test_fs::symlink(&outside, &link).unwrap();
    filetime::set_symlink_file_times(
        &link,
        filetime::FileTime::from_system_time(now - hours(30)),
        filetime::FileTime::from_system_time(now - hours(30)),
    )
    .unwrap();
    for path in [&sealed, &unit] {
        set_mtime(path, now - hours(30));
    }
    crate::platform::gc_test_fs::set_mode(&sealed, 0o000).unwrap();
    crate::platform::gc_test_fs::set_mode(&outside, 0o000).unwrap();
    let report = enforce_cap_at(&root, KIB, now, false, LiveSignals::nothing_live);
    let still_sealed = fs::read_dir(&outside).is_err();
    crate::platform::gc_test_fs::set_mode(&outside, 0o700).unwrap();
    assert_eq!(report.evicted, 1, "{report:?}");
    assert!(still_sealed, "the link target was chmodded");
}
