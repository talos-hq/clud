//! Rust `target/` reclamation — issue #510.
//!
//! `~/dev/**/target` is the single largest disk sink on a machine that
//! builds a lot of Rust, and clud's redb GC never sees it (it only tracks
//! worktrees / clones / extern-repos / trash / uv-cache). This module adds a
//! bounded, opt-in sweep: given a list of dev roots, find `target/` dirs that
//! sit next to a `Cargo.toml` and remove the ones whose mtime is older than a
//! threshold.
//!
//! Safety posture (deliberately conservative — this deletes regenerable build
//! output, but a mistaken delete still costs a rebuild):
//! - **Opt-in.** With no roots configured the sweep is a no-op. Enabled via
//!   `CLUD_GC_TARGET_ROOTS` (see `daemon/target_sweep.rs`).
//! - **Bounded discovery.** The walk is depth-limited and never crosses into
//!   `.git` / `node_modules` / a `target/` it already found. It never runs
//!   over the whole filesystem — only the explicitly configured roots.
//! - **mtime gate.** A `target/` touched within the threshold (default 3d)
//!   is left alone.
//! - **Cargo's locks (#3494).** Every Cargo lock file in the tree, at any
//!   depth, is held exclusively while the age is checked again and the tree is
//!   renamed aside; only the renamed copy is deleted. A held lock, a directory
//!   that cannot be read, or a process using the tree spares it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::delete_audit;
use super::process_use::{self, Snapshot};

/// Default staleness gate.
///
/// Was 14 days, on the reasoning that rebuilding `target/` is expensive so we
/// should err toward keeping it. That reasoning is right and the number was
/// still wrong: a retention window only reclaims anything if it is shorter
/// than the time the machine takes to fill its disk. On the workstation this
/// was measured on, a four-day-old filesystem held 1.07 TiB, 206 GB of it in
/// `target/` dirs — every one of them younger than 14 days, so the sweep ran
/// on schedule and correctly declined to delete a single byte while the disk
/// filled. A gate longer than the fill time is not a conservative policy, it
/// is an inactive one.
///
/// Three days is the shared floor: it matches `gc::session_tmp` and
/// `gc::uv_cache`, and 72h is what a Friday-evening-to-Monday-morning absence
/// (~63h) needs so a returning user still has their build output. Raise it
/// per-machine with `CLUD_GC_TARGET_STALE_DAYS` where rebuilds are the
/// scarcer resource.
pub const DEFAULT_STALE_DAYS: u64 = 3;

/// How deep the discovery walk descends from each configured root before
/// giving up. Deep enough for `root/<repo>/<crate>/target` layouts, shallow
/// enough to stay cheap.
pub const MAX_DEPTH: usize = 6;

/// Directory names we never descend into during discovery.
const SKIP_DIRS: &[&str] = &[".git", "node_modules", ".claude"];

/// Name prefix of a `target/` renamed aside for deletion.
const ASIDE_PREFIX: &str = ".target.clud-sweep-";

/// The lock files Cargo takes in a build or artifact directory (old layout,
/// then the split build-dir/artifact-dir names).
const CARGO_LOCKS: [&str; 3] = [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];

/// Outcome of a sweep. `bytes_freed` is best-effort (summed before removal).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SweepReport {
    pub targets_removed: usize,
    pub bytes_freed: u64,
    pub skipped: usize,
    pub dry_run: bool,
}

/// Discover `target/` directories under `root` (bounded by [`MAX_DEPTH`]).
/// A directory qualifies when it is named `target` and has a sibling
/// `Cargo.toml`. The walk does not descend into a qualifying `target/`.
pub fn find_target_dirs(root: &Path) -> Vec<PathBuf> {
    walk_root(root).0
}

/// `target/` directories under `root`, and renamed-aside leftovers of earlier
/// sweeps that could not be fully deleted.
fn walk_root(root: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut found, mut leftovers) = (Vec::new(), Vec::new());
    walk(root, 0, &mut found, &mut leftovers);
    (found, leftovers)
}

fn walk(dir: &Path, depth: usize, found: &mut Vec<PathBuf>, leftovers: &mut Vec<PathBuf>) {
    if depth > MAX_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        // Symlinks are never followed: a linked `target/` or tree could point
        // outside the worktree (#2302 review).
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if SKIP_DIRS.contains(&name.as_ref()) {
            continue;
        }
        if name == "target" && path.with_file_name("Cargo.toml").exists() {
            // `path.with_file_name("Cargo.toml")` resolves to the sibling of
            // `target/` — i.e. `<crate>/Cargo.toml`. Qualifies; don't recurse
            // into build output.
            found.push(path);
            continue;
        }
        if name.starts_with(ASIDE_PREFIX) && path.with_file_name("Cargo.toml").is_file() {
            leftovers.push(path);
            continue;
        }
        walk(&path, depth + 1, found, leftovers);
    }
}

/// Defense-in-depth over-match guard (issue #893): refuse to remove anything
/// that is not verifiably Rust build output — a directory named exactly
/// `target` with a sibling `Cargo.toml`. The discovery walk already enforces
/// both conditions, so this re-checks them independently at the deletion
/// boundary: a future edit to [`walk`] that loosens matching must also get
/// past this guard before it can delete something that is not build output.
pub fn ensure_removable_build_output(path: &Path) -> Result<(), String> {
    if path.file_name() != Some(std::ffi::OsStr::new("target")) {
        return Err(format!(
            "refusing non-build-output path: final component is not `target`: {}",
            path.display()
        ));
    }
    if !path.with_file_name("Cargo.toml").is_file() {
        return Err(format!(
            "refusing `target/` without a sibling Cargo.toml: {}",
            path.display()
        ));
    }
    Ok(())
}

/// Sweep every configured root, removing stale `target/` dirs. `threshold`
/// is the age gate; `now` is injectable for tests. No roots ⇒ empty report.
pub fn sweep_roots_at(
    roots: &[PathBuf],
    now: SystemTime,
    threshold: Duration,
    dry_run: bool,
) -> SweepReport {
    sweep_roots_with(roots, now, threshold, dry_run, &SweepEnv::HOST)
}

/// The two points between the age check and the deletion where a test hook
/// runs, standing in for a user who arrives there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Window {
    /// The age check passed; no lock is held yet.
    AgeChecked,
    /// Cargo's locks are held; the tree is about to be renamed aside.
    Locked,
}

/// What the sweep asks of the host, injectable so tests can arrive between the
/// steps and reproduce Windows' refusal to rename a tree with open files.
pub(crate) struct SweepEnv<'a> {
    pub(crate) hook: &'a dyn Fn(Window, &Path),
    pub(crate) scan: &'a dyn Fn() -> Snapshot,
    pub(crate) rename: &'a dyn Fn(&Path, &Path) -> io::Result<()>,
    /// A file held open anywhere in a tree makes renaming it fail.
    pub(crate) open_files_block_rename: bool,
    /// Whether another file system is mounted somewhere inside a tree.
    pub(crate) nested_mount: &'a dyn Fn(&Path) -> Result<bool, String>,
}

impl SweepEnv<'static> {
    pub(crate) const HOST: Self = Self {
        hook: &|_, _| {},
        scan: &process_use::scan,
        rename: &|from, to| fs::rename(from, to),
        open_files_block_rename: !crate::platform::host::UNIX,
        nested_mount: &nested_mount,
    };
}

fn nested_mount(tree: &Path) -> Result<bool, String> {
    // The mount table lists resolved paths.
    let resolved = fs::canonicalize(tree).map_err(|error| error.to_string())?;
    crate::platform::rm_guard::contains_nested_mount(&resolved)
}

/// Why `tree` must not be deleted as far as mounts go: deleting across a mount
/// would empty the other file system.
fn mount_objection(tree: &Path, env: &SweepEnv<'_>) -> Option<String> {
    match (env.nested_mount)(tree) {
        Ok(false) => None,
        Ok(true) => Some("another file system is mounted inside".to_string()),
        Err(error) => Some(format!("cannot check for mounts: {error}")),
    }
}

/// Entries one tree may hold; a larger one is left alone rather than walked
/// without end.
const SCAN_BUDGET: usize = 5_000_000;

/// What a full walk of one tree found.
pub(crate) struct TreeScan {
    newest: SystemTime,
    bytes: u64,
    locks: Vec<PathBuf>,
}

impl TreeScan {
    fn is_stale(&self, now: SystemTime, threshold: Duration) -> bool {
        // Clock skew (future mtime): treat as fresh.
        now.duration_since(self.newest)
            .is_ok_and(|age| age > threshold)
    }
}

/// Walk all of `tree`, at every depth, without following symlinks. Fails when
/// anything cannot be read or the tree holds more than `budget` entries: what
/// was not seen may be a lock or fresh output.
pub(crate) fn scan_tree(tree: &Path, mut budget: usize) -> io::Result<TreeScan> {
    let mut scan = TreeScan {
        newest: fs::symlink_metadata(tree)?.modified()?,
        bytes: 0,
        locks: Vec::new(),
    };
    let mut dirs = vec![tree.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            budget = budget
                .checked_sub(1)
                .ok_or_else(|| io::Error::other("too many entries to check"))?;
            // Does not follow a symlink.
            let meta = entry.metadata()?;
            scan.newest = scan.newest.max(meta.modified()?);
            if meta.is_dir() {
                dirs.push(entry.path());
                continue;
            }
            scan.bytes = scan.bytes.saturating_add(meta.len());
            if CARGO_LOCKS.iter().any(|name| entry.file_name() == *name) {
                scan.locks.push(entry.path());
            }
        }
    }
    Ok(scan)
}

/// Cargo lock files held by the sweep, keyed by path relative to the tree.
type HeldLocks = Vec<(PathBuf, fs::File)>;

/// Take every lock in `locks` that `held` does not already have.
fn lock_cargo(tree: &Path, locks: &[PathBuf], held: &mut HeldLocks) -> Result<(), String> {
    use crate::file_lock::FileExt;
    for path in locks {
        let relative = path.strip_prefix(tree).unwrap_or(path).to_path_buf();
        if held.iter().any(|(known, _)| *known == relative) {
            continue;
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
        if !matches!(FileExt::try_lock_exclusive(&file), Ok(true)) {
            return Err(format!("Cargo lock held: {}", path.display()));
        }
        held.push((relative, file));
    }
    Ok(())
}

/// Lock all of `tree` and check its age again under the locks.
fn claim(
    tree: &Path,
    held: &mut HeldLocks,
    now: SystemTime,
    threshold: Duration,
) -> Result<(), String> {
    let scan = |tree: &Path| scan_tree(tree, SCAN_BUDGET).map_err(|e| format!("cannot check: {e}"));
    lock_cargo(tree, &scan(tree)?.locks, held)?;
    let again = scan(tree)?;
    lock_cargo(tree, &again.locks, held)?;
    if !again.is_stale(now, threshold) {
        return Err("fresh output".to_string());
    }
    Ok(())
}

/// A stale `target/`, or a copy an earlier sweep renamed aside and left.
struct Candidate {
    path: PathBuf,
    leftover: bool,
    bytes: u64,
}

/// A tree renamed aside and waiting for the second process check.
struct Aside {
    target: Option<PathBuf>,
    /// `target`, resolved while it still existed.
    canonical: Option<PathBuf>,
    /// The directory to delete: the renamed tree sits inside it.
    container: PathBuf,
    held: HeldLocks,
    bytes: u64,
}

fn skip(report: &mut SweepReport, path: &Path, reason: &str) {
    eprintln!("[clud] target sweep: kept {}: {reason}", path.display());
    report.skipped += 1;
}

/// The stale trees under `root`.
fn candidates(
    root: &Path,
    now: SystemTime,
    threshold: Duration,
    report: &mut SweepReport,
    found: &mut Vec<Candidate>,
    env: &SweepEnv<'_>,
) {
    let (targets, leftovers) = walk_root(root);
    for leftover in leftovers {
        // A container holds the renamed tree; age that, not the container.
        let inner = leftover.join("target");
        let tree = if inner.is_dir() { &inner } else { &leftover };
        if let Some(reason) = mount_objection(tree, env) {
            skip(report, &leftover, &reason);
            continue;
        }
        match scan_tree(tree, SCAN_BUDGET) {
            Ok(scan) if scan.is_stale(now, threshold) => found.push(Candidate {
                bytes: scan.bytes,
                path: leftover,
                leftover: true,
            }),
            Ok(_) => {}
            Err(error) => skip(report, &leftover, &format!("cannot check: {error}")),
        }
    }
    for target in targets {
        // Cheap and shallow first: most trees are plainly fresh.
        let recent = newest_build_mtime(&target).is_none_or(|mtime| {
            now.duration_since(mtime)
                .map_or(true, |age| age <= threshold)
        });
        if recent {
            continue;
        }
        if let Err(reason) = ensure_removable_build_output(&target) {
            skip(report, &target, &reason);
            continue;
        }
        if let Some(reason) = mount_objection(&target, env) {
            skip(report, &target, &reason);
            continue;
        }
        match scan_tree(&target, SCAN_BUDGET) {
            Ok(scan) if scan.is_stale(now, threshold) => found.push(Candidate {
                bytes: scan.bytes,
                path: target,
                leftover: false,
            }),
            Ok(_) => {}
            Err(error) => skip(report, &target, &format!("cannot check: {error}")),
        }
    }
}

/// A new directory beside `target` that git ignores, to rename it into.
fn new_container(target: &Path) -> io::Result<PathBuf> {
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let container = target.with_file_name(format!("{ASIDE_PREFIX}{}-{stamp}", std::process::id()));
    fs::create_dir_all(&container)?;
    fs::write(container.join(".gitignore"), "*\n")?;
    Ok(container)
}

/// Remove a container that no longer holds anything.
fn drop_container(container: &Path) {
    let _ = fs::remove_file(container.join(".gitignore"));
    let _ = fs::remove_dir(container);
}

/// Put a renamed tree back. Fails only if a build already made a new
/// `target/`; the copy then stays as a leftover for a later sweep.
fn restore(mut aside: Aside, env: &SweepEnv<'_>) {
    let Some(target) = aside.target else {
        return;
    };
    if env.open_files_block_rename {
        aside.held.clear();
    }
    match (env.rename)(&aside.container.join("target"), &target) {
        Ok(()) => drop_container(&aside.container),
        Err(error) => eprintln!(
            "[clud] target sweep: could not put {} back, left in {}: {error}",
            target.display(),
            aside.container.display()
        ),
    }
}

/// Lock one `target/`, check it again, and rename it aside.
fn move_aside(
    target: PathBuf,
    bytes: u64,
    now: SystemTime,
    threshold: Duration,
    env: &SweepEnv<'_>,
) -> Result<Aside, (PathBuf, String)> {
    (env.hook)(Window::AgeChecked, &target);
    let mut held = HeldLocks::new();
    if let Err(reason) = claim(&target, &mut held, now, threshold) {
        return Err((target, reason));
    }
    (env.hook)(Window::Locked, &target);
    let canonical = fs::canonicalize(&target).ok();
    let container = match new_container(&target) {
        Ok(container) => container,
        Err(error) => {
            return Err((
                target,
                format!("cannot make a directory beside it: {error}"),
            ))
        }
    };
    // Windows refuses to rename a tree holding an open file, which is the
    // same protection: a build that opens a lock here makes it fail.
    if env.open_files_block_rename {
        held.clear();
    }
    // Audit *before* acting (#893) so even a crash mid-deletion leaves the
    // line that explains it.
    let rule = format!("target-sweep stale>{}d", threshold.as_secs() / 86_400);
    delete_audit::record("gc.target-sweep", &target, &rule);
    let copy = container.join("target");
    if let Err(error) = (env.rename)(&target, &copy) {
        drop_container(&container);
        return Err((target, format!("rename failed: {error}")));
    }
    let mut aside = Aside {
        canonical,
        container,
        held,
        bytes,
        target: Some(target.clone()),
    };
    // A build may have added a profile directory and its lock since the scan.
    if let Err(reason) = claim(&copy, &mut aside.held, now, threshold) {
        restore(aside, env);
        return Err((target, reason));
    }
    Ok(aside)
}

/// Lock a leftover so that a build still writing into it keeps it.
fn claim_leftover(leftover: PathBuf, bytes: u64) -> Result<Aside, (PathBuf, String)> {
    let mut held = HeldLocks::new();
    let locked = scan_tree(&leftover, SCAN_BUDGET)
        .map_err(|e| format!("cannot check: {e}"))
        .and_then(|scan| lock_cargo(&leftover, &scan.locks, &mut held));
    if let Err(reason) = locked {
        return Err((leftover, reason));
    }
    delete_audit::record("gc.target-sweep", &leftover, "target-sweep leftover");
    Ok(Aside {
        target: None,
        canonical: None,
        container: leftover,
        held,
        bytes,
    })
}

/// Check the processes once more, then delete or put back each renamed tree.
fn delete_aside(renamed: Vec<Aside>, env: &SweepEnv<'_>, report: &mut SweepReport) {
    if renamed.is_empty() {
        return;
    }
    let processes = (env.scan)();
    for mut aside in renamed {
        let copy = aside.container.clone();
        // A process started before the rename names the old path on its
        // command line; its executable and directory follow the rename.
        let mut roots = vec![copy.as_path()];
        roots.extend(aside.target.as_deref());
        roots.extend(aside.canonical.as_deref());
        if processes.uses(&roots) {
            let shown = aside.target.clone().unwrap_or_else(|| copy.clone());
            skip(report, &shown, "a running process uses it");
            restore(aside, env);
            continue;
        }
        // Asked again here: a mount may have appeared since the tree was
        // chosen, and it moved with the rename.
        if let Some(reason) = mount_objection(&copy, env) {
            let shown = aside.target.clone().unwrap_or_else(|| copy.clone());
            skip(report, &shown, &reason);
            restore(aside, env);
            continue;
        }
        if env.open_files_block_rename {
            aside.held.clear();
        }
        match fs::remove_dir_all(&aside.container) {
            Ok(()) if aside.target.is_some() => {
                report.targets_removed += 1;
                report.bytes_freed = report.bytes_freed.saturating_add(aside.bytes);
            }
            Ok(()) => {}
            // Retried as a leftover by a later sweep.
            Err(error) => skip(report, &aside.container, &format!("delete failed: {error}")),
        }
    }
}

/// [`sweep_roots_at`] with the host injected.
pub(crate) fn sweep_roots_with(
    roots: &[PathBuf],
    now: SystemTime,
    threshold: Duration,
    dry_run: bool,
    env: &SweepEnv<'_>,
) -> SweepReport {
    let mut report = SweepReport {
        dry_run,
        ..Default::default()
    };
    let mut found = Vec::new();
    for root in roots {
        candidates(root, now, threshold, &mut report, &mut found, env);
    }
    if found.is_empty() {
        return report;
    }
    let processes = (env.scan)();
    let mut renamed = Vec::new();
    for candidate in found {
        if processes.uses(&[&candidate.path]) {
            skip(&mut report, &candidate.path, "a running process uses it");
            continue;
        }
        if dry_run {
            if !candidate.leftover {
                report.targets_removed += 1;
                report.bytes_freed = report.bytes_freed.saturating_add(candidate.bytes);
            }
            continue;
        }
        let moved = if candidate.leftover {
            claim_leftover(candidate.path, candidate.bytes)
        } else {
            move_aside(candidate.path, candidate.bytes, now, threshold, env)
        };
        match moved {
            Ok(aside) => renamed.push(aside),
            Err((path, reason)) => skip(&mut report, &path, &reason),
        }
    }
    delete_aside(renamed, env, &mut report);
    report
}

/// Newest mtime among `target/` and two levels below it. A directory's own
/// mtime moves only when a direct child is added or removed, so an incremental
/// build under `target/debug/...` leaves `target/` looking old (#1911). The
/// profile dirs and their `deps/`, `.fingerprint/` and `build/` children do
/// change on every build that produces output.
pub(crate) fn newest_build_mtime(target: &Path) -> Option<SystemTime> {
    let mut newest = fs::metadata(target).ok()?.modified().ok()?;
    let mut consider = |path: &Path| {
        if let Ok(mtime) = fs::symlink_metadata(path).and_then(|meta| meta.modified()) {
            newest = newest.max(mtime);
        }
    };
    for child in fs::read_dir(target).into_iter().flatten().flatten() {
        let path = child.path();
        consider(&path);
        if child.file_type().is_ok_and(|kind| kind.is_dir()) {
            for grandchild in fs::read_dir(&path).into_iter().flatten().flatten() {
                consider(&grandchild.path());
            }
        }
    }
    Some(newest)
}

#[cfg(test)]
pub(crate) fn dir_size(path: &Path) -> u64 {
    let mut budget = usize::MAX;
    dir_size_bounded(path, &mut budget)
}

/// Size of the tree at `path`, stopping (undercounting) after `budget` entries.
pub(crate) fn dir_size_bounded(path: &Path, budget: &mut usize) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            total = total.saturating_add(dir_size_bounded(&entry.path(), budget));
        } else {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::platform::fs::TemporaryDirectory;
    use std::fs::File;
    use std::io::Write;
    use std::time::Duration as StdDuration;

    #[test]
    fn recent_build_output_below_target_keeps_it_fresh() {
        let tmp = TemporaryDirectory::new().unwrap();
        let target = make_crate_with_target(tmp.path(), "c");
        let now = SystemTime::now() + StdDuration::from_secs(4 * 24 * 60 * 60);
        let debug = target.join("debug");
        fs::create_dir_all(&debug).unwrap();
        File::create(debug.join("foo")).unwrap();
        let recent = filetime::FileTime::from_system_time(now - StdDuration::from_secs(3600));
        filetime::set_file_mtime(debug.join("foo"), recent).unwrap();

        let report = sweep_roots_at(
            &[tmp.path().to_path_buf()],
            now,
            StdDuration::from_secs(3 * 24 * 60 * 60),
            false,
        );

        assert_eq!(report.targets_removed, 0);
        assert!(target.exists());
    }

    /// Build `<root>/<crate_name>/{Cargo.toml, target/payload.o}` and return
    /// the target dir path.
    fn make_crate_with_target(root: &Path, crate_name: &str) -> PathBuf {
        let crate_dir = root.join(crate_name);
        fs::create_dir_all(&crate_dir).unwrap();
        File::create(crate_dir.join("Cargo.toml"))
            .unwrap()
            .write_all(b"[package]\nname = \"x\"\n")
            .unwrap();
        let target = crate_dir.join("target");
        fs::create_dir_all(&target).unwrap();
        File::create(target.join("payload.o"))
            .unwrap()
            .write_all(b"0123456789")
            .unwrap();
        target
    }

    #[test]
    fn find_discovers_target_next_to_cargo_toml() {
        let tmp = TemporaryDirectory::new().unwrap();
        let target = make_crate_with_target(tmp.path(), "mycrate");
        let found = find_target_dirs(tmp.path());
        assert_eq!(found, vec![target]);
    }

    #[test]
    fn find_ignores_target_without_sibling_cargo_toml() {
        let tmp = TemporaryDirectory::new().unwrap();
        // A bare `target/` with no Cargo.toml sibling must not match.
        fs::create_dir_all(tmp.path().join("weird").join("target")).unwrap();
        let found = find_target_dirs(tmp.path());
        assert!(found.is_empty());
    }

    #[test]
    fn find_does_not_descend_into_skip_dirs() {
        let tmp = TemporaryDirectory::new().unwrap();
        // A target buried under node_modules should be skipped entirely.
        let nm = tmp.path().join("node_modules").join("pkg");
        fs::create_dir_all(&nm).unwrap();
        File::create(nm.join("Cargo.toml")).unwrap();
        fs::create_dir_all(nm.join("target")).unwrap();
        let found = find_target_dirs(tmp.path());
        assert!(found.is_empty());
    }

    #[test]
    fn sweep_no_roots_is_empty() {
        let report = sweep_roots_at(&[], SystemTime::now(), Duration::from_secs(1), false);
        assert_eq!(report, SweepReport::default());
    }

    #[test]
    fn sweep_leaves_fresh_targets() {
        let tmp = TemporaryDirectory::new().unwrap();
        let target = make_crate_with_target(tmp.path(), "c");
        let report = sweep_roots_at(
            &[tmp.path().to_path_buf()],
            SystemTime::now(),
            Duration::from_secs(3 * 24 * 60 * 60),
            false,
        );
        assert_eq!(report.targets_removed, 0);
        assert!(target.exists());
    }

    #[test]
    fn sweep_removes_stale_targets_and_counts_bytes() {
        let tmp = TemporaryDirectory::new().unwrap();
        let target = make_crate_with_target(tmp.path(), "c");
        let future_now = SystemTime::now() + StdDuration::from_secs(15 * 24 * 60 * 60);
        let report = sweep_roots_at(
            &[tmp.path().to_path_buf()],
            future_now,
            Duration::from_secs(3 * 24 * 60 * 60),
            false,
        );
        assert_eq!(report.targets_removed, 1);
        assert!(report.bytes_freed >= 10, "should count the 10-byte payload");
        assert!(!target.exists());
    }

    #[test]
    fn sweep_dry_run_does_not_delete() {
        let tmp = TemporaryDirectory::new().unwrap();
        let target = make_crate_with_target(tmp.path(), "c");
        let future_now = SystemTime::now() + StdDuration::from_secs(15 * 24 * 60 * 60);
        let report = sweep_roots_at(
            &[tmp.path().to_path_buf()],
            future_now,
            Duration::from_secs(3 * 24 * 60 * 60),
            true,
        );
        assert_eq!(report.targets_removed, 1);
        assert!(target.exists(), "dry run must not delete");
    }

    #[test]
    fn default_stale_days_is_14() {
        assert_eq!(DEFAULT_STALE_DAYS, 3);
    }

    /// Run a stale-target sweep with `user` arriving between the age check
    /// and the deletion.
    fn sweep_with_late_user(root: &Path, user: &dyn Fn(&Path)) -> SweepReport {
        sweep_roots_with(
            &[root.to_path_buf()],
            SystemTime::now() + StdDuration::from_secs(15 * 24 * 60 * 60),
            Duration::from_secs(3 * 24 * 60 * 60),
            false,
            &SweepEnv {
                hook: &|window, target| {
                    if window == Window::AgeChecked {
                        user(target);
                    }
                },
                ..SweepEnv::HOST
            },
        )
    }

    /// #3494: a build that takes Cargo's lock after the age check keeps its
    /// target. Every lock name Cargo uses is covered.
    #[test]
    fn a_build_that_locks_after_the_age_check_keeps_its_target() {
        use crate::file_lock::FileExt;
        for (dir, name) in [
            ("debug", ".cargo-lock"),
            ("debug", ".cargo-build-lock"),
            ("x86_64-unknown-linux-gnu/release", ".cargo-artifact-lock"),
        ] {
            let tmp = TemporaryDirectory::new().unwrap();
            let target = make_crate_with_target(tmp.path(), "c");
            fs::create_dir_all(target.join(dir)).unwrap();
            let lock_path = target.join(dir).join(name);
            File::create(&lock_path).unwrap();
            let held = std::cell::RefCell::new(None);

            let report = sweep_with_late_user(tmp.path(), &|_| {
                let lock = fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&lock_path)
                    .unwrap();
                assert!(lock.try_lock_exclusive().unwrap());
                *held.borrow_mut() = Some(lock);
            });

            assert!(
                target.join("payload.o").exists(),
                "{dir}/{name}: {report:?}"
            );
            assert_eq!(report.targets_removed, 0, "{dir}/{name}");
            assert_eq!(report.skipped, 1, "{dir}/{name}");
        }
    }

    /// #3494: a build that already finished (lock released) after the age
    /// check left fresh output, which is re-checked under the lock.
    #[test]
    fn output_written_after_the_age_check_keeps_the_target() {
        let tmp = TemporaryDirectory::new().unwrap();
        let target = make_crate_with_target(tmp.path(), "c");
        let later = SystemTime::now() + StdDuration::from_secs(15 * 24 * 60 * 60);

        let report = sweep_with_late_user(tmp.path(), &|target| {
            let fresh = target.join("fresh.o");
            File::create(&fresh).unwrap();
            filetime::set_file_mtime(&fresh, filetime::FileTime::from_system_time(later)).unwrap();
        });

        assert!(target.join("fresh.o").exists(), "{report:?}");
        assert_eq!(report.targets_removed, 0);
    }

    /// #3494: a profile directory locked after the locks were scanned is
    /// found again in the renamed copy, which is then put back.
    #[test]
    fn a_new_profile_locked_before_the_rename_restores_the_target() {
        use crate::file_lock::FileExt;
        let tmp = TemporaryDirectory::new().unwrap();
        let target = make_crate_with_target(tmp.path(), "c");
        let later = SystemTime::now() + StdDuration::from_secs(15 * 24 * 60 * 60);
        let held = std::cell::RefCell::new(None);

        let report = sweep_roots_with(
            &[tmp.path().to_path_buf()],
            later,
            Duration::from_secs(3 * 24 * 60 * 60),
            false,
            &SweepEnv {
                hook: &|window, target| {
                    if window != Window::Locked {
                        return;
                    }
                    fs::create_dir_all(target.join("release")).unwrap();
                    let lock = File::create(target.join("release/.cargo-lock")).unwrap();
                    assert!(lock.try_lock_exclusive().unwrap());
                    *held.borrow_mut() = Some(lock);
                },
                ..SweepEnv::HOST
            },
        );

        assert!(target.join("payload.o").exists(), "{report:?}");
        assert_eq!(report.targets_removed, 0);
    }

    #[test]
    fn a_leftover_from_an_interrupted_sweep_is_removed() {
        let tmp = TemporaryDirectory::new().unwrap();
        let target = make_crate_with_target(tmp.path(), "c");
        let leftover = target.with_file_name(format!("{ASIDE_PREFIX}1-1"));
        fs::rename(&target, &leftover).unwrap();

        sweep_later(tmp.path());

        assert!(!leftover.exists());
    }

    fn sweep_later(root: &Path) -> SweepReport {
        sweep_roots_at(
            &[root.to_path_buf()],
            SystemTime::now() + StdDuration::from_secs(15 * 24 * 60 * 60),
            Duration::from_secs(3 * 24 * 60 * 60),
            false,
        )
    }

    /// Cargo build directories nest: clippy and dylint keep their own.
    const DEEP_PROFILES: [&str; 3] = [
        "lint-targets/docs/debug",
        "miri/x86_64-unknown-linux-gnu/debug",
        "dylint/target/nightly-x86_64-unknown-linux-gnu/debug",
    ];

    /// #3494 A1: a lock held at any depth spares the tree.
    #[test]
    fn a_running_build_in_a_nested_target_keeps_the_tree() {
        use crate::file_lock::FileExt;
        for profile in DEEP_PROFILES {
            let tmp = TemporaryDirectory::new().unwrap();
            let target = make_crate_with_target(tmp.path(), "c");
            fs::create_dir_all(target.join(profile)).unwrap();
            let lock = File::create(target.join(profile).join(".cargo-lock")).unwrap();
            assert!(lock.try_lock_exclusive().unwrap());

            let report = sweep_later(tmp.path());

            assert!(target.join("payload.o").exists(), "{profile}: {report:?}");
        }
    }

    /// #3494 A1: fresh output at any depth keeps the tree.
    #[test]
    fn fresh_output_in_a_nested_target_keeps_the_tree() {
        for profile in DEEP_PROFILES {
            let tmp = TemporaryDirectory::new().unwrap();
            let target = make_crate_with_target(tmp.path(), "c");
            let output = target.join(profile).join("deps/x.o");
            fs::create_dir_all(output.parent().unwrap()).unwrap();
            File::create(&output).unwrap();
            let later = SystemTime::now() + StdDuration::from_secs(15 * 24 * 60 * 60);
            filetime::set_file_mtime(&output, filetime::FileTime::from_system_time(later)).unwrap();

            let report = sweep_later(tmp.path());

            assert!(output.exists(), "{profile}: {report:?}");
        }
    }

    /// #3494 A1: a directory that cannot be read may hold a lock.
    #[test]
    fn an_unreadable_directory_keeps_the_tree() {
        if !crate::platform::host::UNIX {
            return;
        }
        let tmp = TemporaryDirectory::new().unwrap();
        let target = make_crate_with_target(tmp.path(), "c");
        let closed = target.join("a/b/c");
        fs::create_dir_all(&closed).unwrap();
        crate::platform::gc_test_fs::set_mode(&closed, 0o000).unwrap();
        // Root reads it anyway, and then there is nothing to test.
        let readable = fs::read_dir(&closed).is_ok();

        let report = sweep_later(tmp.path());

        let _ = crate::platform::gc_test_fs::set_mode(&closed, 0o755);
        assert!(readable || target.join("payload.o").exists(), "{report:?}");
    }

    /// #3494 A3: a program running from `target/` keeps it.
    #[test]
    fn a_program_running_from_target_keeps_it() {
        if !crate::platform::host::UNIX {
            return;
        }
        let tmp = TemporaryDirectory::new().unwrap();
        let target = make_crate_with_target(tmp.path(), "c");
        let program = target.join("debug/app");
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        crate::platform::gc_test_fs::symlink(Path::new("/bin/sh"), program.clone()).unwrap();
        let child = crate::subprocess::ManagedSubprocess::start_inheriting_env(
            vec![
                program.to_string_lossy().into_owned(),
                "-c".to_string(),
                "while :; do :; done".to_string(),
            ],
            None,
            true,
            None,
        )
        .unwrap();

        let report = sweep_later(tmp.path());

        let _ = child.kill();
        assert!(target.join("payload.o").exists(), "{report:?}");
    }

    /// #3494 A8: a renamed-aside copy is collected by age, not at once.
    #[test]
    fn a_fresh_leftover_is_kept_until_it_is_old() {
        let tmp = TemporaryDirectory::new().unwrap();
        let target = make_crate_with_target(tmp.path(), "c");
        let leftover = target.with_file_name(format!("{ASIDE_PREFIX}1-1"));
        fs::create_dir_all(&leftover).unwrap();
        fs::rename(&target, leftover.join("target")).unwrap();

        sweep_roots_at(
            &[tmp.path().to_path_buf()],
            SystemTime::now(),
            Duration::from_secs(3 * 24 * 60 * 60),
            false,
        );

        assert!(leftover.join("target/payload.o").exists());
    }

    /// Windows refuses to rename a tree while a file in it is open.
    fn windows_rename(from: &Path, to: &Path) -> io::Result<()> {
        use crate::file_lock::FileExt;
        for path in scan_tree(from, SCAN_BUDGET)?.locks {
            let probe = fs::OpenOptions::new().read(true).write(true).open(path)?;
            if !probe.try_lock_exclusive()? {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        fs::rename(from, to)
    }

    /// #3494 A2: the locks are released before a tree is put back, both when
    /// the second check finds fresh output and when a process turns up.
    #[test]
    fn a_tree_is_put_back_where_open_files_block_renaming() {
        use crate::gc::process_use::snapshot_of;
        for late_process in [false, true] {
            let tmp = TemporaryDirectory::new().unwrap();
            let target = make_crate_with_target(tmp.path(), "c");
            fs::create_dir_all(target.join("debug")).unwrap();
            File::create(target.join("debug/.cargo-lock")).unwrap();
            let later = SystemTime::now() + StdDuration::from_secs(15 * 24 * 60 * 60);
            let scans = std::cell::Cell::new(0);

            let report = sweep_roots_with(
                &[tmp.path().to_path_buf()],
                later,
                Duration::from_secs(3 * 24 * 60 * 60),
                false,
                &SweepEnv {
                    hook: &|window, target| {
                        if window == Window::Locked && !late_process {
                            let fresh = target.join("fresh.o");
                            File::create(&fresh).unwrap();
                            let at = filetime::FileTime::from_system_time(later);
                            filetime::set_file_mtime(&fresh, at).unwrap();
                        }
                    },
                    scan: &|| {
                        scans.set(scans.get() + 1);
                        if scans.get() == 1 {
                            snapshot_of(&[])
                        } else {
                            snapshot_of(&[("app", &target)])
                        }
                    },
                    rename: &windows_rename,
                    open_files_block_rename: true,
                    ..SweepEnv::HOST
                },
            );

            assert!(
                target.join("payload.o").exists(),
                "late_process={late_process}: {report:?}"
            );
            assert_eq!(report.targets_removed, 0);
        }
    }

    /// #3494 A8: a copy that cannot be put back is ignored by git and kept
    /// while it is being written to.
    #[test]
    fn a_copy_that_cannot_be_put_back_is_ignored_by_git() {
        let tmp = TemporaryDirectory::new().unwrap();
        let target = make_crate_with_target(tmp.path(), "c");
        let scans = std::cell::Cell::new(0);
        use crate::gc::process_use::snapshot_of;

        sweep_roots_with(
            &[tmp.path().to_path_buf()],
            SystemTime::now() + StdDuration::from_secs(15 * 24 * 60 * 60),
            Duration::from_secs(3 * 24 * 60 * 60),
            false,
            &SweepEnv {
                scan: &|| {
                    scans.set(scans.get() + 1);
                    if scans.get() == 1 {
                        return snapshot_of(&[]);
                    }
                    // A build made a new target/ meanwhile.
                    fs::create_dir_all(target.join("new")).unwrap();
                    snapshot_of(&[("app", &target)])
                },
                ..SweepEnv::HOST
            },
        );

        let container = walk_root(tmp.path()).1.pop().expect("the copy is kept");
        assert_eq!(
            fs::read_to_string(container.join(".gitignore")).unwrap(),
            "*\n"
        );
        assert!(container.join("target/payload.o").exists());
    }

    /// #3494 A9: one process list to choose, one to re-check, however many
    /// trees are swept; none when nothing is stale.
    #[test]
    fn a_sweep_reads_the_process_list_twice_at_most() {
        let tmp = TemporaryDirectory::new().unwrap();
        for name in ["a", "b", "c"] {
            make_crate_with_target(tmp.path(), name);
        }
        let scans = std::cell::Cell::new(0);
        let env = SweepEnv {
            scan: &|| {
                scans.set(scans.get() + 1);
                crate::gc::process_use::snapshot_of(&[])
            },
            ..SweepEnv::HOST
        };
        let run = |now| {
            sweep_roots_with(
                &[tmp.path().to_path_buf()],
                now,
                Duration::from_secs(3 * 24 * 60 * 60),
                false,
                &env,
            )
        };

        run(SystemTime::now());
        assert_eq!(scans.get(), 0);
        let report = run(SystemTime::now() + StdDuration::from_secs(15 * 24 * 60 * 60));
        assert_eq!(report.targets_removed, 3);
        assert_eq!(scans.get(), 2);
    }

    /// #3494 A1: the walk is bounded and never follows a symlink.
    #[test]
    fn the_tree_walk_is_bounded_and_stays_inside() {
        let tmp = TemporaryDirectory::new().unwrap();
        let target = make_crate_with_target(tmp.path(), "c");
        assert!(scan_tree(&target, 0).is_err());
        if !crate::platform::host::UNIX {
            return;
        }
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        File::create(outside.join(".cargo-lock")).unwrap();
        crate::platform::gc_test_fs::symlink(&outside, target.join("link")).unwrap();
        assert!(scan_tree(&target, 100).unwrap().locks.is_empty());
    }

    /// #3494: a tree with a mount inside is spared, both when it is chosen and
    /// when the mount appears before the delete.
    #[test]
    fn a_target_with_a_mount_inside_is_spared() {
        for appears_later in [false, true] {
            let tmp = TemporaryDirectory::new().unwrap();
            let target = make_crate_with_target(tmp.path(), "c");
            let asked = std::cell::Cell::new(0);

            let report = sweep_roots_with(
                &[tmp.path().to_path_buf()],
                SystemTime::now() + StdDuration::from_secs(15 * 24 * 60 * 60),
                Duration::from_secs(3 * 24 * 60 * 60),
                false,
                &SweepEnv {
                    nested_mount: &|_| {
                        asked.set(asked.get() + 1);
                        Ok(!appears_later || asked.get() > 1)
                    },
                    ..SweepEnv::HOST
                },
            );

            assert!(target.join("payload.o").exists(), "{report:?}");
            assert_eq!(report.targets_removed, 0);
            assert_eq!(report.skipped, 1);
        }
    }

    // ---- #893 defense-in-depth guard ----

    #[test]
    fn guard_accepts_a_qualified_target_dir() {
        let tmp = TemporaryDirectory::new().unwrap();
        let target = make_crate_with_target(tmp.path(), "c");
        ensure_removable_build_output(&target).unwrap();
    }

    #[test]
    fn guard_refuses_a_directory_not_named_target() {
        let tmp = TemporaryDirectory::new().unwrap();
        // A live repo root: named like a repo, has a Cargo.toml. Exactly the
        // shape #893 reported vanishing — the guard must refuse it even if a
        // future discovery-walk regression ever hands it to the sweeper.
        let repo = tmp.path().join("text2infographic");
        fs::create_dir_all(&repo).unwrap();
        File::create(repo.join("Cargo.toml")).unwrap();
        let err = ensure_removable_build_output(&repo).unwrap_err();
        assert!(err.contains("not `target`"), "{err}");
    }

    #[test]
    fn guard_refuses_target_without_sibling_cargo_toml() {
        let tmp = TemporaryDirectory::new().unwrap();
        let bare = tmp.path().join("weird").join("target");
        fs::create_dir_all(&bare).unwrap();
        let err = ensure_removable_build_output(&bare).unwrap_err();
        assert!(err.contains("Cargo.toml"), "{err}");
    }

    /// End-to-end: a real sweep writes exactly one pre-deletion JSONL line
    /// naming site, path, and rule into the injected state dir (#893).
    /// Tolerates unrelated concurrent deletions landing in the same file by
    /// matching our line rather than asserting an exact count.
    #[test]
    fn sweep_writes_pre_deletion_audit_line() {
        use crate::gc::delete_audit::{StateDirGuard, AUDIT_LOG_FILE};

        let tmp = TemporaryDirectory::new().unwrap();
        let state = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let _guard = StateDirGuard::set(state.path());
        let target = make_crate_with_target(tmp.path(), "c");
        let future_now = SystemTime::now() + StdDuration::from_secs(15 * 24 * 60 * 60);
        let report = sweep_roots_at(
            &[tmp.path().to_path_buf()],
            future_now,
            Duration::from_secs(3 * 24 * 60 * 60),
            false,
        );
        assert_eq!(report.targets_removed, 1);
        assert!(!target.exists(), "the stale target was actually removed");
        let body = fs::read_to_string(state.path().join(AUDIT_LOG_FILE)).unwrap();
        let ours = body
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|v| v["site"] == "gc.target-sweep")
            .expect("a gc.target-sweep line must exist");
        assert_eq!(ours["rule"], "target-sweep stale>3d");
        assert!(
            ours["path"].as_str().unwrap().ends_with("target"),
            "audit line names the exact path: {:?}",
            ours["path"]
        );
    }
}
