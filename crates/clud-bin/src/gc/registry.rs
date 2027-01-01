use std::ffi::OsStr;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};

use crate::backend::{HarnessName, ProviderName};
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

crate::wire_enum::wire_enum! {
    /// What a `clud gc` row, request or `--kind` argument names. Rows in the
    /// registry and daemon requests may come from another clud version, so an
    /// unknown kind is carried, listed and purged by its own name.
    pub enum GcKind {
        Worktree = "worktree",
        ExternRepo = "extern-repo",
        SiblingClone = "sibling-clone",
        Trash = "trash",
        /// `clud gc list` only. No registry row backs it, so no purge path
        /// can select it.
        RepoWorktree = "repo-worktree",
        WorktreeRegistrations = "worktree-registrations",
        Tmp = "tmp",
        UvCache = "uv-cache",
        /// Pseudo-kind for every managed kind (#506).
        All = "all",
    }
}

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
    pub kind: GcKind,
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
    pub kind: GcKind,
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

/// Typed creator role recorded in the creation ledger (STR-01).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreatorRole {
    Agent,
    Other(String),
}

impl CreatorRole {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Agent => "agent",
            Self::Other(other) => other,
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw {
            "agent" => Self::Agent,
            other => Self::Other(other.to_owned()),
        }
    }
}

impl std::fmt::Display for CreatorRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(Self::as_str(self))
    }
}

impl PartialEq<&str> for CreatorRole {
    fn eq(&self, other: &&str) -> bool {
        Self::as_str(self) == *other
    }
}

impl From<&str> for CreatorRole {
    fn from(value: &str) -> Self {
        Self::parse(value)
    }
}

impl From<String> for CreatorRole {
    fn from(value: String) -> Self {
        if value == "agent" {
            Self::Agent
        } else {
            Self::Other(value)
        }
    }
}

impl Serialize for CreatorRole {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(Self::as_str(self))
    }
}

impl<'de> Deserialize<'de> for CreatorRole {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::from(raw))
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
    pub role: CreatorRole,
    pub created_unix: i64,
    #[serde(default)]
    pub dev: Option<u64>,
    #[serde(default)]
    pub ino: Option<u64>,
    #[serde(default)]
    pub uid: Option<u32>,
}

/// Optional terminal coordinates captured alongside a resurrect binding (#3286).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TerminalHint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kitty_window_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kitty_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_tag: Option<String>,
}

/// One row from the `terminal_sessions` table (#3286): binds a stable terminal
/// resurrect token to the exact harness, provider, model, cwd, and backend
/// conversation/session ID.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TerminalSessionBinding {
    pub token: String,
    pub harness: HarnessName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderName>,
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
        kind: GcKind::from(row.get::<_, String>(1)?),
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
    if merged.terminal_hint.is_none() {
        merged.terminal_hint = prev.terminal_hint;
    }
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

fn merge_conversation_update(
    existing: Option<TerminalSessionBinding>,
    token: &str,
    conversation_id: &str,
    cwd: Option<&str>,
    harness: Option<&HarnessName>,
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
            if prev.harness.wire().is_empty() {
                if let Some(h) = harness.filter(|h| !h.wire().trim().is_empty()) {
                    prev.harness = h.clone();
                }
            }
            prev.updated_unix = prev.updated_unix.max(now_unix);
            (false, prev)
        }
        None => (
            true,
            TerminalSessionBinding {
                token: token.to_string(),
                harness: harness.cloned().unwrap_or(HarnessName::Antigravity),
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
        harness: Option<&HarnessName>,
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
                    rusqlite::params![input.kind.wire(), input.path.as_str()],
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
                    input.kind.wire(),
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
    pub fn list(&self, filter_kind: Option<&GcKind>) -> Result<Vec<TrackedEntry>, GcError> {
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
        filter_kind: Option<&GcKind>,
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

    fn collect_all(&self, filter_kind: Option<&GcKind>) -> Result<Vec<TrackedEntry>, GcError> {
        let conn = self.lock_conn()?;
        match filter_kind {
            Some(kind) => {
                let mut stmt = conn.prepare_cached(
                    "SELECT id, kind, path, repo_root, branch, agent_id, created_unix
                     FROM tracked_entries
                     WHERE kind = ?1",
                )?;
                let rows = stmt.query_map([kind.wire()], row_to_tracked)?;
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
    kind: &GcKind,
    path: &str,
) -> Result<bool, GcError> {
    let conn = registry.lock_conn()?;
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM tracked_entries WHERE kind = ?1 AND path = ?2",
            rusqlite::params![kind.wire(), path],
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
