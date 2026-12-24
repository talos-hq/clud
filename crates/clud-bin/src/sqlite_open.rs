//! Centralized SQLite connection opener (RUST-036, talos-hq/clud#3412).
//!
//! Direct calls to `rusqlite::Connection::open`,
//! `rusqlite::Connection::open_with_flags`,
//! `rusqlite::Connection::unchecked_transaction`, and
//! `rusqlite::Transaction::new_unchecked` are denied workspace-wide via
//! `clippy.toml` `disallowed-methods`.
//!
//! Every SQLite store in `clud` flows through this boundary so read-write
//! databases consistently receive:
//! 1. An explicit `busy_timeout`.
//! 2. `TransactionBehavior::Immediate`, avoiding unwaitable
//!    `SQLITE_BUSY_SNAPSHOT` read-to-write lock-upgrade failures.
//! 3. [`retry_on_busy`] around `PRAGMA journal_mode=WAL`, pragmas, and schema
//!    DDL so concurrent cold opens on a fresh database never fail immediately
//!    with `SQLITE_BUSY` on `SHARED -> EXCLUSIVE` lock upgrades.

use std::fs::File;
use std::io::Read;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags, Params, Row, Statement, Transaction, TransactionBehavior};

/// Default busy timeout for read-write SQLite databases.
pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const SQLITE_HEADER_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Strictly read-only SQLite connection returned by [`open_read_only`].
///
/// Omits `Deref<Target = Connection>`, `DerefMut`, and write-transaction
/// helpers so callers cannot accidentally mutate through a reader handle.
#[derive(Debug)]
pub struct ReadOnlyConn(Connection);

impl ReadOnlyConn {
    pub fn query_row<T, P, F>(&self, sql: &str, params: P, f: F) -> rusqlite::Result<T>
    where
        P: Params,
        F: FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    {
        self.0.query_row(sql, params, f)
    }

    pub fn prepare(&self, sql: &str) -> rusqlite::Result<Statement<'_>> {
        self.0.prepare(sql)
    }

    pub fn prepare_cached(&self, sql: &str) -> rusqlite::Result<rusqlite::CachedStatement<'_>> {
        self.0.prepare_cached(sql)
    }
}

/// Read-write WAL SQLite connection configured with `busy_timeout` and
/// `TransactionBehavior::Immediate`.
///
/// Implements `Deref<Target = Connection>` for read queries, omits `DerefMut`,
/// and funnels writes through [`Self::write_txn`] (`BEGIN IMMEDIATE` +
/// jittered busy retry).
#[derive(Debug)]
pub struct WalReadWriteConn(Connection);

impl Deref for WalReadWriteConn {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.0
    }
}

impl WalReadWriteConn {
    /// Run a `BEGIN IMMEDIATE` write transaction with bounded exponential
    /// backoff and jitter on transient `SQLITE_BUSY` / `SQLITE_LOCKED`.
    pub fn write_txn<T>(
        &self,
        budget: Duration,
        op: impl FnMut(&Transaction<'_>) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        retry_write_txn_conn(&self.0, budget, op)
    }

    /// Reclaim up to `pages` freelist pages in incremental-vacuum mode.
    /// Best-effort; returns `Ok(())` if the database has nothing to reclaim.
    pub fn incremental_vacuum(&self, pages: u32) -> rusqlite::Result<()> {
        self.0
            .execute_batch(&format!("PRAGMA incremental_vacuum({pages});"))
    }
}

/// True for the two `rusqlite::Error` codes SQLite uses for lock contention:
/// `DatabaseBusy` (timed-out wait or instant upgrade deadlock / snapshot
/// conflict) and `DatabaseLocked`.
pub fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(
                code.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

/// True when `error` indicates SQLite on-disk or WAL corruption or a
/// non-SQLite file rather than lock contention, permissions, or disk-full I/O.
pub fn is_corruption(error: &rusqlite::Error) -> bool {
    let rusqlite::Error::SqliteFailure(code, message) = error else {
        return false;
    };
    if matches!(
        code.code,
        rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
    ) {
        return true;
    }
    if matches!(
        code.code,
        rusqlite::ErrorCode::DatabaseBusy
            | rusqlite::ErrorCode::DatabaseLocked
            | rusqlite::ErrorCode::PermissionDenied
            | rusqlite::ErrorCode::ReadOnly
            | rusqlite::ErrorCode::DiskFull
            | rusqlite::ErrorCode::SystemIoFailure
    ) {
        return false;
    }
    let Some(msg) = message.as_deref() else {
        return false;
    };
    let lower = msg.to_ascii_lowercase();
    lower.contains("database disk image is malformed")
        || lower.contains("file is not a database")
        || lower.contains("malformed database schema")
}

/// Human-readable SQLite error including extended error code when present.
pub fn describe_sqlite_error(error: &rusqlite::Error) -> String {
    let text = error.to_string();
    let rusqlite::Error::SqliteFailure(code, _) = error else {
        return text;
    };
    let name = match code.extended_code {
        517 => " SQLITE_BUSY_SNAPSHOT",
        261 => " SQLITE_BUSY_RECOVERY",
        773 => " SQLITE_BUSY_TIMEOUT",
        5 => " SQLITE_BUSY",
        _ => "",
    };
    format!("{text} (sqlite extended code {}{name})", code.extended_code)
}

fn jittered_backoff(base: Duration) -> Duration {
    static COUNTER: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);
    let pid = u64::from(std::process::id());
    let tick = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut x = tick
        .wrapping_mul(0x517c_c1b7_2722_0a95)
        .wrapping_add(pid.wrapping_mul(0x94d0_49bb_1331_11eb));
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    let base_us = u64::try_from(base.as_micros().max(1)).unwrap_or(u64::MAX);
    let half = base_us / 2;
    let span = (base_us - half).max(1);
    Duration::from_micros(half + (x % span))
}

/// Retry a SQLite setup or transaction operation while it returns `SQLITE_BUSY`
/// or `SQLITE_LOCKED` within `budget`, using bounded exponential backoff with
/// jitter.
pub fn retry_on_busy<T>(
    budget: Duration,
    mut op: impl FnMut() -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    let started = Instant::now();
    let mut backoff = Duration::from_millis(1);
    loop {
        match op() {
            Ok(value) => return Ok(value),
            Err(error) if is_busy(&error) && started.elapsed() < budget => {
                let remaining = budget.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Err(error);
                }
                std::thread::sleep(jittered_backoff(backoff).min(remaining));
                backoff = (backoff * 2).min(Duration::from_millis(25));
            }
            Err(error) => return Err(error),
        }
    }
}

fn retry_write_txn_conn<T>(
    conn: &Connection,
    budget: Duration,
    mut op: impl FnMut(&Transaction<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    retry_on_busy(budget, || {
        #[expect(
            clippy::disallowed_methods,
            reason = "centralized BEGIN IMMEDIATE write-txn boundary (RUST-036, #3412)"
        )]
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let value = op(&tx)?;
        tx.commit()?;
        Ok(value)
    })
}

/// Open a read-write SQLite database in WAL mode with `busy_timeout`,
/// `TransactionBehavior::Immediate`, incremental auto-vacuum, and retried
/// WAL/DDL initialization.
pub fn open_wal_read_write(
    path: &Path,
    busy_timeout: Duration,
    init_ddl: &str,
) -> Result<WalReadWriteConn, String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create sqlite parent dir {}: {e}", parent.display()))?;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    #[expect(
        clippy::disallowed_methods,
        reason = "centralized SQLite cold-open boundary (RUST-036, #3412)"
    )]
    let mut conn = Connection::open_with_flags(path, flags).map_err(|e| {
        format!(
            "open sqlite {}: {}",
            path.display(),
            describe_sqlite_error(&e)
        )
    })?;
    conn.busy_timeout(busy_timeout).map_err(|e| {
        format!(
            "set busy_timeout on {}: {}",
            path.display(),
            describe_sqlite_error(&e)
        )
    })?;
    conn.set_transaction_behavior(TransactionBehavior::Immediate);

    retry_on_busy(busy_timeout, || {
        // auto_vacuum must be set before the first table creation to take effect.
        conn.execute_batch(
            "PRAGMA auto_vacuum = INCREMENTAL;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;",
        )?;
        if !init_ddl.trim().is_empty() {
            conn.execute_batch(init_ddl)?;
        }
        Ok(())
    })
    .map_err(|e| {
        format!(
            "initialize sqlite {}: {}",
            path.display(),
            describe_sqlite_error(&e)
        )
    })?;

    Ok(WalReadWriteConn(conn))
}

/// Open a strictly read-only connection to an already-initialized WAL database
/// with `busy_timeout`.
pub fn open_read_only(path: &Path, busy_timeout: Duration) -> Result<ReadOnlyConn, String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    #[expect(
        clippy::disallowed_methods,
        reason = "centralized SQLite read-only open boundary (RUST-036, #3412)"
    )]
    let conn = Connection::open_with_flags(path, flags).map_err(|e| {
        format!(
            "open read-only sqlite {}: {}",
            path.display(),
            describe_sqlite_error(&e)
        )
    })?;
    conn.busy_timeout(busy_timeout).map_err(|e| {
        format!(
            "set read-only busy_timeout on {}: {}",
            path.display(),
            describe_sqlite_error(&e)
        )
    })?;
    Ok(ReadOnlyConn(conn))
}

/// Returns `false` when `path` already exists as a non-empty file whose header
/// is NOT a SQLite 3 database header (for example, a legacy `redb` file or
/// corrupt bytes). Returns `true` when the file is absent, empty, or starts
/// with the SQLite 3 magic header.
pub fn is_absent_empty_or_sqlite(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return true;
    };
    let mut header = [0u8; 16];
    match file.read(&mut header) {
        Ok(0) => true,
        Ok(n) => n == SQLITE_HEADER_MAGIC.len() && &header == SQLITE_HEADER_MAGIC,
        Err(_) => true,
    }
}

/// Remove a SQLite database file and its `-wal` / `-shm` sidecars (best-effort).
pub fn remove_sqlite_files(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(sidecar_path(path, "-wal"));
    let _ = std::fs::remove_file(sidecar_path(path, "-shm"));
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Open a disposable/cache SQLite WAL database, cleanly replacing a non-SQLite
/// or corrupt existing file (e.g. a leftover legacy `.redb` file) rather than
/// failing startup.
pub fn open_wal_read_write_or_rebuild_corrupt(
    path: &Path,
    busy_timeout: Duration,
    init_ddl: &str,
) -> Result<WalReadWriteConn, String> {
    if !is_absent_empty_or_sqlite(path) {
        remove_sqlite_files(path);
    }
    match open_wal_read_write_raw(path, busy_timeout, init_ddl) {
        Ok(conn) => Ok(conn),
        Err(err) if is_corruption(&err) => {
            remove_sqlite_files(path);
            open_wal_read_write(path, busy_timeout, init_ddl)
        }
        Err(err) => Err(format!(
            "open sqlite {}: {}",
            path.display(),
            describe_sqlite_error(&err)
        )),
    }
}

fn open_wal_read_write_raw(
    path: &Path,
    busy_timeout: Duration,
    init_ddl: &str,
) -> rusqlite::Result<WalReadWriteConn> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    #[expect(
        clippy::disallowed_methods,
        reason = "centralized SQLite cold-open boundary (RUST-036, #3412)"
    )]
    let mut conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(busy_timeout)?;
    conn.set_transaction_behavior(TransactionBehavior::Immediate);
    retry_on_busy(busy_timeout, || {
        conn.execute_batch(
            "PRAGMA auto_vacuum = INCREMENTAL;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;",
        )?;
        if !init_ddl.trim().is_empty() {
            conn.execute_batch(init_ddl)?;
        }
        Ok(())
    })?;
    Ok(WalReadWriteConn(conn))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const TEST_DDL: &str = "CREATE TABLE IF NOT EXISTS items (
        k TEXT PRIMARY KEY,
        v INTEGER NOT NULL
    );";

    #[test]
    fn concurrent_cold_opens_succeed_under_wal_and_ddl_contention() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let db_path = Arc::new(dir.path().join("cold-open.sqlite3"));

        let handles: Vec<_> = (0..16)
            .map(|idx| {
                let path = Arc::clone(&db_path);
                std::thread::spawn(move || {
                    let conn = open_wal_read_write(&path, DEFAULT_BUSY_TIMEOUT, TEST_DDL)?;
                    conn.write_txn(DEFAULT_BUSY_TIMEOUT, |tx| {
                        tx.execute(
                            "INSERT OR REPLACE INTO items (k, v) VALUES (?1, ?2)",
                            rusqlite::params![format!("k-{idx}"), idx as i64],
                        )?;
                        Ok(())
                    })
                    .map_err(|e| describe_sqlite_error(&e))
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap().unwrap();
        }

        let ro = open_read_only(&db_path, DEFAULT_BUSY_TIMEOUT).unwrap();
        let count: i64 = ro
            .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 16);
    }

    #[test]
    fn rebuilding_corrupt_replaces_non_sqlite_file_cleanly() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let db_path = dir.path().join("cache.sqlite3");
        // Simulate a legacy redb / non-SQLite file sitting at the target path.
        std::fs::write(&db_path, b"redb-legacy-header-not-sqlite-0123456789").unwrap();

        let conn = open_wal_read_write_or_rebuild_corrupt(&db_path, DEFAULT_BUSY_TIMEOUT, TEST_DDL)
            .unwrap();
        conn.write_txn(DEFAULT_BUSY_TIMEOUT, |tx| {
            tx.execute("INSERT INTO items (k, v) VALUES ('ok', 1)", [])?;
            Ok(())
        })
        .unwrap();

        let value: i64 = conn
            .query_row("SELECT v FROM items WHERE k = 'ok'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, 1);
    }
}
