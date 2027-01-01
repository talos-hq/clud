//! Strong liveness signals for the session-temp size cap (#2397, DD-194).
//!
//! An mtime says only that a unit was quiet, not that nobody is using it: a
//! session parked on a long CI wait or overnight writes nothing for hours and
//! still expects its scratch. So before [`super::session_tmp_cap`] evicts an
//! idle unit it asks this module whether anything points at it:
//!
//! - a running process whose cwd, or `TMPDIR`/`TMP`/`TEMP`/`CLAUDE_CODE_TMPDIR`
//!   value, lies inside the unit or names its ancestor strictly inside the
//!   managed temp root (never the global root itself); or
//! - a unit path component equal to the Claude-encoded form of a running
//!   process's cwd (or any ancestor of it): the whole `claude-<uid>/<project>/`
//!   subtree is live while a process works in that project; or
//! - a unit path component equal to a session id the daemon still tracks (a
//!   non-exited snapshot under `<state>/sessions`, a non-terminated record
//!   under `<state>/api-sessions`).
//!
//! Fail safe: when a source cannot be consulted (the process scan cannot read
//! this process's own cwd or environ, or an unverified live process of ours
//! returned neither under unrestricted `ptrace_scope`, or the session records
//! are unreadable) every unit counts as live, so the cap simply stays exceeded.
//! Verified protected desktop services (via thread-group leader), ancestors of
//! the scanning process, and processes in foreign user/PID namespaces are
//! excluded from poisoning the census; under `kernel.yama.ptrace_scope >= 1`,
//! unreadable unrelated siblings are skipped once our own cwd and environ are
//! verified readable (#2802).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Env vars that name a process's scratch directory.
const SCRATCH_ENV: &[&str] = &["TMPDIR", "TMP", "TEMP", "CLAUDE_CODE_TMPDIR"];

/// What is known to be in use right now. `None` in a field means that source
/// could not be consulted, which makes every unit live.
#[derive(Debug, Clone, Default)]
pub struct LiveSignals {
    paths: Option<Vec<PathBuf>>,
    /// Claude project-dir names of every process cwd and each of its
    /// ancestors (see [`crate::session_history::import::project_slug`]).
    project_slugs: HashSet<String>,
    session_ids: Option<HashSet<String>>,
    /// Every absolute path named by any process environment value (split as
    /// a path list) or command-line argument. Consulted only for cold build
    /// state inside a live unit (#3200), so a `CARGO_TARGET_DIR` or a soldr
    /// root a daemon was started on is spared.
    env_refs: Vec<PathBuf>,
}

impl LiveSignals {
    /// Signals from explicit parts (production scan results, or a test).
    pub fn new(paths: Option<Vec<PathBuf>>, session_ids: Option<HashSet<String>>) -> Self {
        let project_slugs = paths
            .iter()
            .flatten()
            .flat_map(|p| p.ancestors())
            .filter(|a| a.parent().is_some())
            .map(|a| crate::session_history::import::project_slug(&a.to_string_lossy()))
            .collect();
        Self {
            paths,
            project_slugs,
            session_ids,
            env_refs: Vec::new(),
        }
    }

    /// Add environment path references (see [`env_path_refs`]).
    pub fn with_env_refs(mut self, env_refs: Vec<PathBuf>) -> Self {
        self.env_refs = env_refs;
        self
    }

    /// Both sources consulted and nothing found.
    pub fn nothing_live() -> Self {
        Self::new(Some(Vec::new()), Some(HashSet::new()))
    }

    pub fn unavailable_reason(&self) -> Option<&'static str> {
        if self.paths.is_none() {
            Some("process cwd/environment references unavailable")
        } else if self.session_ids.is_none() {
            Some("tracked session records unavailable")
        } else {
            None
        }
    }

    /// Scan the host processes and the daemon's session records.
    pub fn collect() -> Self {
        let ids = crate::daemon::default_state_dir()
            .ok()
            .and_then(|state| tracked_session_ids(&state));
        let (paths, env_refs) = process_paths();
        Self::new(paths, ids).with_env_refs(env_refs)
    }

    /// Does a running process's cwd, scratch-env path, or any environment
    /// path value lie inside `dir` (#3200)? Unlike [`Self::is_live`] this
    /// ignores ancestors and path-component matches: it asks about a
    /// subdirectory of a unit already known to be live. An unconsulted
    /// process census answers `true`.
    pub fn references(&self, dir: &Path) -> bool {
        let Some(paths) = &self.paths else {
            return true;
        };
        let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        paths
            .iter()
            .chain(&self.env_refs)
            .any(|p| p.starts_with(dir) || p.starts_with(&canonical))
    }

    /// Is `unit` (a path under `root`) pointed at by a live process or a
    /// tracked session? An unconsulted source answers `true`.
    pub fn is_live(&self, root: &Path, unit: &Path) -> bool {
        let (Some(paths), Some(ids)) = (&self.paths, &self.session_ids) else {
            return true;
        };
        let canonical = fs::canonicalize(unit).unwrap_or_else(|_| unit.to_path_buf());
        let canonical_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        if paths.iter().any(|p| {
            p.starts_with(unit)
                || p.starts_with(&canonical)
                || (p != root && p.starts_with(root) && unit.starts_with(p))
                || (p != &canonical_root
                    && p.starts_with(&canonical_root)
                    && canonical.starts_with(p))
        }) {
            return true;
        }
        let rel = unit.strip_prefix(root).unwrap_or(unit);
        // `TMPDIR` is the tmp root and Claude's cwd is the project dir, so
        // neither matches a unit; the project-dir name does (Claude names
        // `claude-<uid>/<project>` after the encoded cwd).
        rel.components().any(|c| {
            let name = c.as_os_str().to_string_lossy();
            ids.contains(name.as_ref())
                || self
                    .project_slugs
                    .iter()
                    .any(|live| slug_matches(name.as_ref(), live))
        })
    }
}

/// Prefix length compared once both names are long enough to be suspected
/// truncations (#2400).
const LONG_SLUG: usize = 100;

/// Does the unit component `name` plausibly name the project whose encoded
/// cwd is `live`? Exact equality, plus two deliberately generous long-path
/// rules: newer Claude Code is believed (unverified) to truncate long encoded
/// names and append `-<hash>`. When both names are at least [`LONG_SLUG`]
/// long and share their first [`LONG_SLUG`] characters, or `name` minus a
/// trailing `-<hex>` is a prefix of `live`, we treat them as the same
/// project. A false positive only spares scratch for a sibling of a live deep
/// path; a false negative evicts a live session's files, so this errs toward
/// sparing.
fn slug_matches(name: &str, live: &str) -> bool {
    if name == live {
        return true;
    }
    if name.len() >= LONG_SLUG
        && live.len() >= LONG_SLUG
        && name.as_bytes()[..LONG_SLUG] == live.as_bytes()[..LONG_SLUG]
    {
        return true;
    }
    let base = match name.rsplit_once('-') {
        Some((base, hex)) if !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()) => base,
        _ => name,
    };
    base.len() >= LONG_SLUG && live.starts_with(base)
}

fn env_value<'a>(environ: &'a [std::ffi::OsString], key: &str) -> Option<&'a str> {
    environ.iter().find_map(|entry| {
        entry
            .to_str()?
            .strip_prefix(key)?
            .strip_prefix('=')
            .filter(|v| !v.is_empty())
    })
}

/// What the process scan learned about one process. Plain data so the
/// fail-safe rules are testable without a live process table.
#[derive(Debug, Clone, Default)]
pub struct ProcFacts {
    /// Working directory, when the OS let us read it.
    pub cwd: Option<PathBuf>,
    /// `KEY=value` environment entries, empty when unreadable.
    pub environ: Vec<std::ffi::OsString>,
    /// Command-line arguments, empty when unreadable (#3200: path references only).
    pub cmd: Vec<std::ffi::OsString>,
    /// Zombies have neither cwd nor environ by design; they prove nothing.
    pub zombie: bool,
    /// Owned by the user running this scan.
    pub same_user: bool,
    /// Verified protected desktop infrastructure in its OS service lineage.
    pub desktop_service: bool,
    /// Verified setuid-root process started by a readable process of ours.
    pub setuid_root_child: bool,
    /// Kernel-confirmed disappearance since the process table was captured.
    pub gone: bool,
    /// Ancestor of the process running this scan (e.g. `systemd --user`).
    pub ancestor: bool,
    /// Lives in a foreign user or nested PID namespace (e.g. container).
    pub foreign_namespace: bool,
}

/// Host `ptrace_scope` policy for unreadable same-user siblings (#2802).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PtracePolicy {
    /// Unrestricted (`ptrace_scope == 0` or unsupported host): any unexplained
    /// unreadable same-user process fails the entire census closed (`None`).
    #[default]
    Unrestricted,
    /// Restricted (`kernel.yama.ptrace_scope >= 1`): when our own cwd and
    /// environ are readable, unreadable unrelated siblings are skipped rather
    /// than permanently poisoning the census; unreadable own cwd/environ still
    /// fails closed (`None`).
    Restricted,
}

fn cwd_available(cwd: Option<&Path>) -> bool {
    cwd.is_some_and(|path| !path.as_os_str().is_empty())
}

fn is_unexplained_unreadable(process: &ProcFacts) -> bool {
    process.same_user
        && !process.zombie
        && !process.gone
        && !process.desktop_service
        && !process.setuid_root_child
        && !process.ancestor
        && !process.foreign_namespace
        && !cwd_available(process.cwd.as_deref())
        && process.environ.is_empty()
}

/// Turn process facts into in-use paths under [`PtracePolicy::Unrestricted`].
/// `None` (unconsulted, everything live) when this process cannot read its own
/// cwd or environ, or when an unverified live process of ours returned neither.
pub fn paths_from_facts(own: &ProcFacts, procs: &[ProcFacts]) -> Option<Vec<PathBuf>> {
    paths_from_facts_with_policy(own, procs, PtracePolicy::Unrestricted)
}

/// Turn process facts into in-use paths under the host's [`PtracePolicy`].
/// Always returns `None` if our own cwd or environ cannot be read.
pub fn paths_from_facts_with_policy(
    own: &ProcFacts,
    procs: &[ProcFacts],
    policy: PtracePolicy,
) -> Option<Vec<PathBuf>> {
    if !cwd_available(own.cwd.as_deref()) || own.environ.is_empty() {
        return None;
    }
    let mut paths = Vec::new();
    for process in procs {
        if is_unexplained_unreadable(process) {
            if policy == PtracePolicy::Unrestricted {
                return None;
            }
            continue;
        }
        if cwd_available(process.cwd.as_deref()) {
            paths.extend(process.cwd.clone());
        }
        for key in SCRATCH_ENV {
            paths.extend(env_value(&process.environ, key).map(PathBuf::from));
        }
    }
    paths.sort();
    paths.dedup();
    Some(paths)
}

/// Every absolute path named by an environment value or a command-line
/// argument of `procs` (#3200). Values are split as a platform path list; an
/// argument is taken whole and, for `--flag=value`, after its first `=`.
pub fn env_path_refs(procs: &[ProcFacts]) -> Vec<PathBuf> {
    let env_values = procs
        .iter()
        .flat_map(|p| p.environ.iter())
        .filter_map(|entry| entry.to_str()?.split_once('=').map(|(_, v)| v))
        .flat_map(std::env::split_paths);
    let args = procs
        .iter()
        .flat_map(|p| p.cmd.iter())
        .filter_map(|arg| arg.to_str())
        .flat_map(|arg| {
            let value = arg.split_once('=').map(|(_, v)| PathBuf::from(v));
            std::iter::once(PathBuf::from(arg)).chain(value)
        });
    let mut refs: Vec<PathBuf> = env_values.chain(args).filter(|p| p.is_absolute()).collect();
    refs.sort();
    refs.dedup();
    refs
}

/// Every process cwd and scratch-env path on the host (see
/// [`paths_from_facts_with_policy`] for when this is `None`), plus every
/// environment path reference ([`env_path_refs`]).
fn process_paths() -> (Option<Vec<PathBuf>>, Vec<PathBuf>) {
    // A process that blocked the census may already have exited: look twice.
    let first = scan_processes();
    if first.0.is_some() {
        first
    } else {
        scan_processes()
    }
}

fn scan_processes() -> (Option<Vec<PathBuf>>, Vec<PathBuf>) {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind};
    let scan_ctx = crate::platform::session_tmp_live::ScanContext::capture();
    let policy = if scan_ctx.ptrace_scope_restricted() {
        PtracePolicy::Restricted
    } else {
        PtracePolicy::Unrestricted
    };
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_cwd(UpdateKind::Always)
            .with_environ(UpdateKind::Always)
            .with_cmd(UpdateKind::Always)
            .with_user(UpdateKind::Always),
    );
    let Some(me) = system.process(Pid::from_u32(std::process::id())) else {
        return (None, Vec::new());
    };
    let uid = me.user_id().cloned();
    let facts = |p: &sysinfo::Process| {
        let same_user = p.user_id().cloned() == uid;
        let zombie = p.status() == ProcessStatus::Zombie;
        let unreadable = !cwd_available(p.cwd()) && p.environ().is_empty();
        let pid = p.pid().as_u32();
        let needs_check = unreadable && same_user && !zombie;
        let ancestor = needs_check && scan_ctx.is_own_ancestor(pid);
        let foreign_namespace = needs_check && !ancestor && scan_ctx.is_foreign_namespace(pid);
        let desktop_service = needs_check
            && !ancestor
            && !foreign_namespace
            && crate::platform::session_tmp_live::verified_desktop_service(pid);
        let gone = unreadable
            && !ancestor
            && !foreign_namespace
            && !desktop_service
            && crate::platform::session_tmp_live::task_has_exited(pid);
        ProcFacts {
            cwd: p.cwd().map(Path::to_path_buf),
            environ: p.environ().to_vec(),
            cmd: p.cmd().to_vec(),
            zombie,
            same_user,
            desktop_service,
            setuid_root_child: needs_check && !ancestor && scan_ctx.is_setuid_root_child(pid),
            gone,
            ancestor,
            foreign_namespace,
        }
    };
    let mut blocked = Vec::new();
    let procs: Vec<ProcFacts> = system
        .processes()
        .values()
        .map(|process| {
            let fact = facts(process);
            if is_unexplained_unreadable(&fact) {
                blocked.push(format!(
                    "{} ({})",
                    process.pid(),
                    process.name().to_string_lossy()
                ));
            }
            fact
        })
        .collect();
    let own = facts(me);
    let paths = paths_from_facts_with_policy(&own, &procs, policy);
    let env_refs = env_path_refs(&procs);
    if paths.is_none() {
        eprintln!(
            "tmp: liveness census unavailable: own cwd={}, own environment={}; {} unreadable process(es): {}",
            cwd_available(own.cwd.as_deref()),
            !own.environ.is_empty(),
            blocked.len(),
            blocked.iter().take(8).cloned().collect::<Vec<_>>().join(", ")
        );
    } else if !blocked.is_empty() {
        eprintln!(
            "tmp: liveness census skipped {} unreadable sibling process(es) under restricted ptrace_scope: {}",
            blocked.len(),
            blocked.iter().take(8).cloned().collect::<Vec<_>>().join(", ")
        );
    }
    (paths, env_refs)
}

/// Ids of sessions the daemon still tracks, from its state directory.
/// `None` when a records directory exists but cannot be read.
pub fn tracked_session_ids(state_dir: &Path) -> Option<HashSet<String>> {
    let mut ids = HashSet::new();
    for (sub, is_live) in [
        (
            "sessions",
            snapshot_is_live as fn(&serde_json::Value) -> bool,
        ),
        ("api-sessions", api_record_is_live),
    ] {
        let entries = match fs::read_dir(state_dir.join(sub)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        for path in entries.flatten().map(|e| e.path()) {
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            // An unreadable or unparsable record is doubt: fail safe.
            let doc = fs::read_to_string(&path)
                .ok()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())?;
            if is_live(&doc) {
                collect_ids(&doc, &mut ids);
            }
        }
    }
    Some(ids)
}

fn collect_ids(doc: &serde_json::Value, ids: &mut HashSet<String>) {
    for key in ["id", "provider_session_id", "session_id"] {
        if let Some(id) = doc.get(key).and_then(|v| v.as_str()) {
            ids.insert(id.to_string());
        }
    }
}

/// A worker snapshot is tracked until it records an exit code.
fn snapshot_is_live(doc: &serde_json::Value) -> bool {
    doc.get("exit_code").is_none_or(serde_json::Value::is_null)
}

/// An API session is tracked until it is `terminated`.
fn api_record_is_live(doc: &serde_json::Value) -> bool {
    doc.get("state").and_then(|s| s.as_str()) != Some("terminated")
}

#[cfg(test)]
#[path = "session_tmp_live_tests.rs"]
mod tests;
