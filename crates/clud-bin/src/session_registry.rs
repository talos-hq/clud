//! Atomic per-PID JSON registry of live `clud` sessions (#73, #138, #3412).
//!
//! Background — issue #73: while iterating on the test-popup work for #55,
//! a regression spawned 100+ console windows from a single terminal. The
//! fork-bomb-by-mistake class of bug needed a hard guardrail in `clud`
//! itself, not just hygiene in the test harness.
//!
//! ## Behavior
//!
//! On every `clud` startup the registry directory is scanned, dead rows (PIDs
//! that no longer name a live process) are GC'd, the live-sibling count is
//! compared against the cap, and — assuming we're under the cap — a small
//! JSON file (`pid-<pid>.json`) is written atomically for our own PID. On
//! graceful exit the file is removed. Crashed processes leave stale files;
//! the next startup's GC pass cleans them up.
//!
//! ## Configuration
//!
//! - `CLUD_MAX_INSTANCES` — overrides the cap (default 64). Setting `0`
//!   disables the cap entirely.
//! - `--no-max-instances` — disables the cap for one launch, whatever the
//!   environment says. Nested launches do not inherit it (#3474).
//! - `CLUD_WARN_INSTANCES` — overrides the warn threshold (default
//!   `cap / 2`).
//! - `CLUD_SESSION_DB` — overrides the registry path (used by tests). Legacy
//!   `.redb` paths are mapped to a sibling `<path>.d` directory and any
//!   leftover `.redb` file is cleaned up best-effort.
//!
//! ## Storage & concurrency (#138, #3412)
//!
//! Each live session is one atomic JSON file (`pid-<pid>.json`) inside the
//! registry directory, alongside `meta.json` (`schema_version`). Replacing
//! the legacy `redb` file eliminates exclusive database-open lock errors
//! (`Database already open`), fsync stalls on exit (#1660), and per-request
//! database opens from the daemon dashboard (RUST-039).
//!
//! Concurrent `clud` startups still serialize their `gc -> check_cap ->
//! register_self` critical section on the sibling advisory lock file
//! (`sessions.lock`), so the cap check stays atomic across simultaneous
//! launches while holding the lock for microseconds.
//!
//! ## Liveness probe
//!
//! The PID-liveness check is abstracted behind `LivenessProbe` so unit
//! tests can deterministically mark specific PIDs alive/dead. The
//! production path uses `OsLivenessProbe`: on Windows
//! `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, …)` + `GetExitCodeProcess`,
//! on POSIX `kill(pid, 0)` (which returns 0 / `ESRCH` without actually
//! sending a signal).

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(test)]
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::backend::HarnessName;
use crate::file_lock::FileExt;
use serde::{Deserialize, Serialize};

/// Default maximum live sessions before `clud` refuses to launch.
pub const DEFAULT_MAX_INSTANCES: u64 = 64;

/// Bit value for "cap disabled" (set `CLUD_MAX_INSTANCES=0` to opt out).
pub const CAP_DISABLED: u64 = 0;

/// Environment variable: cap override.
pub const ENV_MAX_INSTANCES: &str = "CLUD_MAX_INSTANCES";

/// Environment variable: warn threshold override.
pub const ENV_WARN_INSTANCES: &str = "CLUD_WARN_INSTANCES";

/// Environment variable: registry path override (used by tests).
pub const ENV_SESSION_DB: &str = "CLUD_SESSION_DB";

/// Environment variable: lock-file path override. Defaults to the
/// registry parent dir + `sessions.lock`. Tests can point this at
/// a tempdir to isolate from concurrent test runs.
pub const ENV_SESSION_LOCK: &str = "CLUD_SESSION_LOCK";

/// Filename used for the cross-process advisory lock when the path is
/// derived from the registry path's parent dir.
const LOCK_FILE_NAME: &str = "sessions.lock";

/// Default directory name for per-PID session JSON files.
const DEFAULT_STORE_DIR: &str = "sessions";
/// Legacy `redb` file name cleaned up best-effort on open (#3412).
const LEGACY_REDB_FILE: &str = "sessions.redb";
/// Metadata file recording `schema_version` inside the registry directory.
const META_FILE_NAME: &str = "meta.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RegistryMeta {
    schema_version: u64,
}

/// On-disk representation of a row. Lives separately from the public
/// `SessionInfo` to keep the disk format independent of any future API
/// changes.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionRow {
    /// Native creation time, in FILETIME ticks on Windows.
    #[serde(default)]
    process_start: u64,
    started_unix: i64,
    backend: Option<HarnessName>,
    launch_mode: Option<crate::backend::LaunchMode>,
    cwd: Option<String>,
}

/// Errors surfaced by the registry. Kept narrow on purpose — callers in
/// `main.rs` either log and continue (for "couldn't open the DB") or log
/// and exit (for "cap exceeded"), so a rich error enum buys nothing here.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    /// Could not figure out the default registry path (no `LOCALAPPDATA` /
    /// `XDG_STATE_HOME` / `HOME`). Caller should log and skip the cap
    /// check rather than refusing to launch.
    #[error("no default session-db path could be resolved")]
    NoDefaultPath,
    /// Filesystem or open/IO failure.
    #[error("session-db I/O error: {0}")]
    Io(String),
    /// Serialization or storage format error.
    #[error("session-db error: {0}")]
    Sql(String),
}

impl From<serde_json::Error> for RegistryError {
    fn from(e: serde_json::Error) -> Self {
        Self::Sql(format!("serde: {e}"))
    }
}

/// Cap configuration loaded from env vars.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapConfig {
    /// Cap; `0` disables the cap entirely.
    pub max: u64,
    /// Warn threshold; ignored if greater than `max`.
    pub warn: u64,
}

impl CapConfig {
    /// Default: `max = 64`, `warn = 32`.
    pub fn defaults() -> Self {
        Self {
            max: DEFAULT_MAX_INSTANCES,
            warn: DEFAULT_MAX_INSTANCES / 2,
        }
    }

    /// The cap for one launch: `--no-max-instances` wins over the
    /// environment (#3474).
    pub fn for_launch(no_max_instances: bool) -> Self {
        if no_max_instances {
            Self {
                max: CAP_DISABLED,
                warn: 0,
            }
        } else {
            SessionRegistry::cap_config_from_env()
        }
    }
}

/// Cap-check decision. The numbers are the *current live count* (not
/// inclusive of the to-be-inserted self).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapDecision {
    /// Under the warn threshold — proceed silently.
    Allow,
    /// At or above warn threshold but under the cap — emit a warning and
    /// continue. Carries the current live-count.
    Warn(u64),
    /// At or above the cap — refuse to launch. Carries the current
    /// live-count.
    Refuse(u64),
}

/// Metadata to record for a session. `cwd` and `backend` are best-effort
/// — the row is keyed by `pid`, so all of these may be empty without
/// breaking the cap check.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub pid: u32,
    pub started_unix: i64,
    pub backend: Option<HarnessName>,
    pub launch_mode: Option<crate::backend::LaunchMode>,
    pub cwd: Option<String>,
}

/// A live session row read back from the registry. Mirrors `SessionInfo`
/// but represents a row that has already been persisted and probed alive
/// — used by the dashboard to surface direct-runner sessions that never
/// produce a `SessionSnapshot` JSON file (issue #190).
#[derive(Debug, Clone)]
pub struct LiveSession {
    pub pid: u32,
    pub started_unix: i64,
    pub backend: Option<HarnessName>,
    pub launch_mode: Option<crate::backend::LaunchMode>,
    pub cwd: Option<String>,
}

impl SessionInfo {
    /// Build a `SessionInfo` for the current process with `now` as
    /// `started_unix`.
    pub fn for_self(
        backend: Option<HarnessName>,
        launch_mode: Option<crate::backend::LaunchMode>,
    ) -> Self {
        let started_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let cwd = std::env::current_dir()
            .ok()
            .map(|p| p.display().to_string());
        Self {
            pid: std::process::id(),
            started_unix,
            backend,
            launch_mode,
            cwd,
        }
    }
}

/// Abstraction over PID-liveness checks. Unit tests substitute
/// `MockLivenessProbe`; production uses `OsLivenessProbe`.
pub trait LivenessProbe: Send + Sync {
    /// Returns `true` if a process with this PID is currently alive on
    /// the system.
    fn is_alive(&self, pid: u32) -> bool;
}

/// Production liveness probe: `kill(pid, 0)` on POSIX,
/// `OpenProcess + GetExitCodeProcess` on Windows.
#[derive(Debug, Default, Clone, Copy)]
pub struct OsLivenessProbe;

impl LivenessProbe for OsLivenessProbe {
    fn is_alive(&self, pid: u32) -> bool {
        os_probe_is_alive(pid)
    }
}

use crate::platform::session_registry::os_probe_is_alive;

#[cfg(test)]
/// Test-only liveness probe: checks PIDs against an explicit "alive" set.
#[derive(Debug, Default)]
pub struct MockLivenessProbe {
    alive: Mutex<std::collections::HashSet<u32>>,
}

#[cfg(test)]
impl MockLivenessProbe {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_alive(pids: impl IntoIterator<Item = u32>) -> Self {
        let probe = Self::new();
        for pid in pids {
            probe.mark_alive(pid);
        }
        probe
    }

    pub fn mark_alive(&self, pid: u32) {
        self.alive.lock().unwrap().insert(pid);
    }

    pub fn mark_dead(&self, pid: u32) {
        self.alive.lock().unwrap().remove(&pid);
    }
}

#[cfg(test)]
impl LivenessProbe for MockLivenessProbe {
    fn is_alive(&self, pid: u32) -> bool {
        self.alive.lock().unwrap().contains(&pid)
    }
}

/// Resolve the directory holding per-PID JSON files for a configured
/// `CLUD_SESSION_DB` / default path.
///
/// Legacy file paths ending in `.redb` (or an existing regular file at the
/// configured path) map to a sibling `<path>.d` directory so callers and
/// tests that still point `CLUD_SESSION_DB` at `.../sessions.redb` keep
/// working without colliding with a regular file.
fn storage_dir_for(path: &Path) -> PathBuf {
    let is_redb_name = path
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("redb"));
    if is_redb_name || path.is_file() {
        let mut os = path.as_os_str().to_os_string();
        os.push(".d");
        PathBuf::from(os)
    } else {
        path.to_path_buf()
    }
}

fn cleanup_legacy_redb(requested_path: &Path) {
    let is_redb_name = requested_path
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("redb"));
    if is_redb_name && requested_path.is_file() {
        let _ = std::fs::remove_file(requested_path);
        return;
    }
    if requested_path.file_name() == Some(OsStr::new(DEFAULT_STORE_DIR)) {
        if let Some(parent) = requested_path.parent() {
            let legacy = parent.join(LEGACY_REDB_FILE);
            if legacy.is_file() {
                let _ = std::fs::remove_file(legacy);
            }
        }
    }
}

fn pid_file_name(pid: u32) -> String {
    format!("pid-{pid}.json")
}

fn parse_pid_file_name(name: &str) -> Option<u32> {
    let inner = name.strip_prefix("pid-")?.strip_suffix(".json")?;
    inner.parse::<u32>().ok()
}

fn write_atomic_json(dir: &Path, filename: &str, bytes: &[u8]) -> Result<(), RegistryError> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".tmp.{filename}.{}.{seq}", std::process::id());
    let tmp_path = dir.join(tmp_name);
    let dest_path = dir.join(filename);
    let write_res = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(RegistryError::Io(format!("write {:?}: {e}", tmp_path)));
    }
    if let Err(e) = std::fs::rename(&tmp_path, &dest_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(RegistryError::Io(format!(
            "rename {:?} -> {:?}: {e}",
            tmp_path, dest_path
        )));
    }
    Ok(())
}

fn remove_pid_file(dir: &Path, pid: u32) -> Result<(), RegistryError> {
    let path = dir.join(pid_file_name(pid));
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(RegistryError::Io(format!("remove {:?}: {e}", path))),
    }
}

fn list_pid_entries(dir: &Path) -> Result<Vec<(u32, Option<SessionRow>)>, RegistryError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(RegistryError::Io(format!("read_dir({:?}): {e}", dir))),
    };
    let mut out = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(pid) = parse_pid_file_name(name) else {
            continue;
        };
        let bytes = match std::fs::read(entry.path()) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                out.push((pid, None));
                continue;
            }
        };
        let row = serde_json::from_slice::<SessionRow>(&bytes).ok();
        out.push((pid, row));
    }
    Ok(out)
}

/// Live-session registry backed by one atomic JSON file per live PID inside
/// `dir`. On `Drop`, the file matching `own_pid` is removed (best-effort),
/// but only if `register_self` was called successfully.
pub struct SessionRegistry {
    dir: PathBuf,
    own_pid: u32,
    probe: Box<dyn LivenessProbe>,
    /// Set after `register_self` succeeds; controls whether `Drop`
    /// removes a row.
    registered: std::sync::atomic::AtomicBool,
}

impl std::fmt::Debug for SessionRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionRegistry")
            .field("dir", &self.dir)
            .field("own_pid", &self.own_pid)
            .field("registered", &self.registered.load(Ordering::Relaxed))
            .finish()
    }
}

impl SessionRegistry {
    /// Test-only: override the PID this registry treats as "self" (the
    /// PID `Drop` removes from the directory). Production code never needs
    /// this — `open_at` initializes `own_pid` to `std::process::id()`.
    #[cfg(test)]
    pub(crate) fn set_own_pid_for_test(&mut self, pid: u32) {
        self.own_pid = pid;
    }

    /// Open the registry at the OS-default path
    /// (`%LOCALAPPDATA%/clud/sessions` on Windows,
    /// `$XDG_STATE_HOME/clud/sessions` on POSIX). Honors `CLUD_SESSION_DB`
    /// if set.
    pub fn open_default() -> Result<Self, RegistryError> {
        let path = match std::env::var_os(ENV_SESSION_DB) {
            Some(v) => PathBuf::from(v),
            None => default_db_path()?,
        };
        Self::open_at(&path)
    }

    /// Open (or create) the registry at `path`. Initializes `meta.json` if
    /// the directory is fresh.
    pub fn open_at(path: &Path) -> Result<Self, RegistryError> {
        Self::open_at_with_probe(path, Box::new(OsLivenessProbe))
    }

    /// Open the registry with a caller-supplied liveness probe (used by
    /// tests).
    pub fn open_at_with_probe(
        path: &Path,
        probe: Box<dyn LivenessProbe>,
    ) -> Result<Self, RegistryError> {
        let dir = storage_dir_for(path);
        cleanup_legacy_redb(path);
        std::fs::create_dir_all(&dir)
            .map_err(|e| RegistryError::Io(format!("create_dir_all({:?}): {e}", dir)))?;
        Self::bootstrap_schema(&dir)?;
        Ok(Self {
            dir,
            own_pid: std::process::id(),
            probe,
            registered: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn bootstrap_schema(dir: &Path) -> Result<(), RegistryError> {
        let meta_path = dir.join(META_FILE_NAME);
        if meta_path.is_file() {
            return Ok(());
        }
        let bytes = serde_json::to_vec(&RegistryMeta { schema_version: 1 })?;
        write_atomic_json(dir, META_FILE_NAME, &bytes)?;
        Ok(())
    }

    /// Read cap configuration from `CLUD_MAX_INSTANCES` /
    /// `CLUD_WARN_INSTANCES`.
    pub fn cap_config_from_env() -> CapConfig {
        let mut cfg = CapConfig::defaults();
        if let Ok(v) = std::env::var(ENV_MAX_INSTANCES) {
            if let Ok(parsed) = v.trim().parse::<u64>() {
                cfg.max = parsed;
                // If the user set max explicitly without setting warn,
                // re-derive warn = max/2.
                cfg.warn = parsed / 2;
            }
        }
        if let Ok(v) = std::env::var(ENV_WARN_INSTANCES) {
            if let Ok(parsed) = v.trim().parse::<u64>() {
                cfg.warn = parsed;
            }
        }
        // warn must not exceed max (when max > 0).
        if cfg.max > 0 && cfg.warn > cfg.max {
            cfg.warn = cfg.max;
        }
        cfg
    }

    /// Garbage-collect rows whose PID is no longer alive (or whose JSON
    /// record is corrupt). Returns the number of rows removed.
    pub fn gc_dead_sessions(&self) -> Result<u64, RegistryError> {
        let entries = list_pid_entries(&self.dir)?;
        let mut removed = 0u64;
        for (pid, row) in entries {
            let alive = row
                .as_ref()
                .is_some_and(|r| self.registered_process_alive(pid, r.process_start));
            if !alive {
                remove_pid_file(&self.dir, pid)?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Count rows currently in the registry directory. Does *not* run GC —
    /// call `gc_dead_sessions` first if you want a live-only count.
    pub fn count_live(&self) -> Result<u64, RegistryError> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(RegistryError::Io(format!("read_dir({:?}): {e}", self.dir))),
        };
        let mut count = 0u64;
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_str()
                .and_then(parse_pid_file_name)
                .is_some()
            {
                count += 1;
            }
        }
        Ok(count)
    }

    /// Decide whether this process may launch given the current row count
    /// and the supplied cap config. Does not insert anything.
    pub fn check_cap(&self, cfg: &CapConfig) -> Result<CapDecision, RegistryError> {
        let count = self.count_live()?;
        Ok(decide_cap(count, cfg))
    }

    /// Insert this process's row. Idempotent: re-registering atomically
    /// replaces the existing file for our PID. Sets the `registered` flag so
    /// `Drop` removes the file on graceful exit.
    pub fn register_self(&self, info: SessionInfo) -> Result<(), RegistryError> {
        let row = SessionRow {
            process_start: if info.pid == std::process::id() {
                crate::process_identity::origin_start(
                    info.pid,
                    crate::process_identity::self_start_time(),
                )
                .unwrap_or_default()
            } else {
                0
            },
            started_unix: info.started_unix,
            backend: info.backend,
            launch_mode: info.launch_mode,
            cwd: info.cwd,
        };
        let bytes = serde_json::to_vec(&row)?;
        write_atomic_json(&self.dir, &pid_file_name(info.pid), &bytes)?;
        self.registered.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Return every row whose PID is currently alive. Used by the
    /// dashboard (issue #190) to surface direct-runner sessions that
    /// never get a `SessionSnapshot` JSON file written for them.
    pub fn list_live(&self) -> Result<Vec<LiveSession>, RegistryError> {
        let mut out = Vec::new();
        for (pid, row) in list_pid_entries(&self.dir)? {
            let Some(row) = row else {
                continue;
            };
            if !self.registered_process_alive(pid, row.process_start) {
                continue;
            }
            out.push(LiveSession {
                pid,
                started_unix: row.started_unix,
                backend: row.backend,
                launch_mode: row.launch_mode,
                cwd: row.cwd,
            });
        }
        Ok(out)
    }

    fn registered_process_alive(&self, pid: u32, start: u64) -> bool {
        self.probe.is_alive(pid)
            && (start == 0
                || crate::process_identity::origin_start(
                    pid,
                    crate::process_identity::start_time_of(pid),
                )
                .is_none_or(|observed| observed == start))
    }

    /// Delete this process's row explicitly (issue #138). Unlike `Drop`,
    /// this is a synchronous, error-reporting deletion the startup/shutdown
    /// helpers can call inside the lockfile's critical section.
    ///
    /// Clears the `registered` flag so a subsequent `Drop` doesn't try to
    /// re-delete and clobber a sibling that happens to inherit our PID
    /// after we exit (POSIX PID reuse).
    pub fn unregister(&self) -> Result<(), RegistryError> {
        remove_pid_file(&self.dir, self.own_pid)?;
        self.registered.store(false, Ordering::SeqCst);
        Ok(())
    }
}

impl Drop for SessionRegistry {
    fn drop(&mut self) {
        // Best-effort: if the row was never inserted, skip the delete so
        // we don't clobber a sibling that happens to share our PID
        // namespace via PID reuse.
        if !self.registered.load(Ordering::SeqCst) {
            return;
        }
        let _ = remove_pid_file(&self.dir, self.own_pid);
    }
}

/// Pure cap-decision function. Split out so unit tests can exercise the
/// branches without needing a directory on disk.
fn decide_cap(count: u64, cfg: &CapConfig) -> CapDecision {
    if cfg.max == CAP_DISABLED {
        return CapDecision::Allow;
    }
    if count >= cfg.max {
        return CapDecision::Refuse(count);
    }
    if cfg.warn > 0 && count >= cfg.warn {
        return CapDecision::Warn(count);
    }
    CapDecision::Allow
}

/// RAII guard for the cross-process session-registry lock (issue #138).
/// The OS releases the advisory lock automatically when the file handle
/// drops (or when the process exits), so Drop is intentionally empty —
/// we just need to keep the `File` alive.
pub struct LockGuard {
    _file: File,
}

/// Acquire the cross-process session-registry advisory lock. Blocks
/// until the lock is exclusive to us; only fails on filesystem errors
/// (missing parent dir we can't create, permission denied, etc.).
///
/// The lock file path comes from `CLUD_SESSION_LOCK` if set, else from
/// the registry path's parent dir + `sessions.lock`. Tests can point both
/// env vars at a tempdir to fully isolate from the host's real registry.
pub fn acquire_lock() -> Result<LockGuard, RegistryError> {
    let path = default_lock_path()?;
    acquire_lock_at(&path)
}

/// Acquire the lock at a specific path. Public for tests; production
/// callers should use `acquire_lock()` so the env override is honored.
pub fn acquire_lock_at(path: &Path) -> Result<LockGuard, RegistryError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| RegistryError::Io(format!("create_dir_all({:?}): {e}", parent)))?;
        }
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|e| RegistryError::Io(format!("open lock {:?}: {e}", path)))?;
    // The lock auto-releases on fd drop or
    // process death, so a crashed `clud` doesn't deadlock siblings.
    FileExt::lock_exclusive_until(
        &file,
        crate::sync::Deadline::after(std::time::Duration::from_secs(3)),
    )
    .map_err(|e| RegistryError::Io(format!("lock_exclusive: {e}")))?;
    Ok(LockGuard { _file: file })
}

/// Resolve the path used for the session-registry advisory lock.
/// `CLUD_SESSION_LOCK` overrides; otherwise we derive it from the DB
/// path's parent dir so both live next to each other.
pub fn default_lock_path() -> Result<PathBuf, RegistryError> {
    if let Some(v) = std::env::var_os(ENV_SESSION_LOCK) {
        return Ok(PathBuf::from(v));
    }
    let db_path = match std::env::var_os(ENV_SESSION_DB) {
        Some(v) => PathBuf::from(v),
        None => default_db_path()?,
    };
    let parent = db_path
        .parent()
        .map(Path::to_path_buf)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("."));
    Ok(parent.join(LOCK_FILE_NAME))
}

/// Result of `run_startup_under_lock`: the cap decision plus a flag for
/// whether `register_self` was called (only true when the decision was
/// Allow or Warn).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartupOutcome {
    pub decision: CapDecision,
    pub registered: bool,
}

/// Run the full startup sequence (gc → cap-check → register) under the
/// cross-process lock. Returns the cap decision plus whether we registered
/// ourselves. Caller (typically `main.rs`) decides what to do with the
/// decision: print a warning, refuse to launch, or proceed.
///
/// On `Refuse(_)` the row is **not** inserted — the caller is supposed
/// to exit, and inserting would inflate the count for the next sibling.
pub fn run_startup_under_lock(
    cfg: &CapConfig,
    info: SessionInfo,
) -> Result<StartupOutcome, RegistryError> {
    let session_cwd = info.cwd.as_deref().map(PathBuf::from);
    let _lock = acquire_lock()?;
    let registry = SessionRegistry::open_default()?;
    let _ = registry.gc_dead_sessions()?;
    let decision = registry.check_cap(cfg)?;
    let mut registered = false;
    if !matches!(decision, CapDecision::Refuse(_)) {
        registry.register_self(info)?;
        // `register_self` sets the `registered` flag, which would tell
        // the registry's `Drop` impl to immediately remove our row. We
        // *want* the row to persist after this function returns so
        // sibling launches can see us in their cap count — cleanup
        // happens later in `run_shutdown_under_lock`. Clear the flag
        // here to disarm Drop.
        registry.registered.store(false, Ordering::SeqCst);
        registered = true;
    }
    drop(registry);
    drop(_lock);
    if let (true, Some(cwd)) = (registered, session_cwd) {
        crate::daemon::record_worktree_session(&cwd);
    }
    Ok(StartupOutcome {
        decision,
        registered,
    })
}

/// Inspect registrations before startup or dashboard GC can discard stale rows.
pub(crate) fn recorded_identities(
) -> Result<Vec<crate::process_identity::ProcessIdentity>, RegistryError> {
    let path =
        std::env::var_os(ENV_SESSION_DB).map_or_else(default_db_path, |v| Ok(PathBuf::from(v)))?;
    let dir = storage_dir_for(&path);
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut identities = Vec::new();
    for (pid, row) in list_pid_entries(&dir)? {
        let Some(row) = row else {
            continue;
        };
        identities.push(crate::process_identity::ProcessIdentity::new(
            pid,
            row.process_start,
        ));
    }
    Ok(identities)
}

/// List every live session row from the per-PID JSON registry. Used by the
/// dashboard (issue #190) to surface direct-runner sessions alongside
/// daemon-spawned ones. Performs a GC pass first so dead rows don't appear
/// in the UI.
///
/// Returns an empty `Vec` (not an error) when the registry directory does
/// not yet exist — that just means no `clud` has ever started, so there
/// can be no live sessions. Crucially, this also keeps unit-test calls
/// from materializing files in the user's state dir when they merely
/// exercise the dashboard's state-aggregation code.
pub fn list_live_sessions_under_lock() -> Result<Vec<LiveSession>, RegistryError> {
    let db_path = match std::env::var_os(ENV_SESSION_DB) {
        Some(v) => PathBuf::from(v),
        None => default_db_path()?,
    };
    if !storage_dir_for(&db_path).is_dir() {
        return Ok(Vec::new());
    }
    let _lock = acquire_lock()?;
    let registry = SessionRegistry::open_default()?;
    let _ = registry.gc_dead_sessions();
    let out = registry.list_live()?;
    drop(registry);
    drop(_lock);
    Ok(out)
}

/// Run the shutdown sequence (remove own row) under the cross-process lock.
/// Best-effort: if anything fails we return the error and the next startup's
/// GC pass will clean the row.
pub fn run_shutdown_under_lock() -> Result<(), RegistryError> {
    note_current_worktree_session();
    let (lock_path, db_path) = shutdown_paths()?;
    run_shutdown_under_lock_at(&lock_path, &db_path)
}

/// How long process exit may wait on the best-effort row removal.
///
/// Issue #1660: exit waits at most this long and then leaves; the next
/// startup's GC removes any leftover row of a dead PID.
pub const SHUTDOWN_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

/// `run_shutdown_under_lock`, but returns after `budget` even if the lock
/// is still contended. Paths are resolved before the thread starts so an
/// abandoned worker never re-reads the environment after the caller moved on.
pub fn run_shutdown_under_lock_bounded(budget: std::time::Duration) -> Result<(), RegistryError> {
    let (lock_path, db_path) = shutdown_paths()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("clud-session-unregister".into())
        .spawn(move || {
            note_current_worktree_session();
            let _ = tx.send(run_shutdown_under_lock_at(&lock_path, &db_path));
        })
        .map_err(|e| RegistryError::Io(format!("spawn unregister thread: {e}")))?;
    match rx.recv_timeout(budget) {
        Ok(result) => result,
        Err(_) => Err(RegistryError::Io(format!(
            "session unregister exceeded {budget:?}; leaving the row for the next GC"
        ))),
    }
}

fn note_current_worktree_session() {
    if let Ok(cwd) = std::env::current_dir() {
        crate::daemon::record_worktree_session(&cwd);
    }
}

fn shutdown_paths() -> Result<(PathBuf, PathBuf), RegistryError> {
    let lock_path = default_lock_path()?;
    let db_path = match std::env::var_os(ENV_SESSION_DB) {
        Some(v) => PathBuf::from(v),
        None => default_db_path()?,
    };
    Ok((lock_path, db_path))
}

fn run_shutdown_under_lock_at(lock_path: &Path, db_path: &Path) -> Result<(), RegistryError> {
    let _lock = acquire_lock_at(lock_path)?;
    let registry = SessionRegistry::open_at(db_path)?;
    registry.unregister()?;
    drop(registry);
    drop(_lock);
    Ok(())
}

/// Resolve the OS-default registry path. `%LOCALAPPDATA%\clud\sessions` on
/// Windows; `$XDG_STATE_HOME/clud/sessions` (or
/// `~/.local/state/clud/sessions`) on POSIX.
fn default_db_path() -> Result<PathBuf, RegistryError> {
    if crate::platform::host::WINDOWS {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let mut p = PathBuf::from(local);
            p.push("clud");
            p.push(DEFAULT_STORE_DIR);
            return Ok(p);
        }
        // Fallback: %USERPROFILE%\AppData\Local\clud\sessions
        if let Some(home) = crate::home::user_home() {
            let mut p = home;
            p.push("AppData");
            p.push("Local");
            p.push("clud");
            p.push(DEFAULT_STORE_DIR);
            return Ok(p);
        }
    } else {
        if let Some(state) = std::env::var_os("XDG_STATE_HOME") {
            if !state.is_empty() {
                let mut p = PathBuf::from(state);
                p.push("clud");
                p.push(DEFAULT_STORE_DIR);
                return Ok(p);
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            let mut p = PathBuf::from(home);
            p.push(".local");
            p.push("state");
            p.push("clud");
            p.push(DEFAULT_STORE_DIR);
            return Ok(p);
        }
    }
    Err(RegistryError::NoDefaultPath)
}

#[cfg(test)]
#[path = "session_registry_tests.rs"]
mod tests;
