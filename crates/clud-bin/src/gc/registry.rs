use std::ffi::OsStr;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};

use crate::sqlite_open::{
    describe_sqlite_error, is_absent_empty_or_sqlite, open_wal_read_write, WalReadWriteConn,
    DEFAULT_BUSY_TIMEOUT,
};
use crate::sync::{Deadline, Mutex, MutexGuard};

/// Env-var override for the DB path. Mirrors `CLUD_SESSION_DB` in
/// `session_registry.rs`. Tests set this to a tempdir.
pub const ENV_DATA_DB: &str = "CLUD_DATA_DB";

const DATA_DB_FILE: &str = "data.sqlite3";
const LEGACY_REDB_LOCK: &str = "data.redb.lock";

#[cfg(test)]
const META_SCHEMA_VERSION: &str = "schema_version";
const META_NEXT_ID: &str = "next_id";

pub const WORKTREE_KIND: &str = "worktree";
pub const EXTERN_REPO_KIND: &str = "extern-repo";
pub const SIBLING_CLONE_KIND: &str = "sibling-clone";

const LOCK_BUDGET: Duration = Duration::from_secs(30);

const SCHEMA_DDL: &str = "
CREATE TABLE IF NOT EXISTS tracked_entries (
    kind TEXT NOT NULL,
    path TEXT NOT NULL,
    id INTEGER NOT NULL,
    repo_root TEXT,
    branch TEXT,
    agent_id TEXT,
    created_unix INTEGER NOT NULL,
    PRIMARY KEY (kind, path)
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_tracked_entries_id
    ON tracked_entries (id);
CREATE INDEX IF NOT EXISTS idx_tracked_entries_created_unix
    ON tracked_entries (created_unix);

CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value INTEGER NOT NULL
);
INSERT OR IGNORE INTO meta (key, value) VALUES ('schema_version', 1);
INSERT OR IGNORE INTO meta (key, value) VALUES ('next_id', 1);

CREATE TABLE IF NOT EXISTS repo_visits (
    repo_root TEXT PRIMARY KEY,
    last_visited_unix INTEGER NOT NULL,
    run_count INTEGER NOT NULL,
    last_cwd TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_repo_visits_last_visited
    ON repo_visits (last_visited_unix DESC);

CREATE TABLE IF NOT EXISTS created_entries (
    session_id TEXT NOT NULL,
    path TEXT NOT NULL,
    entry_json BLOB NOT NULL,
    created_unix INTEGER NOT NULL,
    PRIMARY KEY (session_id, path)
);
CREATE INDEX IF NOT EXISTS idx_created_entries_created_unix
    ON created_entries (created_unix);

CREATE TABLE IF NOT EXISTS terminal_sessions (
    token TEXT PRIMARY KEY,
    binding_json BLOB NOT NULL,
    updated_unix INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_terminal_sessions_updated_unix
    ON terminal_sessions (updated_unix DESC);
";

/// Errors surfaced by `gc`. Narrow on purpose — the CLI handlers
/// stringify these and log; nothing branches on the variant.
#[derive(Debug, thiserror::Error)]
pub enum GcError {
    #[error("no default clud data-db path could be resolved")]
    NoDefaultPath,
    #[error("gc i/o error: {0}")]
    Io(String),
    #[error("gc db error: {0}")]
    Sql(String),
}

impl From<rusqlite::Error> for GcError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(describe_sqlite_error(&error))
    }
}

impl From<serde_json::Error> for GcError {
    fn from(e: serde_json::Error) -> Self {
        Self::Sql(format!("serde: {e}"))
    }
}

/// One entry from the `tracked_entries` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedEntry {
    pub id: i64,
    pub kind: String,
    pub path: String,
    pub repo_root: Option<String>,
    pub branch: Option<String>,
    pub agent_id: Option<String>,
    pub created_unix: i64,
}

/// Inputs for `insert_if_new`. `now_unix` is used as `created_unix` on
/// first insertion; a no-op repeat insertion leaves the original row
/// (and its `created_unix`) untouched.
#[derive(Debug, Clone)]
pub struct InsertInput {
    pub kind: String,
    pub path: String,
    pub repo_root: Option<String>,
    pub branch: Option<String>,
    pub agent_id: Option<String>,
    pub now_unix: i64,
}

/// One row from the `repo_visits` table. Public so the daemon HTTP
/// handler and `clud ui` JSON output can serialize it directly.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoVisit {
    pub repo_root: String,
    pub last_visited_unix: i64,
    pub run_count: u64,
    pub last_cwd: String,
}

/// Whether a creation-ledger row records a directory or a single file
/// (DD-135's hybrid granularity, #1666).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CreatedKind {
    /// clud created the directory: everything under it is the session's.
    Dir,
    /// clud created only this file, inside a directory it did not create.
    File,
}

impl CreatedKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dir => "dir",
            Self::File => "file",
        }
    }
}

/// One creation-ledger row (the `created` row kind, #1666): a path a clud
/// helper created for `session_id`, with the identity it had at creation.
/// `dev`/`ino`/`uid` are `None` where the platform has no stable identity
/// available without new unsafe code (Windows); `safe-rm` then refuses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CreatedEntry {
    pub session_id: String,
    /// Canonical absolute path.
    pub path: String,
    pub kind: CreatedKind,
    /// The creating role (`agent`, `grind-editor`, ...).
    pub role: String,
    pub created_unix: i64,
    #[serde(default)]
    pub dev: Option<u64>,
    #[serde(default)]
    pub ino: Option<u64>,
    #[serde(default)]
    pub uid: Option<u32>,
}

/// Optional terminal & compositor placement coordinates captured alongside a
/// resurrect binding (#3286, #3580).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TerminalHint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kitty_window_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kitty_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_window_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_group: Option<String>,
}

fn merge_option<T: Clone>(dst: &mut Option<T>, src: &Option<T>) {
    if src.is_some() {
        dst.clone_from(src);
    }
}

impl TerminalHint {
    /// Returns `true` when every optional coordinate field is `None`.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.kitty_window_id.is_none()
            && self.kitty_pid.is_none()
            && self.pane_tag.is_none()
            && self.desktop_id.is_none()
            && self.desktop_name.is_none()
            && self.output_name.is_none()
            && self.os_window_id.is_none()
            && self.workspace_group.is_none()
    }

    /// Overlay non-`None` fields from `incoming` onto `self`, preserving any
    /// existing fields where `incoming` is `None`.
    pub fn merge_from(&mut self, incoming: &Self) {
        merge_option(&mut self.kitty_window_id, &incoming.kitty_window_id);
        merge_option(&mut self.kitty_pid, &incoming.kitty_pid);
        merge_option(&mut self.pane_tag, &incoming.pane_tag);
        merge_option(&mut self.desktop_id, &incoming.desktop_id);
        merge_option(&mut self.desktop_name, &incoming.desktop_name);
        merge_option(&mut self.output_name, &incoming.output_name);
        merge_option(&mut self.os_window_id, &incoming.os_window_id);
        merge_option(&mut self.workspace_group, &incoming.workspace_group);
    }

    /// Merge an optional existing hint with an optional incoming hint. Non-`None`
    /// incoming fields win while `None` incoming fields preserve existing ones.
    /// Returns `None` when the merged hint has no populated fields.
    #[must_use]
    pub fn merged(existing: Option<&Self>, incoming: Option<&Self>) -> Option<Self> {
        let mut out = existing.cloned().unwrap_or_default();
        if let Some(inc) = incoming {
            out.merge_from(inc);
        }
        (!out.is_empty()).then_some(out)
    }
}

/// One row from the `terminal_sessions` table (#3286): binds a stable terminal
/// resurrect token to the exact harness, provider, model, cwd, and backend
/// conversation/session ID.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TerminalSessionBinding {
    pub token: String,
    pub harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default)]
    pub safe: bool,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_hint: Option<TerminalHint>,
    pub created_unix: i64,
    pub updated_unix: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pid: Option<u32>,
}

/// SQLite WAL-backed registry of tracked entries, repo visits, creation
/// ledger rows, and terminal resurrect bindings (#3412, RUST-036 / RUST-039).
///
/// Owns one long-lived `WalReadWriteConn` opened through `crate::sqlite_open`,
/// serialized in-process by `crate::sync::Mutex` so the daemon worker owns a
/// single connection for its lifetime and direct fallback callers coordinate
/// cleanly through SQLite WAL + `BEGIN IMMEDIATE` + jittered busy retry.
pub struct Registry {
    conn: Mutex<WalReadWriteConn>,
    busy_timeout: Duration,
    #[cfg(test)]
    insert_write_transactions: AtomicUsize,
}

fn prepare_legacy_redb(path: &Path) {
    if path.file_name() == Some(OsStr::new(DATA_DB_FILE)) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::remove_file(parent.join(LEGACY_REDB_LOCK));
        }
    }
    if !is_absent_empty_or_sqlite(path) {
        let mut backup = path.as_os_str().to_os_string();
        backup.push(".legacy-redb");
        let backup_path = PathBuf::from(backup);
        if !backup_path.exists() {
            if std::fs::rename(path, &backup_path).is_err() {
                let _ = std::fs::remove_file(path);
            }
        } else {
            let _ = std::fs::remove_file(path);
        }
        let mut lock = path.as_os_str().to_os_string();
        lock.push(".lock");
        let _ = std::fs::remove_file(PathBuf::from(lock));
    }
}

fn row_to_tracked(row: &rusqlite::Row<'_>) -> rusqlite::Result<TrackedEntry> {
    Ok(TrackedEntry {
        id: row.get(0)?,
        kind: row.get(1)?,
        path: row.get(2)?,
        repo_root: row.get(3)?,
        branch: row.get(4)?,
        agent_id: row.get(5)?,
        created_unix: row.get(6)?,
    })
}

fn merge_terminal_binding(
    existing: Option<TerminalSessionBinding>,
    binding: &TerminalSessionBinding,
) -> (bool, TerminalSessionBinding) {
    let mut merged = binding.clone();
    merged.terminal_hint = merged.terminal_hint.filter(|hint| !hint.is_empty());
    let Some(prev) = existing else {
        return (true, merged);
    };
    merged.created_unix = prev.created_unix.min(merged.created_unix);
    if merged.conversation_id.is_none() && prev.harness == merged.harness && prev.cwd == merged.cwd
    {
        merged.conversation_id = prev.conversation_id;
    }
    if merged.title.is_none() {
        merged.title = prev.title;
    }
    merged.terminal_hint =
        TerminalHint::merged(prev.terminal_hint.as_ref(), merged.terminal_hint.as_ref());
    if merged.provider.is_none() && prev.harness == merged.harness {
        merged.provider = prev.provider;
    }
    if merged.model.is_none() && prev.harness == merged.harness {
        merged.model = prev.model;
    }
    if merged.effort.is_none() && prev.harness == merged.harness {
        merged.effort = prev.effort;
    }
    (false, merged)
}

fn apply_terminal_hint_in_tx(
    tx: &Transaction<'_>,
    token: &str,
    hint: &TerminalHint,
    updated_unix: i64,
) -> rusqlite::Result<bool> {
    let Some(raw) = tx
        .query_row(
            "SELECT binding_json FROM terminal_sessions WHERE token = ?1",
            [token],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()?
    else {
        return Ok(false);
    };
    let Ok(mut row) = serde_json::from_slice::<TerminalSessionBinding>(&raw) else {
        return Ok(false);
    };
    row.terminal_hint = TerminalHint::merged(row.terminal_hint.as_ref(), Some(hint));
    row.updated_unix = row.updated_unix.max(updated_unix);
    let bytes = serde_json::to_vec(&row)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    tx.execute(
        "UPDATE terminal_sessions SET binding_json = ?2, updated_unix = ?3 WHERE token = ?1",
        rusqlite::params![token, bytes.as_slice(), row.updated_unix],
    )?;
    Ok(true)
}

fn merge_conversation_update(
    existing: Option<TerminalSessionBinding>,
    token: &str,
    conversation_id: &str,
    cwd: Option<&str>,
    harness: Option<&str>,
    title: Option<&str>,
    now_unix: i64,
) -> (bool, TerminalSessionBinding) {
    match existing {
        Some(mut prev) => {
            prev.conversation_id = Some(conversation_id.to_string());
            if let Some(new_cwd) = cwd.filter(|c| !c.trim().is_empty()) {
                if prev.cwd.is_empty() {
                    prev.cwd = new_cwd.to_string();
                }
            }
            if let Some(new_title) = title.filter(|t| !t.trim().is_empty()) {
                prev.title = Some(new_title.to_string());
            }
            if prev.harness.is_empty() {
                if let Some(h) = harness.filter(|h| !h.trim().is_empty()) {
                    prev.harness = h.to_string();
                }
            }
            prev.updated_unix = prev.updated_unix.max(now_unix);
            (false, prev)
        }
        None => (
            true,
            TerminalSessionBinding {
                token: token.to_string(),
                harness: harness.unwrap_or("antigravity").to_string(),
                provider: None,
                model: None,
                effort: None,
                safe: false,
                cwd: cwd.unwrap_or_default().to_string(),
                conversation_id: Some(conversation_id.to_string()),
                title: title.map(str::to_string),
                terminal_hint: None,
                created_unix: now_unix,
                updated_unix: now_unix,
                last_pid: None,
            },
        ),
    }
}

fn mint_next_id(tx: &Transaction<'_>) -> rusqlite::Result<i64> {
    let cur: i64 = tx
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [META_NEXT_ID],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(1);
    tx.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        rusqlite::params![META_NEXT_ID, cur + 1],
    )?;
    Ok(cur)
}

impl Registry {
    /// Open at the default path (honors `CLUD_DATA_DB`).
    pub fn open_default() -> Result<Self, GcError> {
        let path = match std::env::var_os(ENV_DATA_DB) {
            Some(v) => PathBuf::from(v),
            None => default_data_db_path()?,
        };
        Self::open_at(&path)
    }

    /// Open the registry at `path`, creating parent dirs + bootstrapping
    /// the SQLite WAL schema if needed.
    pub fn open_at(path: &Path) -> Result<Self, GcError> {
        Self::open_at_with_timeout(path, DEFAULT_BUSY_TIMEOUT)
    }

    /// Open the registry at `path` with an explicit SQLite busy timeout.
    pub fn open_at_with_timeout(path: &Path, busy_timeout: Duration) -> Result<Self, GcError> {
        prepare_legacy_redb(path);
        let conn = open_wal_read_write(path, busy_timeout, SCHEMA_DDL).map_err(GcError::Sql)?;
        Ok(Self {
            conn: Mutex::new(conn),
            busy_timeout,
            #[cfg(test)]
            insert_write_transactions: AtomicUsize::new(0),
        })
    }

    fn lock_conn(&self) -> Result<MutexGuard<'_, WalReadWriteConn>, GcError> {
        let budget = self.busy_timeout.max(LOCK_BUDGET);
        self.conn
            .lock_for(Deadline::after(budget), budget)
            .map_err(|e| GcError::Io(e.to_string()))
    }

    /// Issue #183: upsert one `repo_visits` row. `repo_root` is the key.
    /// On first call inserts `{last_visited_unix, run_count: 1, last_cwd}`;
    /// subsequent calls bump `run_count` and overwrite `last_visited_unix`
    /// and `last_cwd`.
    pub fn record_repo_visit(
        &self,
        repo_root: &str,
        cwd: &str,
        now_unix: i64,
    ) -> Result<(), GcError> {
        let conn = self.lock_conn()?;
        conn.write_txn(self.busy_timeout, |tx| {
            tx.execute(
                "INSERT INTO repo_visits (repo_root, last_visited_unix, run_count, last_cwd)
                 VALUES (?1, ?2, 1, ?3)
                 ON CONFLICT(repo_root) DO UPDATE SET
                    last_visited_unix = excluded.last_visited_unix,
                    run_count = repo_visits.run_count + 1,
                    last_cwd = excluded.last_cwd",
                rusqlite::params![repo_root, now_unix, cwd],
            )?;
            Ok(())
        })?;
        Ok(())
    }

    /// Issue #2103: register a repo the `git`/`gh` shim saw. Inserts a row
    /// with `run_count` 0 when the repo is new and leaves an existing row
    /// alone, so a shim call never counts as a `clud` launch. Returns
    /// whether a row was inserted.
    pub fn note_repo(&self, repo_root: &str, cwd: &str, now_unix: i64) -> Result<bool, GcError> {
        let conn = self.lock_conn()?;
        let inserted = conn.write_txn(self.busy_timeout, |tx| {
            let changed = tx.execute(
                "INSERT OR IGNORE INTO repo_visits
                    (repo_root, last_visited_unix, run_count, last_cwd)
                 VALUES (?1, ?2, 0, ?3)",
                rusqlite::params![repo_root, now_unix, cwd],
            )?;
            Ok(changed > 0)
        })?;
        Ok(inserted)
    }

    /// Issue #183: return every `repo_visits` row, newest first.
    pub fn list_repo_visits(&self) -> Result<Vec<RepoVisit>, GcError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT repo_root, last_visited_unix, run_count, last_cwd
             FROM repo_visits
             ORDER BY last_visited_unix DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(RepoVisit {
                repo_root: row.get(0)?,
                last_visited_unix: row.get(1)?,
                run_count: row.get(2)?,
                last_cwd: row.get(3)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(GcError::from)
    }

    /// #1666: record (or replace) one creation-ledger row. A later create of
    /// the same path in the same session carries the new identity, so the
    /// row is overwritten. Returns `true` when no row existed before.
    pub fn insert_created(&self, entry: &CreatedEntry) -> Result<bool, GcError> {
        let bytes = serde_json::to_vec(entry)?;
        let conn = self.lock_conn()?;
        let fresh = conn.write_txn(self.busy_timeout, |tx| {
            let existed: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM created_entries WHERE session_id = ?1 AND path = ?2",
                    rusqlite::params![entry.session_id.as_str(), entry.path.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            tx.execute(
                "INSERT INTO created_entries (session_id, path, entry_json, created_unix)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(session_id, path) DO UPDATE SET
                    entry_json = excluded.entry_json,
                    created_unix = excluded.created_unix",
                rusqlite::params![
                    entry.session_id.as_str(),
                    entry.path.as_str(),
                    bytes.as_slice(),
                    entry.created_unix
                ],
            )?;
            Ok(existed.is_none())
        })?;
        Ok(fresh)
    }

    /// #1666: the session's ledger rows that name `path` (a file or directory
    /// row with that exact path) or contain it (a directory row above it).
    pub fn query_created(
        &self,
        session_id: &str,
        path: &str,
    ) -> Result<Vec<CreatedEntry>, GcError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare_cached("SELECT path, entry_json FROM created_entries WHERE session_id = ?1")?;
        let rows = stmt
            .query_map([session_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let target = Path::new(path);
        let mut out = Vec::new();
        for (recorded, bytes) in rows {
            if recorded.is_empty() || !target.starts_with(&recorded) {
                continue;
            }
            let row: CreatedEntry = serde_json::from_slice(&bytes)?;
            if row.kind == CreatedKind::File && Path::new(&row.path) != target {
                continue;
            }
            out.push(row);
        }
        Ok(out)
    }

    /// #1666: drop ledger rows created before `cutoff`, with the session's
    /// other GC state. Returns how many were removed.
    pub fn expire_created(&self, cutoff: i64) -> Result<usize, GcError> {
        let conn = self.lock_conn()?;
        let removed = conn.write_txn(self.busy_timeout, |tx| {
            tx.execute(
                "DELETE FROM created_entries WHERE created_unix < ?1",
                [cutoff],
            )
        })?;
        Ok(removed)
    }

    /// #3286: upsert one `terminal_sessions` binding keyed by `binding.token`.
    /// Preserves the original `created_unix` and merges optional metadata
    /// (`conversation_id`, `title`, `terminal_hint`, `provider`, `model`,
    /// `effort`) when an existing row is updated. Returns `true` on fresh insert.
    pub fn upsert_terminal_session(
        &self,
        binding: &TerminalSessionBinding,
    ) -> Result<bool, GcError> {
        let conn = self.lock_conn()?;
        let inserted = conn.write_txn(self.busy_timeout, |tx| {
            let existing = tx
                .query_row(
                    "SELECT binding_json FROM terminal_sessions WHERE token = ?1",
                    [binding.token.as_str()],
                    |row| row.get::<_, Vec<u8>>(0),
                )
                .optional()?
                .and_then(|raw| serde_json::from_slice::<TerminalSessionBinding>(&raw).ok());
            let (fresh, merged) = merge_terminal_binding(existing, binding);
            let bytes = serde_json::to_vec(&merged)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            tx.execute(
                "INSERT INTO terminal_sessions (token, binding_json, updated_unix)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(token) DO UPDATE SET
                    binding_json = excluded.binding_json,
                    updated_unix = excluded.updated_unix",
                rusqlite::params![
                    binding.token.as_str(),
                    bytes.as_slice(),
                    merged.updated_unix
                ],
            )?;
            Ok(fresh)
        })?;
        Ok(inserted)
    }

    /// #3286: hook-time live update of the backend `conversation_id` for
    /// `token`. Never clobbers an existing row's `harness`, `provider`,
    /// `model`, `effort`, `safe`, or `terminal_hint`. If no row exists yet,
    /// creates a minimal binding so crash recovery still has the exact ID.
    pub fn update_terminal_session_conversation(
        &self,
        token: &str,
        conversation_id: &str,
        cwd: Option<&str>,
        harness: Option<&str>,
        title: Option<&str>,
        now_unix: i64,
    ) -> Result<bool, GcError> {
        let conn = self.lock_conn()?;
        let inserted = conn.write_txn(self.busy_timeout, |tx| {
            let existing = tx
                .query_row(
                    "SELECT binding_json FROM terminal_sessions WHERE token = ?1",
                    [token],
                    |row| row.get::<_, Vec<u8>>(0),
                )
                .optional()?
                .and_then(|raw| serde_json::from_slice::<TerminalSessionBinding>(&raw).ok());
            let (fresh, row) = merge_conversation_update(
                existing,
                token,
                conversation_id,
                cwd,
                harness,
                title,
                now_unix,
            );
            let bytes = serde_json::to_vec(&row)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            tx.execute(
                "INSERT INTO terminal_sessions (token, binding_json, updated_unix)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(token) DO UPDATE SET
                    binding_json = excluded.binding_json,
                    updated_unix = excluded.updated_unix",
                rusqlite::params![token, bytes.as_slice(), row.updated_unix],
            )?;
            Ok(fresh)
        })?;
        Ok(inserted)
    }

    /// #3580: merge `hint` into an existing `terminal_sessions` binding keyed by
    /// `token`. Non-`None` incoming fields override stored fields while `None`
    /// fields preserve existing values. Returns `Ok(false)` if `token` does not
    /// exist.
    pub fn update_terminal_session_hint(
        &self,
        token: &str,
        hint: &TerminalHint,
        updated_unix: i64,
    ) -> Result<bool, GcError> {
        let conn = self.lock_conn()?;
        let updated = conn.write_txn(self.busy_timeout, |tx| {
            apply_terminal_hint_in_tx(tx, token, hint, updated_unix)
        })?;
        Ok(updated)
    }

    /// #3580: merge terminal/compositor placement hints for multiple tokens in
    /// one SQLite WAL write transaction. Unknown tokens are ignored cleanly
    /// without failing the batch. Returns the count of distinct existing
    /// bindings updated.
    pub fn update_terminal_session_hints_batch(
        &self,
        updates: &[(String, TerminalHint)],
        updated_unix: i64,
    ) -> Result<usize, GcError> {
        if updates.is_empty() {
            return Ok(0);
        }
        let conn = self.lock_conn()?;
        let updated = conn.write_txn(self.busy_timeout, |tx| {
            let mut updated_tokens = std::collections::HashSet::new();
            for (token, hint) in updates {
                if apply_terminal_hint_in_tx(tx, token, hint, updated_unix)? {
                    updated_tokens.insert(token.as_str());
                }
            }
            Ok(updated_tokens.len())
        })?;
        Ok(updated)
    }

    /// #3286: look up one `terminal_sessions` binding by `token`.
    pub fn get_terminal_session(
        &self,
        token: &str,
    ) -> Result<Option<TerminalSessionBinding>, GcError> {
        let conn = self.lock_conn()?;
        let raw: Option<Vec<u8>> = conn
            .query_row(
                "SELECT binding_json FROM terminal_sessions WHERE token = ?1",
                [token],
                |row| row.get(0),
            )
            .optional()?;
        let Some(bytes) = raw else {
            return Ok(None);
        };
        let row: TerminalSessionBinding = serde_json::from_slice(&bytes)?;
        Ok(Some(row))
    }

    /// #3286: list every `terminal_sessions` binding, newest activity first.
    /// Tolerates corrupt rows by skipping them so a single bad entry cannot
    /// wedge `clud resurrect list`.
    pub fn list_terminal_sessions(&self) -> Result<Vec<TerminalSessionBinding>, GcError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT binding_json FROM terminal_sessions ORDER BY updated_unix DESC, token ASC",
        )?;
        let raw_rows = stmt
            .query_map([], |row| row.get::<_, Vec<u8>>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut out = Vec::new();
        for bytes in raw_rows {
            if let Ok(row) = serde_json::from_slice::<TerminalSessionBinding>(&bytes) {
                out.push(row);
            }
        }
        out.sort_by(|a, b| {
            b.updated_unix
                .cmp(&a.updated_unix)
                .then_with(|| a.token.cmp(&b.token))
        });
        Ok(out)
    }

    /// #3286: prune `terminal_sessions` bindings whose `updated_unix < cutoff`
    /// (plus any corrupt unparseable rows so `clud resurrect gc` self-heals).
    /// Returns the number of rows removed.
    pub fn gc_terminal_sessions(&self, cutoff: i64) -> Result<usize, GcError> {
        let conn = self.lock_conn()?;
        let removed = conn.write_txn(self.busy_timeout, |tx| {
            let stale = {
                let mut stmt =
                    tx.prepare_cached("SELECT token, binding_json FROM terminal_sessions")?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let mut stale = Vec::new();
                for (token, bytes) in rows {
                    let should_prune =
                        match serde_json::from_slice::<TerminalSessionBinding>(&bytes) {
                            Ok(row) => row.updated_unix < cutoff,
                            Err(_) => true,
                        };
                    if should_prune {
                        stale.push(token);
                    }
                }
                stale
            };
            let mut del = tx.prepare_cached("DELETE FROM terminal_sessions WHERE token = ?1")?;
            for token in &stale {
                del.execute([token.as_str()])?;
            }
            Ok(stale.len())
        })?;
        Ok(removed)
    }

    /// Insert a new entry keyed by `(kind, path)`. **No-op if a row with
    /// the same `(kind, path)` already exists** — the existing row is
    /// left exactly as-is (no field updates, no write). This is the
    /// watcher-friendly contract: repeated reconciliation passes must avoid
    /// pure write churn.
    /// Returns `true` when a row was inserted and `false` when it already
    /// existed, so callers can avoid recording no-op mutations.
    pub fn insert_if_new(&self, input: &InsertInput) -> Result<bool, GcError> {
        if registry_has_entry(self, &input.kind, &input.path)? {
            return Ok(false);
        }
        #[cfg(test)]
        self.insert_write_transactions
            .fetch_add(1, Ordering::Relaxed);
        let conn = self.lock_conn()?;
        let inserted = conn.write_txn(self.busy_timeout, |tx| {
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM tracked_entries WHERE kind = ?1 AND path = ?2",
                    rusqlite::params![input.kind.as_str(), input.path.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            if exists.is_some() {
                return Ok(false);
            }
            let id = mint_next_id(tx)?;
            tx.execute(
                "INSERT INTO tracked_entries
                    (kind, path, id, repo_root, branch, agent_id, created_unix)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    input.kind.as_str(),
                    input.path.as_str(),
                    id,
                    input.repo_root.as_deref(),
                    input.branch.as_deref(),
                    input.agent_id.as_deref(),
                    input.now_unix
                ],
            )?;
            Ok(true)
        })?;
        Ok(inserted)
    }

    #[cfg(test)]
    pub(in crate::gc) fn insert_write_transactions(&self) -> usize {
        self.insert_write_transactions.load(Ordering::Relaxed)
    }

    /// Return every row, newest first. Optionally filter by kind.
    pub fn list(&self, filter_kind: Option<&str>) -> Result<Vec<TrackedEntry>, GcError> {
        let mut rows = self.collect_all(filter_kind)?;
        rows.sort_by_key(|row| std::cmp::Reverse(row.created_unix));
        Ok(rows)
    }

    /// Fetch rows whose `created_unix` is strictly less than `cutoff`.
    /// Optionally filter by kind. Sorted ascending by `created_unix` so
    /// purge processes the oldest rows first.
    pub fn select_older_than(
        &self,
        cutoff: i64,
        filter_kind: Option<&str>,
    ) -> Result<Vec<TrackedEntry>, GcError> {
        let mut rows = self.collect_all(filter_kind)?;
        rows.retain(|r| r.created_unix < cutoff);
        rows.sort_by_key(|row| row.created_unix);
        Ok(rows)
    }

    /// Delete a single entry by id (idempotent).
    pub fn delete(&self, id: i64) -> Result<(), GcError> {
        let conn = self.lock_conn()?;
        conn.write_txn(self.busy_timeout, |tx| {
            tx.execute("DELETE FROM tracked_entries WHERE id = ?1", [id])?;
            Ok(())
        })?;
        Ok(())
    }

    /// Count rows. Mostly for tests.
    pub fn count(&self) -> Result<u64, GcError> {
        let conn = self.lock_conn()?;
        let count: u64 =
            conn.query_row("SELECT COUNT(*) FROM tracked_entries", [], |row| row.get(0))?;
        Ok(count)
    }

    fn collect_all(&self, filter_kind: Option<&str>) -> Result<Vec<TrackedEntry>, GcError> {
        let conn = self.lock_conn()?;
        match filter_kind {
            Some(kind) => {
                let mut stmt = conn.prepare_cached(
                    "SELECT id, kind, path, repo_root, branch, agent_id, created_unix
                     FROM tracked_entries
                     WHERE kind = ?1",
                )?;
                let rows = stmt.query_map([kind], row_to_tracked)?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(GcError::from)
            }
            None => {
                let mut stmt = conn.prepare_cached(
                    "SELECT id, kind, path, repo_root, branch, agent_id, created_unix
                     FROM tracked_entries",
                )?;
                let rows = stmt.query_map([], row_to_tracked)?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(GcError::from)
            }
        }
    }
}

/// Resolve the default DB path: `~/.clud/data.sqlite3`. `CLUD_DATA_DB`
/// overrides.
pub fn default_data_db_path() -> Result<PathBuf, GcError> {
    let home = crate::home::user_home().ok_or(GcError::NoDefaultPath)?;
    Ok(home.join(".clud").join(DATA_DB_FILE))
}

pub(in crate::gc) fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(in crate::gc) fn registry_has_entry(
    registry: &Registry,
    kind: &str,
    path: &str,
) -> Result<bool, GcError> {
    let conn = registry.lock_conn()?;
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM tracked_entries WHERE kind = ?1 AND path = ?2",
            rusqlite::params![kind, path],
            |row| row.get(0),
        )
        .optional()?;
    Ok(exists.is_some())
}

#[cfg(test)]
pub(in crate::gc) fn schema_version(registry: &Registry) -> Result<u64, GcError> {
    let conn = registry.lock_conn()?;
    let v: u64 = conn.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        [META_SCHEMA_VERSION],
        |row| row.get(0),
    )?;
    Ok(v)
}

#[cfg(test)]
mod terminal_hint_tests {
    use super::*;

    fn test_binding(
        token: &str,
        hint: Option<TerminalHint>,
        updated_unix: i64,
    ) -> TerminalSessionBinding {
        TerminalSessionBinding {
            token: token.to_string(),
            harness: "claude".to_string(),
            provider: Some("claude".to_string()),
            model: Some("opus".to_string()),
            effort: None,
            safe: false,
            cwd: "/tmp/proj".to_string(),
            conversation_id: Some("conv-1".to_string()),
            title: Some("Work".to_string()),
            terminal_hint: hint,
            created_unix: 1_000,
            updated_unix,
            last_pid: Some(1234),
        }
    }

    #[test]
    fn issue_3580_legacy_terminal_hint_json_deserializes_with_none_defaults() {
        let legacy = r#"{"kitty_window_id":"12","kitty_pid":5173,"pane_tag":"pane-a"}"#;
        let hint: TerminalHint = serde_json::from_str(legacy).expect("legacy json must parse");
        assert_eq!(hint.kitty_window_id.as_deref(), Some("12"));
        assert_eq!(hint.kitty_pid, Some(5173));
        assert_eq!(hint.pane_tag.as_deref(), Some("pane-a"));
        assert_eq!(hint.desktop_id, None);
        assert_eq!(hint.desktop_name, None);
        assert_eq!(hint.output_name, None);
        assert_eq!(hint.os_window_id, None);
        assert_eq!(hint.workspace_group, None);
        assert!(!hint.is_empty());
        assert!(TerminalHint::default().is_empty());
    }

    #[test]
    fn issue_3580_upsert_and_set_hint_merge_without_clobbering_desktop_fields() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let reg = Registry::open_at(&dir.path().join("data.sqlite3")).unwrap();

        let initial_hint = TerminalHint {
            kitty_window_id: Some("7".into()),
            kitty_pid: Some(4200),
            pane_tag: None,
            desktop_id: Some("Desktop_4".into()),
            desktop_name: Some("Clud".into()),
            output_name: Some("DP-3".into()),
            os_window_id: Some("os-win-1".into()),
            workspace_group: Some("dev".into()),
        };
        assert!(reg
            .upsert_terminal_session(&test_binding("tok-merge", Some(initial_hint), 1_000))
            .unwrap());

        // Partial launch upsert only knows kitty_window_id/kitty_pid; desktop fields must survive.
        let partial_launch_hint = TerminalHint {
            kitty_window_id: Some("9".into()),
            kitty_pid: Some(4300),
            ..TerminalHint::default()
        };
        assert!(!reg
            .upsert_terminal_session(&test_binding("tok-merge", Some(partial_launch_hint), 1_100))
            .unwrap());

        let after_upsert = reg.get_terminal_session("tok-merge").unwrap().unwrap();
        let merged_hint = after_upsert
            .terminal_hint
            .expect("hint must remain present");
        assert_eq!(merged_hint.kitty_window_id.as_deref(), Some("9"));
        assert_eq!(merged_hint.kitty_pid, Some(4300));
        assert_eq!(merged_hint.desktop_id.as_deref(), Some("Desktop_4"));
        assert_eq!(merged_hint.desktop_name.as_deref(), Some("Clud"));
        assert_eq!(merged_hint.output_name.as_deref(), Some("DP-3"));
        assert_eq!(merged_hint.os_window_id.as_deref(), Some("os-win-1"));
        assert_eq!(merged_hint.workspace_group.as_deref(), Some("dev"));

        // Single update_terminal_session_hint overrides only specified fields.
        let single_update = TerminalHint {
            desktop_id: Some("Desktop_2".into()),
            desktop_name: Some("NixOS & Hermes".into()),
            ..TerminalHint::default()
        };
        assert!(reg
            .update_terminal_session_hint("tok-merge", &single_update, 1_200)
            .unwrap());
        assert!(!reg
            .update_terminal_session_hint("tok-unknown", &single_update, 1_200)
            .unwrap());

        let after_single = reg.get_terminal_session("tok-merge").unwrap().unwrap();
        let h2 = after_single.terminal_hint.unwrap();
        assert_eq!(h2.desktop_id.as_deref(), Some("Desktop_2"));
        assert_eq!(h2.desktop_name.as_deref(), Some("NixOS & Hermes"));
        assert_eq!(h2.output_name.as_deref(), Some("DP-3"));
        assert_eq!(h2.kitty_window_id.as_deref(), Some("9"));
        assert_eq!(after_single.updated_unix, 1_200);

        // Batch update updates existing tokens and cleanly ignores unknown ones.
        assert!(reg
            .upsert_terminal_session(&test_binding("tok-second", None, 1_050))
            .unwrap());
        let batch = vec![
            (
                "tok-merge".to_string(),
                TerminalHint {
                    output_name: Some("HDMI-A-1".into()),
                    ..TerminalHint::default()
                },
            ),
            (
                "tok-missing".to_string(),
                TerminalHint {
                    desktop_name: Some("Ghost".into()),
                    ..TerminalHint::default()
                },
            ),
            (
                "tok-second".to_string(),
                TerminalHint {
                    desktop_id: Some("Desktop_5".into()),
                    desktop_name: Some("FastLED".into()),
                    workspace_group: Some("firmware".into()),
                    ..TerminalHint::default()
                },
            ),
        ];
        assert_eq!(
            reg.update_terminal_session_hints_batch(&batch, 1_300)
                .unwrap(),
            2
        );
        let row1 = reg.get_terminal_session("tok-merge").unwrap().unwrap();
        let row1_hint = row1.terminal_hint.unwrap();
        assert_eq!(row1_hint.output_name.as_deref(), Some("HDMI-A-1"));
        assert_eq!(row1_hint.desktop_name.as_deref(), Some("NixOS & Hermes"));

        let row2 = reg.get_terminal_session("tok-second").unwrap().unwrap();
        let row2_hint = row2.terminal_hint.unwrap();
        assert_eq!(row2_hint.desktop_id.as_deref(), Some("Desktop_5"));
        assert_eq!(row2_hint.desktop_name.as_deref(), Some("FastLED"));
        assert_eq!(row2_hint.workspace_group.as_deref(), Some("firmware"));
    }
}
