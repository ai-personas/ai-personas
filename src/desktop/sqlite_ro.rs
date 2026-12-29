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

fn has_live_wal(path: &Path) -> bool {
    let mut wal = path.as_os_str().to_os_string();
    wal.push("-wal");
    std::fs::metadata(&wal).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

fn should_try_immutable_fallback(path: &Path, err: &rusqlite::Error) -> bool {
    let is_ro_fs_err = matches!(
        err,
        rusqlite::Error::SqliteFailure(sqlite_err, _)
            if matches!(
                sqlite_err.code,
                rusqlite::ErrorCode::ReadOnly
                    | rusqlite::ErrorCode::PermissionDenied
                    | rusqlite::ErrorCode::CannotOpen
            )
    );
    if !is_ro_fs_err || has_live_wal(path) {
        return false;
    }
    std::fs::File::open(path).is_ok()
}

/// Percent-encode a filesystem path into a SQLite `file:` URI with `?immutable=1`,
/// escaping `%`, `?`, and `#` per SQLite URI filename rules so paths containing
/// URI delimiters are never truncated or misparsed.
fn sqlite_immutable_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len() + 24);
    out.push_str("file:");
    #[cfg(windows)]
    let normalized = raw.replace('\\', "/");
    #[cfg(not(windows))]
    let normalized: &str = raw.as_ref();
    #[cfg(windows)]
    {
        let bytes = normalized.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            out.push_str("///");
        }
    }
    #[cfg(not(windows))]
    {
        if normalized.starts_with('/') {
            // Prefix `//` so `/path` becomes `file:///path` (empty authority,
            // preserving any leading slashes in `normalized`).
            out.push_str("//");
        }
    }
    for ch in normalized.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3F"),
            '#' => out.push_str("%23"),
            _ => out.push(ch),
        }
    }
    out.push_str("?immutable=1");
    out
}

/// Opens a SQLite database file in hardened read-only mode
/// (`SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`, `busy_timeout = 5000ms`,
/// `query_only = ON`, `trusted_schema = OFF`, `temp_store = MEMORY`,
/// `cache_size = -2048`, `mmap_size = 0`, 64-slot prepared statement cache).
///
/// Only falls back to `?immutable=1` when the database file itself is readable,
/// no live non-empty `-wal` file is present, and the standard read-only open
/// failed due to read-only filesystem/SHM permission restrictions.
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
        Err(err) if should_try_immutable_fallback(path, &err) => {
            let uri = sqlite_immutable_uri(path);
            let conn = Connection::open_with_flags(
                uri,
                OpenFlags::SQLITE_OPEN_READ_ONLY
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX
                    | OpenFlags::SQLITE_OPEN_URI,
            )?;
            init(conn)
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::ffi;

    #[test]
    fn sqlite_immutable_uri_percent_encodes_reserved_chars() {
        let p = Path::new("/tmp/work dir/a#b?c%20d.sqlite");
        let uri = sqlite_immutable_uri(p);
        #[cfg(not(windows))]
        assert_eq!(
            uri,
            "file:///tmp/work dir/a%23b%3Fc%2520d.sqlite?immutable=1"
        );
        assert!(uri.contains("%23"));
        assert!(uri.contains("%3F"));
        assert!(uri.contains("%2520"));
        assert!(uri.ends_with("?immutable=1"));

        let rel = Path::new("sub/my#db?100%.sqlite");
        let rel_uri = sqlite_immutable_uri(rel);
        assert_eq!(rel_uri, "file:sub/my%23db%3F100%25.sqlite?immutable=1");
    }

    #[test]
    fn sqlite_immutable_uri_opens_database_with_special_chars() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("notes#1?v=2%test.sqlite");
        {
            let conn = Connection::open(&db_path).expect("create db");
            conn.execute_batch("CREATE TABLE t(x INTEGER); INSERT INTO t VALUES (42);")
                .expect("seed db");
        }
        let uri = sqlite_immutable_uri(&db_path);
        let ro = Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_URI,
        )
        .expect("open via escaped URI");
        let val: i64 = ro
            .query_row("SELECT x FROM t", [], |row| row.get(0))
            .expect("read row");
        assert_eq!(val, 42);
    }

    #[test]
    fn immutable_fallback_blocked_on_busy_missing_and_live_wal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("live.sqlite");
        {
            let conn = Connection::open(&db_path).expect("create db");
            conn.execute_batch("CREATE TABLE t(x INTEGER);")
                .expect("seed");
        }
        let ro_err = rusqlite::Error::SqliteFailure(
            ffi::Error::new(ffi::SQLITE_READONLY),
            None,
        );
        let busy_err = rusqlite::Error::SqliteFailure(
            ffi::Error::new(ffi::SQLITE_BUSY),
            None,
        );
        let missing = dir.path().join("does-not-exist.sqlite");

        assert!(should_try_immutable_fallback(&db_path, &ro_err));
        assert!(!should_try_immutable_fallback(&db_path, &busy_err));
        assert!(!should_try_immutable_fallback(&missing, &ro_err));

        // Simulate a live WAL database with uncheckpointed WAL frames.
        let mut wal_path = db_path.as_os_str().to_os_string();
        wal_path.push("-wal");
        std::fs::write(&wal_path, b"wal-frame-bytes").expect("write wal");
        assert!(has_live_wal(&db_path));
        assert!(!should_try_immutable_fallback(&db_path, &ro_err));
    }

    #[test]
    fn read_tx_guard_commits_and_rolls_back_on_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("tx.sqlite");
        {
            let conn = Connection::open(&db_path).expect("create db");
            conn.execute_batch("CREATE TABLE t(x INTEGER); INSERT INTO t VALUES (7);")
                .expect("seed");
        }
        let conn = open_readonly_db(&db_path).expect("open readonly");
        {
            let tx = ReadTxGuard::begin(&conn).expect("begin");
            let v: i64 = conn
                .query_row("SELECT x FROM t", [], |r| r.get(0))
                .expect("query");
            assert_eq!(v, 7);
            tx.commit().expect("commit");
        }
        {
            let _tx = ReadTxGuard::begin(&conn).expect("begin drop");
            let v: i64 = conn
                .query_row("SELECT x FROM t", [], |r| r.get(0))
                .expect("query");
            assert_eq!(v, 7);
        }
        // After drop rollback, starting another transaction succeeds cleanly.
        let tx = ReadTxGuard::begin(&conn).expect("begin after drop");
        tx.commit().expect("commit after drop");
    }
}
