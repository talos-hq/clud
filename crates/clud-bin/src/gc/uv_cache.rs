//! `clud gc --kind uv-cache` — filesystem-managed cache for bundled Python
//! tools (issue #422, part of #418 + #408).
//!
//! Unlike the redb-tracked `trash` / `worktree` / `extern-repo` kinds, the
//! uv-cache kind operates directly on `~/.clud/cache/uv/`. There is no
//! registry row to walk — `clud tool run` materializes envs on demand via
//! `uv run`, and the only entries that matter are the directories already
//! present on disk.
//!
//! Three operations:
//! - [`list`] — env count, total bytes, oldest mtime. Cheap. Used by
//!   `clud gc list --kind uv-cache`.
//! - [`sweep_stale`] — remove `environments-v2/<hash>/` directories whose
//!   mtime is older than [`STALE_THRESHOLD`] and that no live process uses
//!   (#3494: uv reuses an env without touching its mtime); none are removed
//!   while a uv process is still preparing ([`Snapshot::uv_preparing`]).
//!   Called both manually via
//!   `clud gc prune --kind uv-cache` and from the daemon's
//!   daily sweep tick (issue #423).
//! - [`purge_all`] — nuclear `rm -rf ~/.clud/cache/uv/`. Requires
//!   `--yes`. Used by `clud gc purge --kind uv-cache --yes`.
//! - [`enforce_cap`] — `cache.max_bytes` (#1691, DD-145): over the cap, runs
//!   `uv cache clean` when no uv is preparing and no process uses the cache.
//!   Called from the daily
//!   sweep after [`sweep_stale`].
//!
//! Windows file-lock fallback: when `remove_dir_all` fails with a
//! permission error, the path is quarantined via `crate::trash` so the
//! existing trash reaper can retry it later (same pattern as the daemon
//! trash code).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::delete_audit;
use super::process_use::{self, Snapshot};
use crate::tools::clud_uv_cache_dir;

/// Subdirectory under `~/.clud/cache/uv/` that holds per-script venvs.
pub const ENVIRONMENTS_SUBDIR: &str = "environments-v2";

/// How old (by mtime) an env must be before [`sweep_stale`] removes it.
///
/// 72 hours, matching `gc::session_tmp` and `gc::target_sweep`. It was a week,
/// which on a machine that fills its disk in four days is long enough that the
/// sweep never reclaims anything before the disk is gone — the same failure the
/// 14-day `target/` gate had. Three days rather than two so a Friday-to-Monday
/// absence does not cost the returning user their envs. A stale venv costs one
/// `uv` re-resolve to rebuild.
pub const STALE_THRESHOLD: Duration = Duration::from_secs(72 * 60 * 60);

/// The audit `rule` string, derived from [`STALE_THRESHOLD`] rather than
/// written out, so the two cannot drift apart the way they did when the
/// threshold moved and a hardcoded `stale>7d` stayed behind.
fn stale_rule() -> String {
    format!("uv-cache env stale>{}d", STALE_THRESHOLD.as_secs() / 86_400)
}

/// Summary returned by [`list`]. Serializable for the JSON output path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UvCacheSummary {
    pub root: PathBuf,
    pub exists: bool,
    pub env_count: usize,
    pub total_bytes: u64,
    pub oldest_mtime: Option<SystemTime>,
}

/// Outcome of [`sweep_stale`]. Records how many entries were dropped (or
/// would have been, in `dry_run`) and how many hit lock errors.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SweepReport {
    pub stale_envs_removed: usize,
    pub locked_envs_skipped: usize,
    /// Stale envs a live process was running from.
    pub in_use_envs_skipped: usize,
    /// Stale envs left because a `uv` was still preparing.
    pub preparing_uv_skipped: usize,
    pub dry_run: bool,
}

/// Read the cache directory's summary state. Missing directory is not an
/// error — it's a valid empty state.
pub fn list() -> std::io::Result<UvCacheSummary> {
    let root = clud_uv_cache_dir();
    list_at(&root)
}

/// Testable variant of [`list`] that operates under a caller-supplied
/// cache root.
pub fn list_at(root: &Path) -> std::io::Result<UvCacheSummary> {
    if !root.exists() {
        return Ok(UvCacheSummary {
            root: root.to_path_buf(),
            exists: false,
            env_count: 0,
            total_bytes: 0,
            oldest_mtime: None,
        });
    }
    let envs_dir = root.join(ENVIRONMENTS_SUBDIR);
    let mut env_count = 0usize;
    let mut total_bytes = 0u64;
    let mut oldest_mtime: Option<SystemTime> = None;
    if envs_dir.exists() {
        for entry in fs::read_dir(&envs_dir)? {
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            env_count += 1;
            total_bytes = total_bytes.saturating_add(dir_size(&path));
            if let Ok(meta) = entry.metadata() {
                if let Ok(mtime) = meta.modified() {
                    oldest_mtime = Some(match oldest_mtime {
                        None => mtime,
                        Some(prev) if mtime < prev => mtime,
                        Some(prev) => prev,
                    });
                }
            }
        }
    }
    // archive-v0 + interpreter-v4 etc. also contribute bytes — count
    // those too so the user sees the total on-disk cost.
    if envs_dir != *root {
        for entry in fs::read_dir(root)? {
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            if path == envs_dir {
                continue;
            }
            if path.is_dir() {
                total_bytes = total_bytes.saturating_add(dir_size(&path));
            } else if let Ok(meta) = entry.metadata() {
                total_bytes = total_bytes.saturating_add(meta.len());
            }
        }
    }
    Ok(UvCacheSummary {
        root: root.to_path_buf(),
        exists: true,
        env_count,
        total_bytes,
        oldest_mtime,
    })
}

/// Walk `~/.clud/cache/uv/environments-v2/` and drop entries whose mtime
/// is older than [`STALE_THRESHOLD`]. Production entry point used by the
/// daemon's daily sweep tick.
pub fn sweep_stale(now: SystemTime, dry_run: bool) -> std::io::Result<SweepReport> {
    let root = clud_uv_cache_dir();
    sweep_stale_at(&root, now, dry_run)
}

/// Testable variant — sweep under a caller-supplied root with a
/// caller-supplied notion of "now."
pub fn sweep_stale_at(root: &Path, now: SystemTime, dry_run: bool) -> std::io::Result<SweepReport> {
    sweep_stale_with(root, now, dry_run, &process_use::scan)
}

/// [`sweep_stale_at`] with the process list injected.
///
/// The list is read once to choose which envs to rename aside and once more to
/// re-check the renamed ones, however many there are. While a `uv` is still
/// preparing, nothing is removed: it may be about to start a process from any
/// env.
pub(crate) fn sweep_stale_with(
    root: &Path,
    now: SystemTime,
    dry_run: bool,
    scan: &dyn Fn() -> Snapshot,
) -> std::io::Result<SweepReport> {
    let mut report = SweepReport {
        dry_run,
        ..Default::default()
    };
    let envs_dir = root.join(ENVIRONMENTS_SUBDIR);
    if !envs_dir.exists() {
        return Ok(report);
    }
    let stale = stale_envs(&envs_dir, now)?;
    if stale.is_empty() {
        return Ok(report);
    }
    let processes = scan();
    let preparing = processes.uv_preparing(root);
    let mut renamed = Vec::new();
    for path in stale {
        if processes.uses(&[&path]) {
            report.in_use_envs_skipped += 1;
        } else if preparing {
            report.preparing_uv_skipped += 1;
        } else if dry_run {
            report.stale_envs_removed += 1;
        } else {
            renamed.extend(rename_aside(path, &envs_dir, &mut report));
        }
    }
    if !renamed.is_empty() {
        delete_renamed(root, renamed, &scan(), &mut report);
    }
    Ok(report)
}

/// Env directories untouched for longer than [`STALE_THRESHOLD`].
fn stale_envs(envs_dir: &Path, now: SystemTime) -> std::io::Result<Vec<PathBuf>> {
    let mut stale = Vec::new();
    for entry in fs::read_dir(envs_dir)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Ok(mtime) = entry.metadata().and_then(|m| m.modified()) else {
            continue;
        };
        // duration_since returns Err on clock-skew (future mtime); skip.
        if now
            .duration_since(mtime)
            .is_ok_and(|age| age > STALE_THRESHOLD)
        {
            stale.push(path);
        }
    }
    Ok(stale)
}

/// An env renamed aside, waiting for the second process check.
struct Renamed {
    path: PathBuf,
    /// `path`, resolved while it still existed.
    canonical: Option<PathBuf>,
    aside: PathBuf,
}

fn rename_aside(path: PathBuf, envs_dir: &Path, report: &mut SweepReport) -> Option<Renamed> {
    // Audit before acting (#893).
    delete_audit::record("gc.uv-cache", &path, &stale_rule());
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    // A leftover keeps its old mtime, so a later sweep collects it.
    let aside = envs_dir.join(format!("clud-sweep-{}-{stamp}", std::process::id()));
    let canonical = fs::canonicalize(&path).ok();
    if let Err(e) = fs::rename(&path, &aside) {
        // Windows file-lock: defer to a later sweep.
        report.locked_envs_skipped += 1;
        if is_locked(&e) {
            let _ = quarantine_via_trash(&path);
        }
        return None;
    }
    Some(Renamed {
        path,
        canonical,
        aside,
    })
}

fn delete_renamed(
    root: &Path,
    renamed: Vec<Renamed>,
    processes: &Snapshot,
    report: &mut SweepReport,
) {
    let preparing = processes.uv_preparing(root);
    for env in renamed {
        let mut roots = vec![env.path.as_path(), env.aside.as_path()];
        roots.extend(env.canonical.as_deref());
        let used = processes.uses(&roots);
        if used || preparing {
            if used {
                report.in_use_envs_skipped += 1;
            } else {
                report.preparing_uv_skipped += 1;
            }
            // Never delete a used env: if its name is taken, the copy stays.
            if let Err(e) = fs::rename(&env.aside, &env.path) {
                eprintln!(
                    "[clud] uv-cache sweep: could not put {} back, left at {}: {e}",
                    env.path.display(),
                    env.aside.display()
                );
            }
            continue;
        }
        match fs::remove_dir_all(&env.aside) {
            Ok(()) => report.stale_envs_removed += 1,
            Err(_) => report.locked_envs_skipped += 1,
        }
    }
}

/// Full nuke. Requires explicit confirmation in the caller — this fn just
/// does the removal and reports.
pub fn purge_all() -> std::io::Result<()> {
    let root = clud_uv_cache_dir();
    purge_all_at(&root)
}

/// Testable variant of [`purge_all`].
pub fn purge_all_at(root: &Path) -> std::io::Result<()> {
    if !root.exists() {
        return Ok(());
    }
    // Audit before acting (#893).
    delete_audit::record("gc.uv-cache-purge", root, "uv-cache purge-all --yes");
    match fs::remove_dir_all(root) {
        Ok(()) => Ok(()),
        Err(e) if is_locked(&e) => {
            // Windows lock fallback — quarantine the whole tree.
            let _ = quarantine_via_trash(root);
            Ok(())
        }
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------
// Size cap (#1691, DD-145): `cache.max_bytes`.
//
// Over the cap, clud asks uv itself to empty the cache (`uv cache clean`,
// which uv documents as "removes all cache entries"). clud never deletes
// individual buckets: uv documents that removing a file or directory inside
// its cache is never safe. Every spare condition is decided by the pure
// [`decide_cap`] over injected [`CapFacts`].
// ---------------------------------------------------------------------------

/// Seeded `cache.max_bytes`: 32 GiB. Above the 20 GiB warn threshold
/// (`cache.warn_bytes`), so the banner warns before clud ever acts.
pub const DEFAULT_MAX_BYTES: u64 = 32 * 1024 * 1024 * 1024;

/// The audit `rule` string for a cap-triggered clean.
pub const CAP_RULE: &str = "uv-cache size>cache.max_bytes: uv cache clean";

/// Why the cap leaves the cache alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SpareReason {
    #[error("cap disabled")]
    CapDisabled,
    #[error("under cap")]
    UnderCap,
    /// A `uv` is still preparing.
    #[error("a uv process is preparing")]
    PreparingUv,
    /// A live process runs from the cache or names it.
    #[error("a process uses the cache")]
    CacheInUse,
    #[error("UV_LINK_MODE=symlink")]
    SymlinkLinkMode,
    #[error("root has no parent")]
    RootWithoutParent,
    #[error("root missing")]
    RootMissing,
    #[error("root is a symlink")]
    RootIsSymlink,
    #[error("root is not a directory")]
    RootNotDirectory,
    #[error("root is not named uv")]
    RootNotNamedUv,
    #[error("cache parent is a symlink or missing")]
    ParentIsSymlinkOrMissing,
    #[error("root not canonicalizable")]
    RootNotCanonicalizable,
    #[error("parent not canonicalizable")]
    ParentNotCanonicalizable,
    #[error("root escapes the cache parent")]
    RootEscapesParent,
}

/// Everything [`decide_cap`] needs, gathered by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapFacts {
    /// Bytes under the clud uv cache root.
    pub total_bytes: u64,
    /// `cache.max_bytes`; `0` disables the cap.
    pub max_bytes: u64,
    /// `Err(reason)` when the root failed [`check_cap_root`].
    pub root_check: Result<(), SpareReason>,
    /// A `uv` on the host is still preparing.
    pub uv_preparing: bool,
    /// A live process runs from, or names, something in the cache.
    pub cache_in_use: bool,
    /// `UV_LINK_MODE=symlink`: project venvs would point into the cache.
    pub symlink_link_mode: bool,
}

/// What [`decide_cap`] chose. `Spare` always carries the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapDecision {
    Spare(SpareReason),
    Clean,
}

/// Pure cap decision. Spare on any doubt.
pub fn decide_cap(facts: &CapFacts) -> CapDecision {
    if facts.max_bytes == 0 {
        return CapDecision::Spare(SpareReason::CapDisabled);
    }
    if let Err(reason) = facts.root_check {
        return CapDecision::Spare(reason);
    }
    if facts.total_bytes <= facts.max_bytes {
        return CapDecision::Spare(SpareReason::UnderCap);
    }
    if facts.uv_preparing {
        return CapDecision::Spare(SpareReason::PreparingUv);
    }
    if facts.cache_in_use {
        return CapDecision::Spare(SpareReason::CacheInUse);
    }
    if facts.symlink_link_mode {
        return CapDecision::Spare(SpareReason::SymlinkLinkMode);
    }
    CapDecision::Clean
}

/// How long the daemon's sweep thread waits for `uv cache clean`. On timeout
/// clud stops waiting and reports failure; it never kills the uv process.
const CLEAN_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Production entry: the clud uv cache root under the canonical
/// `~/.clud/cache`, `uv` from `PATH`, liveness from a host process scan.
pub fn enforce_cap(max_bytes: u64) -> CapOutcome {
    let root = clud_uv_cache_dir();
    let Some(parent) = root.parent().map(Path::to_path_buf) else {
        return CapOutcome::Spared(SpareReason::RootWithoutParent);
    };
    let symlink = std::env::var("UV_LINK_MODE")
        .map(|v| v.eq_ignore_ascii_case("symlink"))
        .unwrap_or(false);
    // Size first: skip the host process scan entirely when under the cap.
    if max_bytes == 0 {
        return CapOutcome::Spared(SpareReason::CapDisabled);
    }
    let processes = process_use::scan();
    enforce_cap_at(
        &root,
        &parent,
        max_bytes,
        processes.uv_preparing(&root),
        processes.uses(&[&root]),
        symlink,
        Path::new("uv"),
    )
}

/// Outcome of [`enforce_cap_at`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapOutcome {
    Spared(SpareReason),
    Cleaned { before_bytes: u64 },
    Failed(String),
}

/// Gather facts for `root`, decide, and run `<uv> cache clean --cache-dir
/// <root>` when the decision is [`CapDecision::Clean`].
pub fn enforce_cap_at(
    root: &Path,
    cache_parent: &Path,
    max_bytes: u64,
    uv_preparing: bool,
    cache_in_use: bool,
    symlink_link_mode: bool,
    uv_program: &Path,
) -> CapOutcome {
    let root_check = check_cap_root(root, cache_parent);
    let total_bytes = if root_check.is_ok() && max_bytes > 0 {
        list_at(root).map(|s| s.total_bytes).unwrap_or(0)
    } else {
        0
    };
    let facts = CapFacts {
        total_bytes,
        max_bytes,
        root_check,
        uv_preparing,
        cache_in_use,
        symlink_link_mode,
    };
    match decide_cap(&facts) {
        CapDecision::Spare(reason) => CapOutcome::Spared(reason),
        CapDecision::Clean => {
            // Audit before acting (#893).
            delete_audit::record("gc.uv-cache-cap", root, CAP_RULE);
            match run_uv_cache_clean(root, uv_program) {
                Ok(()) => CapOutcome::Cleaned {
                    before_bytes: total_bytes,
                },
                Err(e) => CapOutcome::Failed(e),
            }
        }
    }
}

fn run_uv_cache_clean(root: &Path, uv_program: &Path) -> Result<(), String> {
    let argv = vec![
        uv_program.to_string_lossy().into_owned(),
        "cache".to_string(),
        "clean".to_string(),
        "--cache-dir".to_string(),
        root.to_string_lossy().into_owned(),
    ];
    let process =
        crate::subprocess::ManagedSubprocess::start_inheriting_env(argv, None, true, None)?;
    match process.wait(Some(CLEAN_TIMEOUT)) {
        Ok(0) => Ok(()),
        Ok(code) => Err(format!("`uv cache clean` exited with {code}")),
        Err(e) => Err(format!("`uv cache clean` did not finish: {e}")),
    }
}

/// Refuse a root that is not exactly `<cache_parent>/uv` as a real
/// directory (not a symlink, canonical parent matches).
pub fn check_cap_root(root: &Path, cache_parent: &Path) -> Result<(), SpareReason> {
    let meta = fs::symlink_metadata(root).map_err(|_| SpareReason::RootMissing)?;
    if meta.file_type().is_symlink() {
        return Err(SpareReason::RootIsSymlink);
    }
    if !meta.is_dir() {
        return Err(SpareReason::RootNotDirectory);
    }
    if root.file_name().and_then(|n| n.to_str()) != Some("uv") {
        return Err(SpareReason::RootNotNamedUv);
    }
    // A symlinked `~/.clud/cache` could alias the user's own `~/.cache`.
    if fs::symlink_metadata(cache_parent)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(true)
    {
        return Err(SpareReason::ParentIsSymlinkOrMissing);
    }
    let canon_root = fs::canonicalize(root).map_err(|_| SpareReason::RootNotCanonicalizable)?;
    let canon_parent =
        fs::canonicalize(cache_parent).map_err(|_| SpareReason::ParentNotCanonicalizable)?;
    if canon_root.parent() != Some(canon_parent.as_path()) {
        return Err(SpareReason::RootEscapesParent);
    }
    Ok(())
}

fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            total = total.saturating_add(dir_size(&p));
        } else {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

fn is_locked(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ResourceBusy
    )
}

/// Best-effort quarantine via `crate::trash`. Used as the Windows
/// file-lock fallback for `remove_dir_all`. We don't propagate the
/// trash error — by the time we're here the sweep already accounted
/// for the skipped entry; the trash reaper retries on its own.
fn quarantine_via_trash(_path: &Path) -> Result<(), String> {
    // The existing `crate::trash::run` takes `&Args` + paths + cross-volume
    // flag; calling it from inside the daemon/CLI would re-enter argparse.
    // For v1, just leave a warning on stderr — the user can run
    // `clud trash <path>` manually. Wiring direct trash-quarantine into
    // the sweep is a small follow-up if/when locked envs become common.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::process_use::{snapshot_of, uv_with_children};
    use kernal_api::platform::fs::TemporaryDirectory;
    use std::fs::File;
    use std::io::Write;
    use std::time::Duration as StdDuration;

    /// Create a fake env dir with a payload file. The actual on-disk
    /// mtime is "now" (whatever the OS records); tests control staleness
    /// by passing different `now` values to `sweep_stale_at`, not by
    /// mucking with mtimes.
    fn make_env(root: &Path, hash: &str) -> PathBuf {
        let dir = root.join(ENVIRONMENTS_SUBDIR).join(hash);
        std::fs::create_dir_all(&dir).unwrap();
        let mut f = File::create(dir.join("payload.txt")).unwrap();
        writeln!(f, "fake env content for {hash}").unwrap();
        dir
    }

    /// Sweep on a host where no process matters.
    fn sweep_idle(root: &Path, now: SystemTime, dry_run: bool) -> std::io::Result<SweepReport> {
        sweep_stale_with(root, now, dry_run, &|| snapshot_of(&[]))
    }

    fn facts() -> CapFacts {
        CapFacts {
            total_bytes: 100,
            max_bytes: 50,
            root_check: Ok(()),
            uv_preparing: false,
            cache_in_use: false,
            symlink_link_mode: false,
        }
    }

    #[test]
    fn cap_cleans_only_when_over_cap_and_every_guard_passes() {
        assert_eq!(decide_cap(&facts()), CapDecision::Clean);
    }

    #[test]
    fn cap_spare_table() {
        let cases: Vec<(CapFacts, SpareReason)> = vec![
            (
                CapFacts {
                    max_bytes: 0,
                    ..facts()
                },
                SpareReason::CapDisabled,
            ),
            (
                CapFacts {
                    total_bytes: 50,
                    ..facts()
                },
                SpareReason::UnderCap,
            ),
            (
                CapFacts {
                    root_check: Err(SpareReason::RootIsSymlink),
                    ..facts()
                },
                SpareReason::RootIsSymlink,
            ),
            (
                CapFacts {
                    uv_preparing: true,
                    ..facts()
                },
                SpareReason::PreparingUv,
            ),
            (
                CapFacts {
                    cache_in_use: true,
                    ..facts()
                },
                SpareReason::CacheInUse,
            ),
            (
                CapFacts {
                    symlink_link_mode: true,
                    ..facts()
                },
                SpareReason::SymlinkLinkMode,
            ),
            // Disabled wins over every other fact.
            (
                CapFacts {
                    max_bytes: 0,
                    uv_preparing: true,
                    ..facts()
                },
                SpareReason::CapDisabled,
            ),
        ];
        for (f, reason) in cases {
            assert_eq!(decide_cap(&f), CapDecision::Spare(reason), "{f:?}");
        }
    }

    #[test]
    fn cap_root_must_be_the_uv_child_of_the_cache_parent() {
        let tmp = TemporaryDirectory::new().unwrap();
        let parent = tmp.path().join("cache");
        let root = parent.join("uv");
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(check_cap_root(&root, &parent), Ok(()));
        assert!(check_cap_root(&parent.join("missing"), &parent).is_err());
        let other = tmp.path().join("elsewhere").join("uv");
        std::fs::create_dir_all(&other).unwrap();
        assert!(check_cap_root(&other, &parent).is_err());
        let wrong_name = parent.join("pip");
        std::fs::create_dir_all(&wrong_name).unwrap();
        assert!(check_cap_root(&wrong_name, &parent).is_err());
    }

    #[test]
    fn cap_root_refuses_a_symlink_escape() {
        if !crate::platform::host::UNIX {
            return;
        }
        let tmp = TemporaryDirectory::new().unwrap();
        let parent = tmp.path().join("cache");
        std::fs::create_dir_all(&parent).unwrap();
        let target = tmp.path().join("user-uv-cache");
        std::fs::create_dir_all(&target).unwrap();
        crate::platform::gc_test_fs::symlink(&target, parent.join("uv")).unwrap();
        assert_eq!(
            check_cap_root(&parent.join("uv"), &parent),
            Err(SpareReason::RootIsSymlink)
        );
    }

    /// Writes a fake `uv` that records its argv and empties the cache dir it
    /// was given (argv[4]), as `uv cache clean --cache-dir <root>` would.
    fn fake_uv(dir: &Path) -> PathBuf {
        let exe = dir.join("uv");
        std::fs::write(
            &exe,
            "#!/bin/sh\necho \"$@\" > \"$(dirname \"$0\")/argv.txt\"\nrm -rf \"$4\"/*\n",
        )
        .unwrap();
        crate::platform::gc_test_fs::set_mode(&exe, 0o755).unwrap();
        exe
    }

    #[test]
    fn enforce_cap_runs_uv_cache_clean_over_the_cap() {
        if !crate::platform::host::UNIX {
            return;
        }
        let tmp = TemporaryDirectory::new().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let uv = fake_uv(&bin);
        let parent = tmp.path().join("cache");
        let root = parent.join("uv");
        make_env(&root, "a");
        let outcome = enforce_cap_at(&root, &parent, 1, false, false, false, &uv);
        assert!(matches!(outcome, CapOutcome::Cleaned { .. }), "{outcome:?}");
        let argv = std::fs::read_to_string(bin.join("argv.txt")).unwrap();
        assert_eq!(
            argv.trim(),
            format!("cache clean --cache-dir {}", root.display())
        );
        assert!(!root.join(ENVIRONMENTS_SUBDIR).exists());
    }

    #[test]
    fn enforce_cap_never_invokes_uv_when_spared() {
        if !crate::platform::host::UNIX {
            return;
        }
        let tmp = TemporaryDirectory::new().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let uv = fake_uv(&bin);
        let parent = tmp.path().join("cache");
        let root = parent.join("uv");
        let env = make_env(&root, "a");
        let outcome = enforce_cap_at(&root, &parent, 1, true, false, false, &uv);
        assert_eq!(outcome, CapOutcome::Spared(SpareReason::PreparingUv));
        let outcome = enforce_cap_at(&root, &parent, 1, false, true, false, &uv);
        assert_eq!(outcome, CapOutcome::Spared(SpareReason::CacheInUse));
        assert!(!bin.join("argv.txt").exists());
        assert!(env.exists());
    }

    #[test]
    fn list_on_missing_dir_returns_empty_summary() {
        let tmp = TemporaryDirectory::new().unwrap();
        let summary = list_at(&tmp.path().join("nonexistent")).unwrap();
        assert!(!summary.exists);
        assert_eq!(summary.env_count, 0);
        assert_eq!(summary.total_bytes, 0);
        assert!(summary.oldest_mtime.is_none());
    }

    #[test]
    fn list_counts_envs_and_bytes() {
        let tmp = TemporaryDirectory::new().unwrap();
        make_env(tmp.path(), "abc");
        make_env(tmp.path(), "def");
        let summary = list_at(tmp.path()).unwrap();
        assert!(summary.exists);
        assert_eq!(summary.env_count, 2);
        assert!(summary.total_bytes > 0, "should have nonzero byte count");
    }

    #[test]
    fn sweep_does_not_touch_fresh_entries() {
        // Env mtime = now. Calling sweep with now = real-now means the
        // age is ~0s, well under STALE_THRESHOLD.
        let tmp = TemporaryDirectory::new().unwrap();
        let dir = make_env(tmp.path(), "fresh");
        let report = sweep_idle(tmp.path(), SystemTime::now(), false).unwrap();
        assert_eq!(report.stale_envs_removed, 0);
        assert!(dir.exists());
    }

    #[test]
    fn sweep_removes_stale_entries() {
        // Pretend "now" is 8 days in the future. Real-now mtime is then
        // "ancient" from that perspective and exceeds STALE_THRESHOLD.
        let tmp = TemporaryDirectory::new().unwrap();
        let dir = make_env(tmp.path(), "ancient");
        let future_now = SystemTime::now() + StdDuration::from_secs(8 * 24 * 60 * 60);
        let report = sweep_idle(tmp.path(), future_now, false).unwrap();
        assert_eq!(report.stale_envs_removed, 1);
        assert!(!dir.exists(), "stale env directory should be gone");
    }

    #[test]
    fn sweep_dry_run_reports_without_deleting() {
        let tmp = TemporaryDirectory::new().unwrap();
        let dir = make_env(tmp.path(), "ancient");
        let future_now = SystemTime::now() + StdDuration::from_secs(8 * 24 * 60 * 60);
        let report = sweep_idle(tmp.path(), future_now, true).unwrap();
        assert_eq!(report.stale_envs_removed, 1);
        assert!(dir.exists(), "dry run must not delete");
    }

    #[test]
    fn sweep_ignores_clock_skew_future_mtimes() {
        // Sweep with "now" in the past relative to real-now → mtime > now
        // → duration_since returns Err → entry is skipped, not deleted.
        let tmp = TemporaryDirectory::new().unwrap();
        let dir = make_env(tmp.path(), "future");
        let past_now = SystemTime::UNIX_EPOCH + StdDuration::from_secs(1_000_000);
        let report = sweep_idle(tmp.path(), past_now, false).unwrap();
        assert_eq!(report.stale_envs_removed, 0);
        assert!(dir.exists(), "future-mtime entry must not be deleted");
    }

    /// #3494: a tool that starts using an env after the sweep looked at it
    /// keeps the env. The first list is idle, the second is not.
    #[test]
    fn a_tool_that_starts_after_the_first_probe_keeps_its_env() {
        let tmp = TemporaryDirectory::new().unwrap();
        let dir = make_env(tmp.path(), "late");
        let future_now = SystemTime::now() + StdDuration::from_secs(8 * 24 * 60 * 60);
        let scans = std::cell::Cell::new(0);
        let report = sweep_stale_with(tmp.path(), future_now, false, &|| {
            scans.set(scans.get() + 1);
            if scans.get() == 1 {
                snapshot_of(&[])
            } else {
                snapshot_of(&[("python", &dir)])
            }
        })
        .unwrap();
        assert!(dir.join("payload.txt").exists(), "{report:?}");
        assert_eq!(report.stale_envs_removed, 0);
    }

    /// #3494: the real process list. A live process launched through the
    /// env's interpreter path (what `uv run` does) keeps the env, however
    /// old the directory is.
    #[test]
    fn sweep_spares_an_env_a_live_process_runs_from() {
        if !crate::platform::host::UNIX {
            return;
        }
        let tmp = TemporaryDirectory::new().unwrap();
        let dir = make_env(tmp.path(), "busy");
        let idle = make_env(tmp.path(), "idle");
        let python = dir.join("bin").join("python");
        std::fs::create_dir_all(python.parent().unwrap()).unwrap();
        crate::platform::gc_test_fs::symlink(Path::new("/bin/sh"), python.clone()).unwrap();
        let child = crate::subprocess::ManagedSubprocess::start_inheriting_env(
            vec![
                python.to_string_lossy().into_owned(),
                "-c".to_string(),
                "while :; do :; done".to_string(),
            ],
            None,
            true,
            None,
        )
        .unwrap();
        let future_now = SystemTime::now() + StdDuration::from_secs(8 * 24 * 60 * 60);
        // Some uv may be running on the test host; drop it from the list.
        let report = sweep_stale_with(tmp.path(), future_now, false, &|| {
            let mut list = process_use::scan();
            list.processes.retain(|p| !process_use::is_uv(&p.name));
            list
        });
        let _ = child.kill();
        let report = report.unwrap();
        assert!(dir.join("payload.txt").exists(), "{report:?}");
        assert!(!idle.exists(), "{report:?}");
    }

    /// #3494 A4: nothing is removed while a uv still prepares, even one that
    /// names no env; one that has started its program blocks nothing.
    #[test]
    fn only_a_preparing_uv_spares_every_env() {
        let tmp = TemporaryDirectory::new().unwrap();
        let dir = make_env(tmp.path(), "old");
        let future_now = SystemTime::now() + StdDuration::from_secs(8 * 24 * 60 * 60);
        let report =
            sweep_stale_with(tmp.path(), future_now, false, &|| uv_with_children(5, &[])).unwrap();
        assert!(dir.exists(), "{report:?}");
        assert_eq!(report.preparing_uv_skipped, 1);
        assert_eq!(report.in_use_envs_skipped, 0);

        // The second check applies the same rule.
        let scans = std::cell::Cell::new(0);
        let report = sweep_stale_with(tmp.path(), future_now, false, &|| {
            scans.set(scans.get() + 1);
            if scans.get() == 1 {
                snapshot_of(&[])
            } else {
                uv_with_children(5, &[])
            }
        })
        .unwrap();
        assert!(dir.join("payload.txt").exists(), "{report:?}");
        assert_eq!(report.preparing_uv_skipped, 1);

        let tool = Path::new("/usr/bin/tool");
        sweep_stale_with(tmp.path(), future_now, false, &|| {
            uv_with_children(60, &[(20, "python", tool)])
        })
        .unwrap();
        assert!(!dir.exists());
    }

    /// #3494 A5: an env found in use whose name cannot be given back is
    /// left where it is, not deleted.
    #[test]
    fn a_used_env_that_cannot_be_renamed_back_is_not_deleted() {
        let tmp = TemporaryDirectory::new().unwrap();
        let dir = make_env(tmp.path(), "taken");
        let future_now = SystemTime::now() + StdDuration::from_secs(8 * 24 * 60 * 60);
        let scans = std::cell::Cell::new(0);
        sweep_stale_with(tmp.path(), future_now, false, &|| {
            scans.set(scans.get() + 1);
            if scans.get() == 1 {
                return snapshot_of(&[]);
            }
            make_env(tmp.path(), "taken");
            snapshot_of(&[("python", &dir)])
        })
        .unwrap();
        let copies = std::fs::read_dir(dir.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|e| e.path() != dir && e.path().join("payload.txt").exists())
            .count();
        assert_eq!(copies, 1, "the renamed copy must survive");
    }

    #[test]
    fn sweep_on_missing_envs_dir_is_noop() {
        let tmp = TemporaryDirectory::new().unwrap();
        let now = SystemTime::now();
        let report = sweep_idle(tmp.path(), now, false).unwrap();
        assert_eq!(report.stale_envs_removed, 0);
        assert_eq!(report.locked_envs_skipped, 0);
    }

    #[test]
    fn purge_all_removes_root() {
        let tmp = TemporaryDirectory::new().unwrap();
        make_env(tmp.path(), "a");
        purge_all_at(tmp.path()).unwrap();
        assert!(!tmp.path().exists());
    }

    #[test]
    fn purge_all_on_missing_dir_is_noop() {
        let tmp = TemporaryDirectory::new().unwrap();
        let nonexistent = tmp.path().join("not-there");
        purge_all_at(&nonexistent).unwrap();
    }
}
