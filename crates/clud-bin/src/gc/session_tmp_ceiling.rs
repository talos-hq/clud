//! Per-unit ceiling for live session scratch (#3200).
//!
//! [`super::session_tmp_cap`] never evicts a live unit, and the harness
//! scratchpad of one session is one unit, so a long-lived session could grow
//! without bound (124 GB of private soldr roots and cargo target dirs in the
//! report that filed this). While the tree is over `tmp.max_bytes`, a kept
//! unit larger than `tmp.live_unit_max_bytes` (default 50 GiB, `0` disables)
//! gives up **cold, regenerable build state** beneath it, oldest first, until
//! it is back under the ceiling.
//!
//! A candidate is a directory, at most [`SEARCH_DEPTH`] levels below the
//! unit, that carries a build-cache marker: `CACHEDIR.TAG` (cargo target
//! dirs and most tool caches), `.rustc_info.json` (a cargo target dir), or a
//! soldr root's `state.sqlite3` plus `daemon-bringup.jsonl`. The search does
//! not descend into a candidate, and plain files or plain-data directories
//! are never candidates. A candidate is removed only when its newest mtime
//! (hard-linked files ignored, as for units) is at least [`COLD_IDLE`] old,
//! re-measured just before removal, and no running process has a cwd,
//! scratch-env path or any environment path value inside it. The session's
//! recently written content is therefore never touched.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::delete_audit;
use super::session_tmp_cap::{measure, quiet_for, remove_path, WALK_BUDGET};
use super::session_tmp_live::LiveSignals;

/// Default `tmp.live_unit_max_bytes`: 50 GiB.
pub const DEFAULT_LIVE_UNIT_MAX_BYTES: u64 = 50 * 1024 * 1024 * 1024;

/// Build state inside a live unit must be this quiet before it is evicted.
pub const COLD_IDLE: Duration = Duration::from_secs(24 * 60 * 60);

/// Levels below the unit searched for build state (`<session>/scratchpad/
/// <task>/<root>/target` is four).
const SEARCH_DEPTH: usize = 4;

const SITE: &str = "gc.session-tmp-ceiling";

/// What trimming one unit did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Trim {
    pub evicted: usize,
    pub reclaimed: u64,
    pub failed: usize,
}

#[derive(Debug)]
struct Candidate {
    path: PathBuf,
    bytes: u64,
    newest: Option<SystemTime>,
}

/// Does `dir` look like regenerable build state?
pub fn is_build_state(dir: &Path) -> bool {
    let file = |name: &str| dir.join(name).is_file();
    file("CACHEDIR.TAG")
        || file(".rustc_info.json")
        || (file("state.sqlite3") && file("daemon-bringup.jsonl"))
}

fn search(dir: &Path, depth: usize, out: &mut Vec<Candidate>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // Never follow a link out of the unit.
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        if is_build_state(&path) {
            let mut budget = WALK_BUDGET;
            let (bytes, newest) = measure(&path, &mut budget);
            out.push(Candidate {
                path,
                bytes,
                newest,
            });
        } else if depth + 1 < SEARCH_DEPTH {
            search(&path, depth + 1, out);
        }
    }
}

/// The fixed inputs of one trimming pass.
pub struct Pass<'a> {
    /// The managed temp root.
    pub root: &'a Path,
    pub ceiling: u64,
    pub now: SystemTime,
    pub dry_run: bool,
    pub live: &'a LiveSignals,
}

/// Evict cold build state beneath the live `unit` (`bytes` big) until it is
/// within the pass's ceiling.
pub fn trim_unit(
    pass: &Pass<'_>,
    unit: &Path,
    bytes: u64,
    undeletable: &mut super::undeletable::Undeletable,
) -> Trim {
    let mut trim = Trim::default();
    let mut candidates = Vec::new();
    search(unit, 0, &mut candidates);
    // Oldest first; an unmeasurable candidate sorts last (and is never cold).
    candidates.sort_by_key(|c| (c.newest.is_none(), c.newest));
    let mut size = bytes;
    for candidate in &candidates {
        if size <= pass.ceiling {
            break;
        }
        if !quiet_for(candidate.newest, pass.now, COLD_IDLE)
            || pass.live.references(&candidate.path)
        {
            continue;
        }
        let mut budget = WALK_BUDGET;
        let (_, newest_now) = measure(&candidate.path, &mut budget);
        if !quiet_for(newest_now, pass.now, COLD_IDLE) {
            continue;
        }
        if !pass.dry_run {
            delete_audit::record(
                SITE,
                &candidate.path,
                "cold build state in a live session-tmp unit over tmp.live_unit_max_bytes",
            );
            if !remove_path(pass.root, &candidate.path, true, undeletable) {
                trim.failed += 1;
                continue;
            }
        }
        trim.evicted += 1;
        trim.reclaimed = trim.reclaimed.saturating_add(candidate.bytes);
        size = size.saturating_sub(candidate.bytes);
    }
    trim
}

#[cfg(test)]
#[path = "session_tmp_ceiling_tests.rs"]
mod tests;
