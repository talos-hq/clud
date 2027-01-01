//! The broker's durable store: cached responses, invalidation stamps, and
//! merged collections in a daemon-owned SQLite WAL database (`gh-broker.sqlite3`),
//! paired with an independent append-only JSONL ledger (`gh-broker-ledger.jsonl`)
//! so read-path ledger appends never block behind cache writes (#1743, #3412).

use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use rusqlite::{OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};

use crate::sqlite_open::{
    describe_sqlite_error, open_read_only, open_wal_read_write_or_rebuild_corrupt, ReadOnlyConn,
    WalReadWriteConn, DEFAULT_BUSY_TIMEOUT,
};
use crate::sync::{Deadline, Mutex, MutexGuard};

use super::collection::CollectionState;
use super::ledger::{ledger_path_for, LedgerLog};

const INVALIDATED_AT: &str = "invalidated_at_ms";
/// Cached objects kept before the oldest are pruned.
const MAX_OBJECTS: i64 = 4096;
const PRUNE_OBJECTS: i64 = 512;
/// Merged collections kept before the oldest are pruned.
const MAX_COLLECTIONS: i64 = 1024;
const PRUNE_COLLECTIONS: i64 = 128;
/// Invalidation tags kept. Pruned tags raise the global stamp to the newest
/// pruned one, so dropping a tag can only make reads more conservative.
const MAX_SCOPES: i64 = 4096;
const PRUNE_SCOPES: i64 = 512;

/// Lock wait budgets for store handles. The writer budget intentionally
/// exceeds the flight watchdog deadline so an expired leader sees its
/// flight aborted after waiting for a stalled writer.
const WRITER_LOCK_BUDGET: Duration = Duration::from_secs(10);
const READER_LOCK_BUDGET: Duration = Duration::from_secs(5);
const LEDGER_LOCK_BUDGET: Duration = Duration::from_secs(5);

const SCHEMA_DDL: &str = "
CREATE TABLE IF NOT EXISTS object_meta (
    key TEXT PRIMARY KEY,
    meta_json BLOB NOT NULL,
    fetched_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_object_meta_fetched_at
    ON object_meta (fetched_at_ms, key);

CREATE TABLE IF NOT EXISTS object_body (
    key TEXT PRIMARY KEY,
    body BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS collections (
    key TEXT PRIMARY KEY,
    state_json BLOB NOT NULL,
    fetched_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_collections_fetched_at
    ON collections (fetched_at_ms, key);

CREATE TABLE IF NOT EXISTS scopes (
    tag TEXT PRIMARY KEY,
    stamp_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_scopes_stamp_ms
    ON scopes (stamp_ms, tag);
";

/// Everything about a cached response except its body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectMeta {
    /// `<host or "">/<endpoint>`, for humans reading the store.
    pub label: String,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// When the upstream request that produced or last revalidated this
    /// body *started*, Unix ms. A fetch that began before an invalidation
    /// therefore never counts as fresh after it.
    pub fetched_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub ts_ms: u64,
    pub session_id: Option<String>,
    pub key: String,
    /// `cache`, `304`, `incremental`, `full`, `passthrough` or `error`.
    pub outcome: super::service::ReportedOutcome,
    pub upstream_requests: u32,
    pub rate_remaining: Option<u64>,
    /// Merged reads: objects the upstream fetch added or changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<u32>,
    /// Merged reads: objects that dropped out of the collection (deleted
    /// upstream) on this refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<u32>,
}

/// Single-owner broker store (RUST-039): holds one long-lived WAL writer, one
/// long-lived WAL reader (so concurrent cache reads never block behind a slow
/// write), and one independent JSONL ledger handle.
pub struct Store {
    writer: Mutex<WalReadWriteConn>,
    reader: Mutex<ReadOnlyConn>,
    ledger: Mutex<LedgerLog>,
}

fn err(error: impl std::fmt::Display) -> String {
    format!("gh broker store: {error}")
}

fn sql_err(error: rusqlite::Error) -> String {
    err(describe_sqlite_error(&error))
}

fn cleanup_legacy_redb(path: &Path) {
    if path.file_name() != Some(OsStr::new(super::STORE_FILE)) {
        return;
    }
    if let Some(parent) = path.parent() {
        let legacy = parent.join(super::LEGACY_REDB_FILE);
        if legacy != path {
            let _ = std::fs::remove_file(legacy);
        }
    }
}

impl Store {
    pub fn open(path: &Path) -> Result<Self, String> {
        cleanup_legacy_redb(path);
        let writer = open_wal_read_write_or_rebuild_corrupt(path, DEFAULT_BUSY_TIMEOUT, SCHEMA_DDL)
            .map_err(err)?;
        let reader = open_read_only(path, DEFAULT_BUSY_TIMEOUT).map_err(err)?;
        let ledger = LedgerLog::open(&ledger_path_for(path))?;
        Ok(Self {
            writer: Mutex::new(writer),
            reader: Mutex::new(reader),
            ledger: Mutex::new(ledger),
        })
    }

    fn lock_writer(&self) -> Result<MutexGuard<'_, WalReadWriteConn>, String> {
        self.writer
            .lock_for(Deadline::after(WRITER_LOCK_BUDGET), WRITER_LOCK_BUDGET)
            .map_err(err)
    }

    fn lock_reader(&self) -> Result<MutexGuard<'_, ReadOnlyConn>, String> {
        self.reader
            .lock_for(Deadline::after(READER_LOCK_BUDGET), READER_LOCK_BUDGET)
            .map_err(err)
    }

    fn lock_ledger(&self) -> Result<MutexGuard<'_, LedgerLog>, String> {
        self.ledger
            .lock_for(Deadline::after(LEDGER_LOCK_BUDGET), LEDGER_LOCK_BUDGET)
            .map_err(err)
    }

    pub fn get(&self, key: &str) -> Result<Option<(ObjectMeta, Vec<u8>)>, String> {
        let reader = self.lock_reader()?;
        let row: Option<(Vec<u8>, Vec<u8>)> = reader
            .query_row(
                "SELECT m.meta_json, b.body
                 FROM object_meta m
                 JOIN object_body b ON b.key = m.key
                 WHERE m.key = ?1",
                [key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(sql_err)?;
        let Some((meta_bytes, body)) = row else {
            return Ok(None);
        };
        let meta: ObjectMeta = serde_json::from_slice(&meta_bytes).map_err(err)?;
        Ok(Some((meta, body)))
    }

    /// Insert or replace one object. `body` is `None` to keep the stored
    /// body (a `304` revalidation).
    pub fn put(&self, key: &str, meta: &ObjectMeta, body: Option<&[u8]>) -> Result<(), String> {
        self.put_if(key, meta, body, || true)
    }

    pub(super) fn put_if(
        &self,
        key: &str,
        meta: &ObjectMeta,
        body: Option<&[u8]>,
        current: impl FnOnce() -> bool,
    ) -> Result<(), String> {
        let bytes = serde_json::to_vec(meta).map_err(err)?;
        let writer = self.lock_writer()?;
        // Acquiring the single writer may have blocked past flight expiry.
        if !current() {
            return Ok(());
        }
        let mut pruned = false;
        writer
            .write_txn(DEFAULT_BUSY_TIMEOUT, |tx| {
                tx.execute(
                    "INSERT INTO object_meta (key, meta_json, fetched_at_ms)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET
                        meta_json = excluded.meta_json,
                        fetched_at_ms = excluded.fetched_at_ms",
                    rusqlite::params![key, bytes.as_slice(), meta.fetched_at_ms],
                )?;
                if let Some(body) = body {
                    tx.execute(
                        "INSERT INTO object_body (key, body)
                         VALUES (?1, ?2)
                         ON CONFLICT(key) DO UPDATE SET body = excluded.body",
                        rusqlite::params![key, body],
                    )?;
                }
                pruned = prune_objects(tx, key)?;
                Ok(())
            })
            .map_err(sql_err)?;
        if pruned {
            let _ = writer.incremental_vacuum(64);
        }
        Ok(())
    }

    pub fn invalidated_at(&self) -> Result<u64, String> {
        let reader = self.lock_reader()?;
        let value: Option<u64> = reader
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [INVALIDATED_AT],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        Ok(value.unwrap_or(0))
    }

    pub fn invalidate(&self, now_ms: u64) -> Result<(), String> {
        let writer = self.lock_writer()?;
        writer
            .write_txn(DEFAULT_BUSY_TIMEOUT, |tx| {
                tx.execute(
                    "INSERT INTO meta (key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    rusqlite::params![INVALIDATED_AT, now_ms],
                )?;
                Ok(())
            })
            .map_err(sql_err)
    }

    /// The newest stamp that makes a read with `tags` stale: the global
    /// invalidation or any write that named one of its tags.
    pub fn stale_after(&self, tags: &[String]) -> Result<u64, String> {
        let reader = self.lock_reader()?;
        let mut newest: u64 = reader
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [INVALIDATED_AT],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_err)?
            .unwrap_or(0);
        if tags.is_empty() {
            return Ok(newest);
        }
        let mut stmt = reader
            .prepare_cached("SELECT stamp_ms FROM scopes WHERE tag = ?1")
            .map_err(sql_err)?;
        for tag in tags {
            if let Some(stamp) = stmt
                .query_row([tag.as_str()], |row| row.get::<_, u64>(0))
                .optional()
                .map_err(sql_err)?
            {
                newest = newest.max(stamp);
            }
        }
        Ok(newest)
    }

    /// Stamp `tags` with `now_ms`: reads carrying any of them are stale.
    pub fn invalidate_tags(&self, tags: &[String], now_ms: u64) -> Result<(), String> {
        let writer = self.lock_writer()?;
        let mut pruned = false;
        writer
            .write_txn(DEFAULT_BUSY_TIMEOUT, |tx| {
                {
                    let mut stmt = tx.prepare_cached(
                        "INSERT INTO scopes (tag, stamp_ms) VALUES (?1, ?2)
                         ON CONFLICT(tag) DO UPDATE SET stamp_ms = excluded.stamp_ms",
                    )?;
                    for tag in tags {
                        stmt.execute(rusqlite::params![tag.as_str(), now_ms])?;
                    }
                }
                pruned = prune_scopes(tx)?;
                Ok(())
            })
            .map_err(sql_err)?;
        if pruned {
            let _ = writer.incremental_vacuum(64);
        }
        Ok(())
    }

    pub fn collection(&self, key: &str) -> Result<Option<CollectionState>, String> {
        let reader = self.lock_reader()?;
        let row: Option<Vec<u8>> = reader
            .query_row(
                "SELECT state_json FROM collections WHERE key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        let Some(bytes) = row else {
            return Ok(None);
        };
        serde_json::from_slice(&bytes).map(Some).map_err(err)
    }

    pub fn put_collection(&self, key: &str, state: &CollectionState) -> Result<(), String> {
        self.put_collection_if(key, state, || true)
    }

    pub(super) fn put_collection_if(
        &self,
        key: &str,
        state: &CollectionState,
        current: impl FnOnce() -> bool,
    ) -> Result<(), String> {
        let bytes = serde_json::to_vec(state).map_err(err)?;
        let writer = self.lock_writer()?;
        if !current() {
            return Ok(());
        }
        let mut pruned = false;
        writer
            .write_txn(DEFAULT_BUSY_TIMEOUT, |tx| {
                tx.execute(
                    "INSERT INTO collections (key, state_json, fetched_at_ms)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET
                        state_json = excluded.state_json,
                        fetched_at_ms = excluded.fetched_at_ms",
                    rusqlite::params![key, bytes.as_slice(), state.fetched_at_ms],
                )?;
                pruned = prune_collections(tx, key)?;
                Ok(())
            })
            .map_err(sql_err)?;
        if pruned {
            let _ = writer.incremental_vacuum(64);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn hold_writer(&self) -> MutexGuard<'_, WalReadWriteConn> {
        self.lock_writer().unwrap()
    }

    pub fn append_ledger(&self, entry: &LedgerEntry) -> Result<(), String> {
        let mut ledger = self.lock_ledger()?;
        ledger.append(entry)
    }

    pub fn ledger(&self) -> Result<Vec<LedgerEntry>, String> {
        let ledger = self.lock_ledger()?;
        Ok(ledger.entries())
    }

    /// The newest `limit` ledger rows, oldest first. A row that does not
    /// parse is skipped, so one bad row never hides the rest.
    pub fn ledger_tail(&self, limit: usize) -> Result<Vec<LedgerEntry>, String> {
        let ledger = self.lock_ledger()?;
        Ok(ledger.tail(limit))
    }
}

fn prune_objects(tx: &Transaction<'_>, keep_key: &str) -> rusqlite::Result<bool> {
    let count: i64 = tx.query_row("SELECT COUNT(*) FROM object_meta", [], |row| row.get(0))?;
    if count <= MAX_OBJECTS {
        return Ok(false);
    }
    let old_keys = {
        let mut stmt = tx.prepare_cached(
            "SELECT key FROM object_meta ORDER BY fetched_at_ms ASC, key ASC LIMIT ?1",
        )?;
        let rows = stmt.query_map([PRUNE_OBJECTS], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut del_meta = tx.prepare_cached("DELETE FROM object_meta WHERE key = ?1")?;
    let mut del_body = tx.prepare_cached("DELETE FROM object_body WHERE key = ?1")?;
    for old in old_keys {
        if old != keep_key {
            del_meta.execute([old.as_str()])?;
            del_body.execute([old.as_str()])?;
        }
    }
    Ok(true)
}

fn prune_scopes(tx: &Transaction<'_>) -> rusqlite::Result<bool> {
    let count: i64 = tx.query_row("SELECT COUNT(*) FROM scopes", [], |row| row.get(0))?;
    if count <= MAX_SCOPES {
        return Ok(false);
    }
    let pruned = {
        let mut stmt = tx.prepare_cached(
            "SELECT stamp_ms, tag FROM scopes ORDER BY stamp_ms ASC, tag ASC LIMIT ?1",
        )?;
        let rows = stmt.query_map([PRUNE_SCOPES], |row| {
            Ok((row.get::<_, u64>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let newest_pruned = pruned.iter().map(|(at, _)| *at).max().unwrap_or(0);
    {
        let mut del = tx.prepare_cached("DELETE FROM scopes WHERE tag = ?1")?;
        for (_, tag) in &pruned {
            del.execute([tag.as_str()])?;
        }
    }
    let global: u64 = tx
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [INVALIDATED_AT],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0);
    tx.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        rusqlite::params![INVALIDATED_AT, global.max(newest_pruned)],
    )?;
    Ok(true)
}

fn prune_collections(tx: &Transaction<'_>, keep_key: &str) -> rusqlite::Result<bool> {
    let count: i64 = tx.query_row("SELECT COUNT(*) FROM collections", [], |row| row.get(0))?;
    if count <= MAX_COLLECTIONS {
        return Ok(false);
    }
    let old_keys = {
        let mut stmt = tx.prepare_cached(
            "SELECT key FROM collections ORDER BY fetched_at_ms ASC, key ASC LIMIT ?1",
        )?;
        let rows = stmt.query_map([PRUNE_COLLECTIONS], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut del = tx.prepare_cached("DELETE FROM collections WHERE key = ?1")?;
    for old in old_keys {
        if old != keep_key {
            del.execute([old.as_str()])?;
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(at: u64) -> ObjectMeta {
        ObjectMeta {
            label: "/repos/o/r".into(),
            status: 200,
            headers: vec![("Content-Type".into(), "application/json".into())],
            etag: Some("\"e1\"".into()),
            last_modified: None,
            fetched_at_ms: at,
        }
    }

    fn ledger_entry(outcome: &str) -> LedgerEntry {
        LedgerEntry {
            ts_ms: 1,
            session_id: None,
            key: "k".into(),
            outcome: super::super::service::ReportedOutcome::Other(outcome.into()),
            upstream_requests: 0,
            rate_remaining: None,
            changed: None,
            removed: None,
        }
    }

    #[test]
    fn objects_survive_reopen_and_a_304_keeps_the_body() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let path = dir.path().join("b.sqlite3");
        {
            let store = Store::open(&path).unwrap();
            store.put("k", &meta(1), Some(b"{\"a\":1}")).unwrap();
            store.put("k", &meta(2), None).unwrap();
            store.invalidate(7).unwrap();
        }
        let store = Store::open(&path).unwrap();
        let (m, body) = store.get("k").unwrap().unwrap();
        assert_eq!(m.fetched_at_ms, 2);
        assert_eq!(body, b"{\"a\":1}");
        assert_eq!(store.invalidated_at().unwrap(), 7);
        assert!(store.get("missing").unwrap().is_none());
    }

    #[test]
    fn ledger_appends_in_order_and_survives_reopen_skipping_corrupt_lines() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let path = dir.path().join("b.sqlite3");
        {
            let store = Store::open(&path).unwrap();
            for outcome in ["full", "cache", "304"] {
                store.append_ledger(&ledger_entry(outcome)).unwrap();
            }
        }
        // Append one malformed line to verify recovery skips bad rows.
        {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(ledger_path_for(&path))
                .unwrap();
            writeln!(file, "{{not valid json").unwrap();
        }
        let store = Store::open(&path).unwrap();
        let outcomes: Vec<_> = store
            .ledger()
            .unwrap()
            .into_iter()
            .map(|e| e.outcome.as_str().to_string())
            .collect();
        assert_eq!(outcomes, ["full", "cache", "304"]);
        let tail: Vec<_> = store
            .ledger_tail(2)
            .unwrap()
            .into_iter()
            .map(|e| e.outcome.as_str().to_string())
            .collect();
        assert_eq!(tail, ["cache", "304"]);
    }

    #[test]
    fn tag_stamps_raise_staleness_and_collections_round_trip() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let store = Store::open(&dir.path().join("b.sqlite3")).unwrap();
        let tags = vec!["o/r#num:5".to_string(), "*#num:5".to_string()];
        assert_eq!(store.stale_after(&tags).unwrap(), 0);
        store.invalidate(10).unwrap();
        store.invalidate_tags(&["*#num:5".to_string()], 20).unwrap();
        assert_eq!(store.stale_after(&tags).unwrap(), 20);
        assert_eq!(store.stale_after(&["run:7".to_string()]).unwrap(), 10);
        let state = CollectionState {
            width: 7,
            fetched_at_ms: 3,
            ..CollectionState::default()
        };
        store.put_collection("c", &state).unwrap();
        assert_eq!(store.collection("c").unwrap(), Some(state));
        assert_eq!(store.collection("missing").unwrap(), None);
    }

    #[test]
    fn pruned_tags_fold_into_the_global_stamp() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let store = Store::open(&dir.path().join("b.sqlite3")).unwrap();
        let old: Vec<String> = (0..MAX_SCOPES).map(|i| format!("run:{i}")).collect();
        store.invalidate_tags(&old, 100).unwrap();
        assert_eq!(store.stale_after(&[]).unwrap(), 0);
        store
            .invalidate_tags(&["run:new".to_string()], 200)
            .unwrap();
        // Pruned tags are as stale as the newest pruned stamp: a read never
        // turns fresher because its tag was dropped.
        assert_eq!(store.stale_after(&[]).unwrap(), 100);
        assert_eq!(store.stale_after(&["run:0".to_string()]).unwrap(), 100);
        assert_eq!(store.stale_after(&["run:new".to_string()]).unwrap(), 200);
    }

    #[test]
    fn ledger_appends_do_not_block_behind_a_held_cache_writer() {
        use std::sync::{mpsc, Arc};

        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("b.sqlite3")).unwrap());
        let writer = store.hold_writer();

        let (tx, rx) = mpsc::channel();
        let writer_store = Arc::clone(&store);
        let handle = std::thread::spawn(move || {
            let result = writer_store.append_ledger(&LedgerEntry {
                ts_ms: 42,
                session_id: Some("s1".into()),
                key: "/repos/o/r".into(),
                outcome: super::super::service::Outcome::Cache.into(),
                upstream_requests: 0,
                rate_remaining: Some(4999),
                changed: None,
                removed: None,
            });
            let _ = tx.send(result);
        });

        let outcome = rx.recv_timeout(Duration::from_millis(500));
        drop(writer);
        let _ = handle.join();
        assert!(
            matches!(outcome, Ok(Ok(()))),
            "ledger append must not block behind a held cache writer: {outcome:?}"
        );
        let rows = store.ledger().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].outcome.as_str(), "cache");
    }

    #[test]
    fn legacy_redb_file_is_cleaned_up_on_open_and_corrupt_cache_recovers() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let legacy = dir.path().join(crate::gh_broker::LEGACY_REDB_FILE);
        std::fs::write(&legacy, b"old-redb-bytes").unwrap();

        let sqlite_path = dir.path().join(crate::gh_broker::STORE_FILE);
        // Also simulate a non-SQLite/corrupt file at the target sqlite path.
        std::fs::write(&sqlite_path, b"not-a-sqlite-database").unwrap();

        let store = Store::open(&sqlite_path).unwrap();
        assert!(!legacy.exists(), "legacy gh-broker.redb should be removed");
        store.put("k", &meta(9), Some(b"ok")).unwrap();
        let (m, body) = store.get("k").unwrap().unwrap();
        assert_eq!(m.fetched_at_ms, 9);
        assert_eq!(body, b"ok");
    }

    #[test]
    fn concurrent_reads_and_writes_succeed_across_threads() {
        use std::sync::Arc;

        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("concurrent.sqlite3")).unwrap());
        let handles: Vec<_> = (0..8)
            .map(|idx| {
                let store = Arc::clone(&store);
                std::thread::spawn(move || {
                    for step in 0..20 {
                        let key = format!("k-{idx}-{step}");
                        store.put(&key, &meta(step as u64), Some(b"body")).unwrap();
                        let got = store.get(&key).unwrap().unwrap();
                        assert_eq!(got.1, b"body");
                        store.append_ledger(&ledger_entry("full")).unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(store.ledger().unwrap().len(), 160);
    }
}
