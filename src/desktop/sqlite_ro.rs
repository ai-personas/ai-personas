//! Canonical read-only SQLite helpers, RAII deferred read transactions,
//! and cheaply cloneable shared vectors.

use rusqlite::{Connection, OpenFlags};
use std::{ops::Deref, path::Path, sync::Arc, time::Duration};

/// Cheaply cloneable (`O(1)` `Arc`) read-only vector wrapper implementing
/// `Deref<Target = [T]>`, `AsRef<[T]>`, `From<Vec<T>>`, and `&SharedVec<T>: IntoIterator`.
#[derive(Debug)]
pub struct SharedVec<T>(pub Arc<Vec<T>>);

impl<T> SharedVec<T> {
    pub fn from_vec(v: Vec<T>) -> Self {
        Self(Arc::new(v))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> std::slice::Iter<'_, T> {
        self.0.iter()
    }
}

impl<T> Clone for SharedVec<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> Default for SharedVec<T> {
    fn default() -> Self {
        Self(Arc::new(Vec::new()))
    }
}

impl<T> Deref for SharedVec<T> {
    type Target = [T];

    fn deref(&self) -> &Self::Target {
        self.0.as_slice()
    }
}

impl<T> AsRef<[T]> for SharedVec<T> {
    fn as_ref(&self) -> &[T] {
        self.0.as_slice()
    }
}

impl<T> From<Vec<T>> for SharedVec<T> {
    fn from(v: Vec<T>) -> Self {
        Self(Arc::new(v))
    }
}

impl<T> From<Arc<Vec<T>>> for SharedVec<T> {
    fn from(v: Arc<Vec<T>>) -> Self {
        Self(v)
    }
}

impl<T: PartialEq> PartialEq for SharedVec<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<T: Eq> Eq for SharedVec<T> {}

impl<'a, T> IntoIterator for &'a SharedVec<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

/// RAII guard for a `BEGIN DEFERRED` read transaction that issues `ROLLBACK` on
/// drop unless [`commit`](Self::commit) is called.
#[must_use = "dropping a ReadTxGuard immediately rolls back the transaction"]
pub struct ReadTxGuard<'a> {
    conn: &'a Connection,
    active: bool,
}

impl<'a> ReadTxGuard<'a> {
    /// Begins a deferred read transaction on `conn`.
    pub fn begin(conn: &'a Connection) -> rusqlite::Result<Self> {
        conn.prepare_cached("BEGIN DEFERRED")?.execute([])?;
        Ok(Self { conn, active: true })
    }

    /// Commits (closes) the read transaction, issuing a best-effort `ROLLBACK`
    /// if `COMMIT` fails.
    pub fn commit(mut self) -> rusqlite::Result<()> {
        self.active = false;
        let res = self
            .conn
            .prepare_cached("COMMIT")
            .and_then(|mut stmt| stmt.execute([]));
        if let Err(err) = res {
            if let Ok(mut stmt) = self.conn.prepare_cached("ROLLBACK") {
                let _ = stmt.execute([]);
            }
            return Err(err);
        }
        Ok(())
    }
}

impl Drop for ReadTxGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            if let Ok(mut stmt) = self.conn.prepare_cached("ROLLBACK") {
                let _ = stmt.execute([]);
            }
        }
    }
}

/// Opens a SQLite database file in hardened read-only mode
/// (`SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`, `busy_timeout = 5000ms`,
/// `query_only = ON`, `trusted_schema = OFF`, `temp_store = MEMORY`,
/// `cache_size = -2048`, `mmap_size = 0`, 64-slot prepared statement cache).
pub fn open_readonly_db(path: &Path) -> rusqlite::Result<Connection> {
    let init = |conn: Connection| -> rusqlite::Result<Connection> {
        conn.set_prepared_statement_cache_capacity(64);
        conn.busy_timeout(Duration::from_millis(5000))?;
        conn.execute_batch(
            "PRAGMA query_only = ON;\n\
             PRAGMA trusted_schema = OFF;\n\
             PRAGMA temp_store = MEMORY;\n\
             PRAGMA cache_size = -2048;\n\
             PRAGMA mmap_size = 0;",
        )?;
        Ok(conn)
    };
    match Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .and_then(init)
    {
        Ok(conn) => Ok(conn),
        Err(_) => {
            let uri = format!("file:{}?immutable=1", path.display());
            let conn = Connection::open_with_flags(
                uri,
                OpenFlags::SQLITE_OPEN_READ_ONLY
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX
                    | OpenFlags::SQLITE_OPEN_URI,
            )?;
            init(conn)
        }
    }
}
