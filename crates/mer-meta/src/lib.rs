//! Metadata database (SQLite). All SQL lives in this crate.
mod access;
mod channel;
mod jobs;
mod history;
mod snapshot;
#[cfg(test)]
mod tests;

pub use access::*;
pub use channel::*;
pub use jobs::*;
pub use history::*;
pub use snapshot::*;

use mer_core::{CoreError, Digest, SnapshotId};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

const SCHEMA_VERSION: i64 = 5;
const MIGRATIONS: &[(i64, &str)] = &[(1, include_str!("schema.sql")), (2, include_str!("migration_2.sql")), (3, include_str!("migration_3.sql")), (4, include_str!("migration_4.sql")), (5, include_str!("migration_5.sql"))];

#[derive(Debug, thiserror::Error)]
pub enum MetaError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("invalid: {0}")]
    Invalid(String),
    #[error("blob is being deleted, retry: {0}")]
    Busy(Digest),
    #[error("database corrupt: {0}")]
    Corrupt(&'static str),
    #[error(transparent)]
    Core(#[from] CoreError),
}

pub type Result<T> = std::result::Result<T, MetaError>;

pub struct Meta {
    /// The one connection that writes (and reads, when there are no readers).
    conn: Mutex<Connection>,
    /// Read-only connections, opened when first needed, so a read does not
    /// wait for another read or for a write (WAL lets them run side by side).
    /// Empty for an in-memory database, which cannot be shared.
    readers: Vec<Mutex<Option<Connection>>>,
    path: Option<PathBuf>,
    next_reader: AtomicUsize,
}

/// Read-only connections per database.
const READERS: usize = 8;

/// A transaction. Every typed operation is a method on this.
pub struct Tx<'a> {
    pub(crate) c: &'a Connection,
}

impl Meta {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mut m = Self::init(Connection::open(path.as_ref())?)?;
        m.path = Some(path.as_ref().to_path_buf());
        m.readers = (0..READERS).map(|_| Mutex::new(None)).collect();
        Ok(m)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn open_reader(&self) -> Result<Connection> {
        let path = self.path.as_deref().ok_or(MetaError::Invalid("no database file".into()))?;
        // Never create: a database that went away is an error for a
        // reader, not a new empty file.
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI;
        let c = Connection::open_with_flags(path, flags)?;
        c.busy_timeout(std::time::Duration::from_secs(5))?;
        // A read closure that tried to write would fail here rather than
        // write outside the write lock.
        c.pragma_update(None, "query_only", "ON")?;
        Ok(c)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(MetaError::Invalid(format!(
                "database schema version {version} is newer than this build understands ({SCHEMA_VERSION}); upgrade mer"
            )));
        }
        // Each migration runs in its own transaction together with the version
        // bump, so an interrupted upgrade is simply repeated.
        for (target, sql) in MIGRATIONS {
            if version < *target {
                conn.execute_batch(&format!("BEGIN;\n{sql}\nPRAGMA user_version = {target};\nCOMMIT;"))?;
            }
        }
        Ok(Meta { conn: Mutex::new(conn), readers: Vec::new(), path: None, next_reader: AtomicUsize::new(0) })
    }

    /// Run `f` in one write transaction. Any error rolls everything back.
    pub fn write<T>(&self, f: impl FnOnce(&Tx) -> Result<T>) -> Result<T> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let t = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&Tx { c: &t })?;
        t.commit()?;
        Ok(out)
    }

    /// Run `f` against one consistent view. Nothing is committed.
    pub fn read<T>(&self, f: impl FnOnce(&Tx) -> Result<T>) -> Result<T> {
        if !self.readers.is_empty() {
            // A free reader if there is one, else wait for the next in turn.
            let n = self.readers.len();
            let start = self.next_reader.fetch_add(1, Ordering::Relaxed);
            let mut slot = (0..n)
                .find_map(|i| self.readers[(start + i) % n].try_lock().ok())
                .unwrap_or_else(|| self.readers[start % n].lock().unwrap_or_else(|e| e.into_inner()));
            if slot.is_none() {
                *slot = self.open_reader().ok();
            }
            if let Some(conn) = slot.as_mut() {
                let t = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
                return f(&Tx { c: &t });
            }
            // The reader could not be opened: read through the writer.
        }
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let t = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        f(&Tx { c: &t })
    }
}

pub(crate) fn dig(v: Vec<u8>) -> Result<Digest> {
    Digest::from_slice(&v).map_err(|_| MetaError::Corrupt("digest length"))
}

pub(crate) fn snap_id(v: Vec<u8>) -> Result<SnapshotId> {
    SnapshotId::from_slice(&v).map_err(|_| MetaError::Corrupt("snapshot id length"))
}
