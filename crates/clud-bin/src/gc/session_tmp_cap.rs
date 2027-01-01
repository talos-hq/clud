//! Size cap for the session temp dir `~/.clud/tmp` (#2397).
//!
//! The 72 h age sweep ([`super::session_tmp`]) was the only reclaimer, so a day
//! of heavy sessions parked tens of gigabytes until it aged out (64 GB on the
//! box that reported this). `tmp.max_bytes` (default 10 GiB, `0` disables)
//! adds a size trigger: when the tree is over the cap, the oldest *eviction
//! units* go first until it fits. This supersedes the warn-only stance of
//! DD-141 for the over-cap case.
//!
//! # Units
//!
//! The harness lays scratch out as `claude-<uid>/<project>/<session>/`, so the
//! unit of eviction mirrors the age sweep's depth rule
//! ([`super::session_tmp::MAX_NESTED_DEPTH`]): a directory at the deepest
//! level is one unit (a session's scratch), anything shallower is recursed
//! into, and a file at any level is its own unit. A top-level directory is
//! therefore never removed wholesale while it still holds a live session.
//!
//! # Liveness
//!
//! mtime alone is not liveness: a session idle through a long CI wait or
//! overnight writes nothing yet expects its scratch. A unit is therefore
//! evicted only when *all* of these hold: its newest mtime anywhere beneath it
//! is at least [`MIN_IDLE`] old (a failed or oversized walk counts as
//! live; a permission-denied subdirectory counts by its own mtime, DD-262), no running process has a cwd or scratch-env path inside it, and no
//! session id the daemon tracks matches a component of its path
//! ([`super::session_tmp_live`]; an unconsultable source counts everything as
//! live). Idleness is re-measured immediately before removal. The cost of
//! caution is only that the cap is exceeded until the unit is truly dead. A
//! live unit is skipped and the pass continues with the next oldest.
//!
//! A regular file with more than one hard link does not count towards the
//! newest mtime (#3200): its inode is shared (soldr links toolchain files
//! from `~/.soldr/toolchain-store`), so one in-place rewrite elsewhere would
//! make every unit that links it look freshly written. Directory mtimes and
//! single-link files still prove use.
//!
//! # Live-unit ceiling
//!
//! A live unit is never evicted whole, so one long session could grow
//! without bound. While the tree is still over the cap, a unit larger than
//! `tmp.live_unit_max_bytes` gives up cold, regenerable build state beneath
//! it ([`super::session_tmp_ceiling`]); a unit that stays over it is named in
//! the report.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::delete_audit;
use super::session_tmp::MAX_NESTED_DEPTH;
use super::session_tmp_live::LiveSignals;

/// Default `tmp.max_bytes`: 10 GiB.
pub const DEFAULT_TMP_MAX_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// A unit with any write this recent anywhere beneath it is a live session.
pub const MIN_IDLE: Duration = Duration::from_secs(6 * 60 * 60);

/// Entries one measurement walk may visit before the unit is assumed live.
pub(super) const WALK_BUDGET: usize = 2_000_000;

/// How many of the biggest units the report names.
const TOP_UNITS: usize = 5;

const SITE: &str = "gc.session-tmp-cap";

/// Outcome of one [`enforce_cap_at`] pass.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CapReport {
    pub dry_run: bool,
    pub cap: u64,
    /// Measured size before eviction (apparent bytes).
    pub total_bytes: u64,
    /// Units removed (or, in a dry run, that would be).
    pub evicted: usize,
    pub reclaimed_bytes: u64,
    /// Units kept because they were, or might be, live.
    pub kept_live: usize,
    /// Idle units retained because their liveness could not be established.
    pub kept_unknown: usize,
    pub liveness_unavailable: Option<&'static str>,
    /// Units whose removal hit an actionable error.
    pub failed: usize,
    /// Units skipped solely because of permission-denied paths owned by a
    /// foreign non-root uid (e.g. userns container debris, #3246).
    pub unremovable_foreign: usize,
    /// Every path that could not be removed, for one summary line (#2397).
    pub undeletable: super::undeletable::Undeletable,
    /// `tmp.live_unit_max_bytes`; `0` disables the ceiling (#3200).
    pub live_unit_ceiling: u64,
    /// Cold build-state directories removed from live units (#3200).
    pub trimmed: usize,
    pub trimmed_bytes: u64,
    /// Units still over the live-unit ceiling after trimming.
    pub over_ceiling: Vec<UnitLine>,
    /// The biggest units, largest first, with what the pass decided.
    pub top_units: Vec<UnitLine>,
}

/// One unit in the report: path, apparent bytes and the pass's verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitLine {
    pub path: PathBuf,
    pub bytes: u64,
    pub state: UnitState,
}

/// What the pass decided about one unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnitState {
    /// The pass never had to look at it (the tree was, or got, within cap).
    #[default]
    NotNeeded,
    Evicted,
    Failed,
    /// Skipped solely because of foreign-uid permission-denied debris (#3246).
    UnremovableForeign,
    /// Written to within [`MIN_IDLE`], or the walk could not establish it.
    LiveRecentWrite,
    /// A process or tracked session points at it.
    LiveReferenced,
    /// The walk ran out of budget or failed, so its age is unknown.
    Unmeasured,
    /// Idle, but a liveness source was unavailable.
    Unknown,
}

impl UnitState {
    fn label(self, dry_run: bool) -> &'static str {
        match self {
            Self::NotNeeded => "not needed",
            Self::Evicted if dry_run => "would evict",
            Self::Evicted => "evicted",
            Self::Failed => "eviction failed",
            Self::UnremovableForeign => "skipped: foreign-uid permission denied",
            Self::LiveRecentWrite => "live: written within 6 h",
            Self::LiveReferenced => "live: process or session reference",
            Self::Unknown => "kept: liveness unavailable",
            Self::Unmeasured => "kept: could not be fully measured",
        }
    }
}

impl CapReport {
    /// Exit status for `clud gc prune tmp` (#3246): fail on actionable removal
    /// errors or unavailable liveness signals, but not on foreign-uid-only
    /// permission-denied debris that the invoking user can never remove.
    pub fn exit_code(&self) -> i32 {
        i32::from(self.failed > 0 || self.liveness_unavailable.is_some())
    }

    /// The one line `clud gc prune` prints.
    pub fn summary_line(&self) -> String {
        if self.cap == 0 {
            return "tmp: size cap disabled (tmp.max_bytes = 0).".to_string();
        }
        if self.total_bytes <= self.cap {
            return format!(
                "tmp: {} within the {} cap.",
                super::cli::format_bytes(self.total_bytes),
                super::cli::format_bytes(self.cap)
            );
        }
        let verb = if self.dry_run {
            "--dry-run would evict"
        } else {
            "evicted"
        };
        let foreign_suffix = if self.unremovable_foreign > 0 {
            format!(", {} foreign-uid skipped", self.unremovable_foreign)
        } else {
            String::new()
        };
        let mut summary = format!(
            "tmp: {} over the {} cap; {verb} {} idle unit(s) ({}), kept {} live, {} unknown, {} failed{foreign_suffix}.",
            super::cli::format_bytes(self.total_bytes),
            super::cli::format_bytes(self.cap),
            self.evicted,
            super::cli::format_bytes(self.reclaimed_bytes),
            self.kept_live,
            self.kept_unknown,
            self.failed
        );
        if self.trimmed > 0 {
            let verb = if self.dry_run {
                "would trim"
            } else {
                "trimmed"
            };
            summary.push_str(&format!(
                " Live units: {verb} {} cold build dir(s) ({}).",
                self.trimmed,
                super::cli::format_bytes(self.trimmed_bytes)
            ));
        }
        if let Some(reason) = self.liveness_unavailable {
            summary.push_str(&format!(" Eviction blocked: {reason}."));
        }
        summary
    }

    /// One warning per live unit still over `tmp.live_unit_max_bytes`.
    pub fn ceiling_warnings(&self) -> Vec<String> {
        self.over_ceiling
            .iter()
            .map(|unit| {
                format!(
                    "tmp: live unit {} holds {}, over the {} tmp.live_unit_max_bytes ceiling, with no cold build state left to evict.",
                    unit.path.display(),
                    super::cli::format_bytes(unit.bytes),
                    super::cli::format_bytes(self.live_unit_ceiling)
                )
            })
            .collect()
    }

    /// The biggest units, one line each (`clud gc prune tmp --dry-run`).
    pub fn top_unit_lines(&self) -> Vec<String> {
        self.top_units
            .iter()
            .map(|unit| {
                format!(
                    "tmp:   {:>10}  {}  ({})",
                    super::cli::format_bytes(unit.bytes),
                    unit.path.display(),
                    unit.state.label(self.dry_run)
                )
            })
            .collect()
    }
}

#[derive(Debug)]
struct Unit {
    path: PathBuf,
    is_dir: bool,
    bytes: u64,
    /// Newest mtime in the unit; `None` when it could not be established.
    newest: Option<SystemTime>,
    state: UnitState,
}

/// Running size and newest mtime of one walk.
struct Tally {
    bytes: u64,
    /// `None` once anything could not be established.
    newest: Option<SystemTime>,
    /// Eviction only (DD-262): permission denied beneath the top does not
    /// void `newest`.
    tolerate_denied: bool,
    denied: bool,
}

impl Tally {
    fn saw(&mut self, mtime: Option<SystemTime>) {
        self.newest = match (self.newest, mtime) {
            (Some(a), Some(b)) => Some(a.max(b)),
            _ => None,
        };
    }

    /// `path` could not be read. Returns whether that voids the walk.
    fn unreadable(&mut self, error: &std::io::Error, top: bool) {
        if !top && self.tolerate_denied && error.kind() == std::io::ErrorKind::PermissionDenied {
            self.denied = true;
        } else {
            self.newest = None;
        }
    }

    fn raised_by(&self, mtime: Option<SystemTime>) -> bool {
        matches!((self.newest, mtime), (Some(a), Some(b)) if b > a)
    }
}

/// Does this regular file share its inode with other paths (#3200)? Asked
/// only when its mtime would raise the unit's newest, so Windows opens few
/// files. An unknown count keeps the mtime (counts as use).
fn shared_inode(path: &Path, meta: &fs::Metadata) -> bool {
    meta.is_file()
        && crate::platform::session_tmp_live::hard_link_count(path, meta).is_some_and(|n| n > 1)
}

fn walk(path: &Path, budget: &mut usize, tally: &mut Tally, top: bool) {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) => return tally.unreadable(&error, top),
    };
    let mtime = meta.modified().ok();
    if !meta.is_dir() {
        tally.bytes = tally.bytes.saturating_add(meta.len());
        if !(tally.raised_by(mtime) && shared_inode(path, &meta)) {
            tally.saw(mtime);
        }
        return;
    }
    tally.saw(mtime);
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        // The directory's own mtime was counted above. A denied *top*
        // directory still contributes it, so it is not "the top" here.
        Err(error) => return tally.unreadable(&error, false),
    };
    for entry in entries {
        if *budget == 0 {
            tally.newest = None;
            return;
        }
        *budget -= 1;
        let Ok(entry) = entry else {
            tally.newest = None;
            return;
        };
        walk(&entry.path(), budget, tally, false);
    }
}

/// Apparent size and newest mtime of `path`'s subtree, without following
/// symlinks and ignoring hard-linked files' mtimes. `None` newest means
/// "could not establish", i.e. treat as live.
pub(super) fn measure(path: &Path, budget: &mut usize) -> (u64, Option<SystemTime>) {
    let tally = tally(path, budget, false);
    (tally.bytes, tally.newest)
}

fn tally(path: &Path, budget: &mut usize, tolerate_denied: bool) -> Tally {
    let mut tally = Tally {
        bytes: 0,
        newest: Some(SystemTime::UNIX_EPOCH),
        tolerate_denied,
        denied: false,
    };
    walk(path, budget, &mut tally, true);
    tally
}

fn collect_units(dir: &Path, depth: usize, units: &mut Vec<Unit>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() && depth + 1 < MAX_NESTED_DEPTH {
            collect_units(&path, depth + 1, units);
            continue;
        }
        let mut budget = WALK_BUDGET;
        let Tally { bytes, newest, .. } = tally(&path, &mut budget, true);
        units.push(Unit {
            path,
            is_dir: meta.is_dir(),
            bytes,
            newest,
            state: UnitState::NotNeeded,
        });
    }
}

/// Has `newest` been quiet for at least `idle`? Any doubt answers `false`.
pub(super) fn quiet_for(newest: Option<SystemTime>, now: SystemTime, idle: Duration) -> bool {
    newest
        .and_then(|mtime| now.duration_since(mtime).ok())
        .is_some_and(|age| age >= idle)
}

/// Is the unit idle by [`MIN_IDLE`]? Any doubt answers `false` (live).
fn is_idle(newest: Option<SystemTime>, now: SystemTime) -> bool {
    quiet_for(newest, now, MIN_IDLE)
}

/// Remove one directory tree or file under `root`, recording each
/// undeletable path; `true` when it is gone.
pub(super) fn remove_path(
    root: &Path,
    path: &Path,
    is_dir: bool,
    undeletable: &mut super::undeletable::Undeletable,
) -> bool {
    let before = undeletable.count();
    if is_dir {
        crate::rm_tool::remove_dir_tree_collecting(path, &mut |p, e| {
            undeletable.record(p, e);
        });
    } else if let Err(error) = crate::rm_tool::remove_link_or_file(path) {
        if error.kind() != std::io::ErrorKind::PermissionDenied
            || crate::platform::rm_tool::remove_owned_leaf_writable(root, path).is_err()
        {
            undeletable.record(path, &error);
        }
    }
    undeletable.count() == before
}

/// Decide one unit in the eviction pass; evicts it when it is truly dead.
fn evict_one(
    root: &Path,
    unit: &Unit,
    now: SystemTime,
    live: &LiveSignals,
    report: &mut CapReport,
) -> UnitState {
    if unit.newest.is_none() {
        return UnitState::Unmeasured;
    }
    if !is_idle(unit.newest, now) {
        return UnitState::LiveRecentWrite;
    }
    if report.liveness_unavailable.is_some() {
        return UnitState::Unknown;
    }
    if live.is_live(root, &unit.path) {
        return UnitState::LiveReferenced;
    }
    // Re-measure right before acting: a session may have woken up.
    let mut budget = WALK_BUDGET;
    let mut now_tally = tally(&unit.path, &mut budget, true);
    if now_tally.denied && !report.dry_run {
        // Nothing points at this unit. Open the directories we own (links
        // are never followed) and look again, so a fresh file hidden in one
        // still keeps the unit.
        crate::rm_tool::make_writable(&unit.path);
        budget = WALK_BUDGET;
        now_tally = tally(&unit.path, &mut budget, true);
    }
    if !is_idle(now_tally.newest, now) {
        return UnitState::LiveRecentWrite;
    }
    if !report.dry_run {
        delete_audit::record(SITE, &unit.path, "session-tmp over tmp.max_bytes");
        let before_actionable = report.undeletable.actionable_count();
        if !remove_path(root, &unit.path, unit.is_dir, &mut report.undeletable) {
            return if report.undeletable.actionable_count() > before_actionable {
                UnitState::Failed
            } else {
                UnitState::UnremovableForeign
            };
        }
    }
    UnitState::Evicted
}

/// Evict the oldest idle units under `root` until it is within `cap` bytes,
/// with the default live-unit ceiling. `cap == 0` disables. Missing `root`
/// is an empty, in-cap tree.
pub fn enforce_cap_at(
    root: &Path,
    cap: u64,
    now: SystemTime,
    dry_run: bool,
    live: impl FnOnce() -> LiveSignals,
) -> CapReport {
    let limits = Limits {
        cap,
        live_unit_ceiling: super::session_tmp_ceiling::DEFAULT_LIVE_UNIT_MAX_BYTES,
    };
    enforce_limits_at(root, limits, now, dry_run, live)
}

/// The two size settings one pass enforces.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// `tmp.max_bytes`; `0` disables the whole pass.
    pub cap: u64,
    /// `tmp.live_unit_max_bytes`; `0` disables trimming live units.
    pub live_unit_ceiling: u64,
}

/// [`enforce_cap_at`] with an explicit live-unit ceiling (#3200): cold units
/// go first, oldest first; while still over the cap, each live unit above
/// the ceiling gives up cold build state beneath it.
pub fn enforce_limits_at(
    root: &Path,
    limits: Limits,
    now: SystemTime,
    dry_run: bool,
    live: impl FnOnce() -> LiveSignals,
) -> CapReport {
    let cap = limits.cap;
    let mut report = CapReport {
        dry_run,
        cap,
        ..Default::default()
    };
    if cap == 0 || !root.is_dir() {
        return report;
    }
    report.live_unit_ceiling = limits.live_unit_ceiling;
    let mut units = Vec::new();
    collect_units(root, 0, &mut units);
    report.total_bytes = units.iter().fold(0u64, |t, u| t.saturating_add(u.bytes));
    if report.total_bytes <= cap {
        record_top_units(&mut report, &units);
        return report;
    }
    // Consulted only once the tree is known to be over the cap.
    let live = live();
    report.liveness_unavailable = live.unavailable_reason();
    // Oldest first; an unmeasurable unit sorts last (it is live by default).
    units.sort_by_key(|u| (u.newest.is_none(), u.newest));
    let mut remaining = report.total_bytes;
    for unit in &mut units {
        if remaining <= cap {
            break;
        }
        unit.state = evict_one(root, unit, now, &live, &mut report);
        match unit.state {
            UnitState::Evicted => {
                report.evicted += 1;
                report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(unit.bytes);
                remaining = remaining.saturating_sub(unit.bytes);
            }
            UnitState::Failed => report.failed += 1,
            UnitState::UnremovableForeign => report.unremovable_foreign += 1,
            UnitState::Unknown => report.kept_unknown += 1,
            UnitState::LiveRecentWrite | UnitState::LiveReferenced | UnitState::Unmeasured => {
                report.kept_live += 1;
            }
            UnitState::NotNeeded => {}
        }
    }
    if remaining > cap {
        trim_live_units(root, &mut units, now, &live, &mut report);
    }
    record_top_units(&mut report, &units);
    report
}

/// Trim every kept unit above the live-unit ceiling, biggest first, while
/// the tree is still over the cap (#3200).
fn trim_live_units(
    root: &Path,
    units: &mut [Unit],
    now: SystemTime,
    live: &LiveSignals,
    report: &mut CapReport,
) {
    let ceiling = report.live_unit_ceiling;
    if ceiling == 0 || report.liveness_unavailable.is_some() {
        return;
    }
    let mut remaining = report.total_bytes.saturating_sub(report.reclaimed_bytes);
    units.sort_by_key(|u| std::cmp::Reverse(u.bytes));
    let pass = super::session_tmp_ceiling::Pass {
        root,
        ceiling,
        now,
        dry_run: report.dry_run,
        live,
    };
    for unit in units.iter_mut() {
        if !unit.is_dir || unit.bytes <= ceiling || matches!(unit.state, UnitState::Evicted) {
            continue;
        }
        if remaining <= report.cap {
            break;
        }
        let trim = super::session_tmp_ceiling::trim_unit(
            &pass,
            &unit.path,
            unit.bytes,
            &mut report.undeletable,
        );
        report.trimmed += trim.evicted;
        report.trimmed_bytes = report.trimmed_bytes.saturating_add(trim.reclaimed);
        report.failed += trim.failed;
        unit.bytes = unit.bytes.saturating_sub(trim.reclaimed);
        remaining = remaining.saturating_sub(trim.reclaimed);
        if unit.bytes > ceiling {
            report.over_ceiling.push(UnitLine {
                path: unit.path.clone(),
                bytes: unit.bytes,
                state: unit.state,
            });
        }
    }
}

fn record_top_units(report: &mut CapReport, units: &[Unit]) {
    let mut top: Vec<UnitLine> = units
        .iter()
        .map(|u| UnitLine {
            path: u.path.clone(),
            bytes: u.bytes,
            state: u.state,
        })
        .collect();
    top.sort_by_key(|u| std::cmp::Reverse(u.bytes));
    top.truncate(TOP_UNITS);
    report.top_units = top;
}

/// Production entry: `~/.clud/tmp` against `tmp.max_bytes` and
/// `tmp.live_unit_max_bytes`.
pub fn enforce_cap(dry_run: bool) -> CapReport {
    let Some(root) = super::session_tmp::session_tmp_dir() else {
        return CapReport::default();
    };
    let limits = Limits {
        cap: crate::clud_settings::load_tmp_max_bytes().unwrap_or(DEFAULT_TMP_MAX_BYTES),
        live_unit_ceiling: crate::clud_settings::load_tmp_live_unit_max_bytes()
            .unwrap_or(super::session_tmp_ceiling::DEFAULT_LIVE_UNIT_MAX_BYTES),
    };
    enforce_limits_at(
        &root,
        limits,
        SystemTime::now(),
        dry_run,
        LiveSignals::collect,
    )
}

#[cfg(test)]
#[path = "session_tmp_cap_tests.rs"]
mod tests;
