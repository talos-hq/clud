use super::super::session_tmp_cap::{enforce_limits_at, Limits, UnitState};
use super::super::session_tmp_live::{env_path_refs, LiveSignals, ProcFacts};
use super::*;

const KIB: u64 = 1024;

fn hours(n: u64) -> Duration {
    Duration::from_secs(n * 3600)
}

fn set_mtime(path: &Path, when: SystemTime) {
    filetime::set_file_mtime(path, filetime::FileTime::from_system_time(when)).unwrap();
}

/// Set every mtime under `path` (inclusive) to `when`, files before their
/// directory so the directory keeps the value.
fn age_tree(path: &Path, when: SystemTime) {
    if path.is_dir() {
        for entry in fs::read_dir(path).unwrap().flatten() {
            age_tree(&entry.path(), when);
        }
    }
    set_mtime(path, when);
}

/// `dir/<name>` with `len` bytes, creating `dir`.
fn blob(dir: &Path, name: &str, len: u64) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join(name), vec![0u8; len as usize]).unwrap();
}

/// A cargo-like target dir (`CACHEDIR.TAG`) of `len` bytes.
fn target_dir(dir: &Path, len: u64) {
    blob(&dir.join("debug"), "big.rlib", len);
    fs::write(
        dir.join("CACHEDIR.TAG"),
        b"Signature: 8a477f597d28d172789f06886806bc55",
    )
    .unwrap();
}

/// A live session scratchpad at the unit depth (`claude-1/s/<id>`): a fresh
/// note, one cold target dir, one fresh target dir and one cold data dir.
struct Layout {
    unit: PathBuf,
    cold_target: PathBuf,
    fresh_target: PathBuf,
    cold_data: PathBuf,
}

fn live_scratchpad(root: &Path, now: SystemTime) -> Layout {
    let unit = root.join("claude-1/s/123");
    let pad = unit.join("scratchpad");
    let cold_target = pad.join("4777/target");
    target_dir(&cold_target, 40 * KIB);
    age_tree(&pad.join("4777"), now - hours(30));
    let fresh_target = pad.join("4778/target");
    target_dir(&fresh_target, 20 * KIB);
    let cold_data = pad.join("results");
    blob(&cold_data, "bench.csv", 30 * KIB);
    age_tree(&cold_data, now - hours(30));
    blob(&pad, "notes.md", KIB);
    Layout {
        unit,
        cold_target,
        fresh_target,
        cold_data,
    }
}

fn limits(cap: u64, ceiling: u64) -> Limits {
    Limits {
        cap,
        live_unit_ceiling: ceiling,
    }
}

#[test]
fn build_state_markers() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let dir = |name: &str, files: &[&str]| {
        let d = tmp.path().join(name);
        fs::create_dir_all(&d).unwrap();
        for f in files {
            fs::write(d.join(f), b"x").unwrap();
        }
        d
    };
    assert!(is_build_state(&dir("tag", &["CACHEDIR.TAG"])));
    assert!(is_build_state(&dir("cargo", &[".rustc_info.json"])));
    assert!(is_build_state(&dir(
        "soldr",
        &["state.sqlite3", "daemon-bringup.jsonl"]
    )));
    assert!(!is_build_state(&dir("half-soldr", &["state.sqlite3"])));
    assert!(!is_build_state(&dir("data", &["bench.csv"])));
}

#[test]
fn a_live_unit_over_the_ceiling_loses_only_cold_build_state() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let layout = live_scratchpad(tmp.path(), now);
    let report = enforce_limits_at(
        tmp.path(),
        limits(KIB, 60 * KIB),
        now,
        false,
        LiveSignals::nothing_live,
    );
    assert_eq!(report.evicted, 0, "{report:?}");
    assert_eq!(report.trimmed, 1, "{report:?}");
    assert!(report.trimmed_bytes >= 40 * KIB, "{report:?}");
    assert!(!layout.cold_target.exists(), "cold target dir kept");
    assert!(layout.fresh_target.join("debug/big.rlib").exists());
    assert!(
        layout.cold_data.join("bench.csv").exists(),
        "plain data evicted"
    );
    assert!(layout.unit.join("scratchpad/notes.md").exists());
    assert!(report.over_ceiling.is_empty(), "{report:?}");
    assert!(report.summary_line().contains("trimmed 1 cold build dir"));
}

#[test]
fn a_referenced_cold_target_stays_and_the_unit_is_reported() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let layout = live_scratchpad(tmp.path(), now);
    let cold_target = layout.cold_target.clone();
    let report = enforce_limits_at(tmp.path(), limits(KIB, 60 * KIB), now, false, || {
        LiveSignals::nothing_live().with_env_refs(vec![cold_target.join("debug")])
    });
    assert_eq!(report.trimmed, 0, "{report:?}");
    assert!(layout.cold_target.join("debug/big.rlib").exists());
    assert_eq!(report.over_ceiling.len(), 1, "{report:?}");
    assert_eq!(report.over_ceiling[0].path, layout.unit);
    let warnings = report.ceiling_warnings();
    assert!(
        warnings[0].contains("tmp.live_unit_max_bytes"),
        "{warnings:?}"
    );
}

#[test]
fn trimming_needs_a_consulted_census_and_honours_dry_run_and_zero() {
    for (live, dry_run, ceiling) in [
        (LiveSignals::default(), false, 60 * KIB),
        (LiveSignals::nothing_live(), true, 60 * KIB),
        (LiveSignals::nothing_live(), false, 0),
    ] {
        let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let now = SystemTime::now();
        let layout = live_scratchpad(tmp.path(), now);
        let report = enforce_limits_at(tmp.path(), limits(KIB, ceiling), now, dry_run, || live);
        assert!(layout.cold_target.join("debug/big.rlib").exists());
        assert_eq!(report.trimmed, usize::from(dry_run), "{report:?}");
        if dry_run {
            assert!(report.summary_line().contains("would trim"));
        }
    }
}

#[test]
fn a_unit_under_the_ceiling_is_not_trimmed() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let layout = live_scratchpad(tmp.path(), now);
    let report = enforce_limits_at(
        tmp.path(),
        limits(KIB, 500 * KIB),
        now,
        false,
        LiveSignals::nothing_live,
    );
    assert_eq!(report.trimmed, 0);
    assert!(layout.cold_target.exists());
}

#[test]
fn a_hard_linked_fresh_file_does_not_keep_a_dead_unit_live() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let root = tmp.path().join("managed");
    let unit = root.join("claude-1/s/dead");
    blob(&unit.join("soldr/toolchains"), "data", 20 * KIB);
    // A toolchain-store object shared with the unit, rewritten in place just now.
    let store = tmp.path().join("store-object");
    fs::write(&store, b"manifest").unwrap();
    fs::hard_link(&store, unit.join("soldr/toolchains/manifest.toml")).unwrap();
    age_tree(&unit, now - hours(30));
    set_mtime(&store, now);
    let report = enforce_limits_at(&root, limits(KIB, 0), now, false, LiveSignals::nothing_live);
    assert_eq!(report.evicted, 1, "{report:?}");
    assert!(!unit.exists());
    assert_eq!(
        fs::read(&store).unwrap(),
        b"manifest",
        "shared inode touched"
    );
}

#[test]
fn a_fresh_single_link_file_still_keeps_the_unit_live() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let unit = tmp.path().join("claude-1/s/busy");
    blob(&unit, "data", 20 * KIB);
    age_tree(&unit, now - hours(30));
    set_mtime(&unit.join("data"), now);
    let report = enforce_limits_at(
        tmp.path(),
        limits(KIB, 0),
        now,
        false,
        LiveSignals::nothing_live,
    );
    assert_eq!(report.evicted, 0, "{report:?}");
    assert!(unit.join("data").exists());
}

#[test]
fn the_report_names_the_biggest_units_with_their_state() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    let big = tmp.path().join("claude-1/s/big");
    blob(&big, "data", 30 * KIB);
    let small = tmp.path().join("claude-1/s/small");
    blob(&small, "data", 10 * KIB);
    age_tree(&small, now - hours(30));
    let report = enforce_limits_at(
        tmp.path(),
        limits(KIB, 0),
        now,
        true,
        LiveSignals::nothing_live,
    );
    assert_eq!(report.top_units.len(), 2, "{report:?}");
    assert_eq!(report.top_units[0].path, big);
    assert_eq!(report.top_units[0].state, UnitState::LiveRecentWrite);
    assert_eq!(report.top_units[1].state, UnitState::Evicted);
    let lines = report.top_unit_lines();
    assert!(lines[0].contains("live: written within 6 h"), "{lines:?}");
    assert!(lines[1].contains("would evict"), "{lines:?}");
}

#[test]
fn within_cap_still_lists_the_biggest_units() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let now = SystemTime::now();
    blob(&tmp.path().join("claude-1/s/a"), "data", KIB);
    let report = enforce_limits_at(
        tmp.path(),
        limits(100 * KIB, 0),
        now,
        true,
        LiveSignals::nothing_live,
    );
    assert_eq!(report.top_units.len(), 1);
    assert_eq!(report.top_units[0].state, UnitState::NotNeeded);
}

#[test]
fn path_refs_cover_env_lists_and_argv_and_keep_absolute_paths() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    let list = std::env::join_paths([&a, &b]).unwrap();
    let mut entry = std::ffi::OsString::from("CARGO_TARGET_DIR=");
    entry.push(&list);
    let c = tmp.path().join("c");
    let d = tmp.path().join("d");
    let mut flag = std::ffi::OsString::from("--root=");
    flag.push(&d);
    let facts = ProcFacts {
        environ: vec![entry, "LANG=C.UTF-8".into(), "EMPTY=".into()],
        cmd: vec!["soldr".into(), c.clone().into(), flag, "relative/x".into()],
        ..Default::default()
    };
    let refs = env_path_refs(&[facts]);
    assert!(refs.contains(&a) && refs.contains(&b), "{refs:?}");
    assert!(refs.contains(&c) && refs.contains(&d), "{refs:?}");
    assert!(refs.iter().all(|p| p.is_absolute()), "{refs:?}");
}

#[test]
fn references_ignore_ancestors_and_fail_safe_without_a_census() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let dir = tmp.path().join("pad/target");
    fs::create_dir_all(&dir).unwrap();
    let ancestor = LiveSignals::new(Some(vec![tmp.path().join("pad")]), Some(Default::default()));
    assert!(!ancestor.references(&dir));
    let inside = LiveSignals::new(Some(vec![dir.join("debug")]), Some(Default::default()));
    assert!(inside.references(&dir));
    assert!(LiveSignals::default().references(&dir));
}
