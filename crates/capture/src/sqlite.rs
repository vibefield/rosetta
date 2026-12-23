//! Stable snapshots of agent-owned SQLite databases — the source primitive
//! behind `StreamDriver::SqliteSnapshot` (opencode, hermes).
//!
//! A live database cannot be tailed or copied as unrelated `db`/`-wal` files.
//! SQLite's online backup API supplies the consistency boundary: it reads one
//! committed source snapshot into a private database while the agent may keep
//! writing. Agent crates never see the connection and the source is read-only.
//!
//! Queries are DECLARED by adapters and EXECUTED here: agent crates never
//! see a database handle, and every result row is serialized to one dense
//! JSON object — a record the ordinary `ingest_line` path (and therefore
//! the ledger and rebuild) consumes with no SQLite involvement at all.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::OpenFlags;
use rusqlite::backup::{Backup, StepResult};

use crate::{CaptureError, io_error};

#[cfg(feature = "statement-audit")]
mod audit;
mod in_place;
mod rows;

#[cfg(feature = "statement-audit")]
pub use audit::{StatementAudit, audit_statement};
pub use in_place::{
    Bounds, DbReader, InPlaceOutcome, ReadStats, ReadTxn, open_in_place, open_in_place_bounded,
};

const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";

/// How long a statement waits on another connection's lock before SQLite
/// answers busy. The copy and the in-place reader share it.
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);
/// How many busy answers in a row a read tolerates before it gives up, and
/// the pause before each try again. The copy's backup steps and the in-place
/// reader's transactions share the bound.
const BUSY_STALLS: u32 = 400;
const BUSY_PAUSE: Duration = Duration::from_millis(5);

/// Classification of a walked path before it is admitted as a snapshot
/// source. Database layout globs commonly include sidecars (for example
/// `state.db*`), so matching the glob alone is not proof that a path is a
/// SQLite database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqliteFileStatus {
    Missing,
    Database,
    NotDatabase,
}

/// Read the fixed SQLite header without opening the file as a database.
///
/// Opening an empty lock file through SQLite succeeds by creating an empty
/// database when write access is available, and can therefore turn a layout
/// false-positive into a misleading "no such table" error. Header admission
/// is read-only, bounded, and applies equally to every database adapter.
pub fn sqlite_file_status(path: &Path) -> Result<SqliteFileStatus, CaptureError> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SqliteFileStatus::Missing);
        }
        Err(error) => return Err(io_error("opening SQLite candidate", path, error)),
    };
    let mut header = [0_u8; SQLITE_HEADER.len()];
    match file.read_exact(&mut header) {
        Ok(()) if &header == SQLITE_HEADER => Ok(SqliteFileStatus::Database),
        Ok(()) => Ok(SqliteFileStatus::NotDatabase),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
            Ok(SqliteFileStatus::NotDatabase)
        }
        Err(error) => Err(io_error("reading SQLite candidate", path, error)),
    }
}

/// The sizes and times of a database file set (db + -wal), retained in
/// checkpoints: a pass without an audit budget reads nothing while they are
/// the ones its last read was made under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbStamp(String);

impl DbStamp {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn from_encoded(text: &str) -> Self {
        Self(text.to_string())
    }
}

/// How long a write must lie back before the files' times prove what a read
/// saw. SQLite syncs a commit to its log before any reader can see it, so a
/// read in between finds the old content under the new size and time.
const SETTLED_MS: i64 = 1_000;

/// `modified_ms`, or, while that lies less than a second back, the moment it
/// will have settled. No file shows that time once the moment has come, so
/// what was read under it is read once more.
pub fn settled_ms(modified_ms: i64) -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64);
    let settled = modified_ms + SETTLED_MS;
    if (modified_ms..settled).contains(&now) {
        settled
    } else {
        modified_ms
    }
}

/// Stat the database file set, its times as [`settled_ms`] gives them.
/// `None` if the main db file is missing.
pub fn db_stamp(db_path: &Path) -> Result<Option<DbStamp>, CaptureError> {
    let mut parts = Vec::new();
    for path in [db_path.to_path_buf(), wal_path(db_path)] {
        match std::fs::metadata(&path) {
            Ok(metadata) => {
                parts.push(format!(
                    "{}:{}",
                    metadata.len(),
                    settled_ms(crate::discovery::modified_ms(&metadata))
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if path == db_path {
                    return Ok(None);
                }
                parts.push("absent".to_string());
            }
            Err(error) => return Err(io_error("stating", &path, error)),
        }
    }
    Ok(Some(DbStamp(parts.join("|"))))
}

fn wal_path(db_path: &Path) -> PathBuf {
    let mut name = db_path.as_os_str().to_owned();
    name.push("-wal");
    PathBuf::from(name)
}

/// Is this walked path a database sidecar (`-wal`, `-shm`, `-journal`)
/// rather than a database itself?
pub fn is_db_sidecar(relative_path: &str) -> bool {
    relative_path.ends_with("-wal")
        || relative_path.ends_with("-shm")
        || relative_path.ends_with("-journal")
}

/// A stable private copy of one database, queryable until dropped.
pub struct DbSnapshot {
    // Drop the connection before removing its directory, including on Windows.
    conn: rusqlite::Connection,
    _dir: tempfile::TempDir,
    stamp: DbStamp,
}

/// The snapshot attempt's outcome. `Unstable` means SQLite could not obtain
/// backup progress within a bounded number of lock retries.
pub enum SnapshotOutcome {
    Missing,
    Unstable,
    Ready(Box<DbSnapshot>),
}

pub fn snapshot(db_path: &Path) -> Result<SnapshotOutcome, CaptureError> {
    let Some(stamp) = db_stamp(db_path)? else {
        return Ok(SnapshotOutcome::Missing);
    };
    let dir = crate::scratch::snapshot_dir()
        .map_err(|error| io_error("creating snapshot dir for", db_path, error))?;
    let copy = dir.path().join("snapshot.db");
    let source = match rusqlite::Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(connection) => connection,
        Err(_) if !db_path.exists() => return Ok(SnapshotOutcome::Missing),
        Err(error) => {
            return Err(CaptureError::InvalidConfig(format!(
                "opening source snapshot {}: {error}",
                db_path.display()
            )));
        }
    };
    source
        .busy_timeout(BUSY_TIMEOUT)
        .map_err(|error| CaptureError::InvalidConfig(format!("configuring snapshot: {error}")))?;
    // The managed daemon's VFS reserves actual writes, including replayed
    // pages if a changing source causes this backup to restart.
    let mut conn = rusqlite::Connection::open(&copy)
        .map_err(|error| CaptureError::InvalidConfig(format!("opening snapshot: {error}")))?;
    {
        let backup = Backup::new(&source, &mut conn)
            .map_err(|error| CaptureError::InvalidConfig(format!("starting backup: {error}")))?;
        let mut stalled = 0_u32;
        loop {
            match backup
                .step(256)
                .map_err(|error| CaptureError::InvalidConfig(format!("backing up: {error}")))?
            {
                StepResult::Done => break,
                StepResult::More => stalled = 0,
                StepResult::Busy | StepResult::Locked => {
                    stalled += 1;
                    if stalled > BUSY_STALLS {
                        return Ok(SnapshotOutcome::Unstable);
                    }
                    std::thread::sleep(BUSY_PAUSE);
                }
                _ => return Ok(SnapshotOutcome::Unstable),
            }
        }
    }
    Ok(SnapshotOutcome::Ready(Box::new(DbSnapshot {
        _dir: dir,
        conn,
        stamp,
    })))
}

impl DbSnapshot {
    pub fn stamp(&self) -> &DbStamp {
        &self.stamp
    }

    /// Run one declared query with an optional single text binding, and
    /// serialize each result row to a dense JSON object keyed by column
    /// name. Blobs become `{"$base64": "..."}`; everything else maps to its
    /// natural JSON type. Serialization is deterministic: serde_json orders
    /// object keys, so identical rows always produce identical bytes — the
    /// property the per-session revision hash depends on. Every database
    /// read serializes through `rows`, so the bytes never depend on the read.
    pub fn query_rows(&self, sql: &str, bind: Option<&str>) -> Result<Vec<String>, CaptureError> {
        rows::prepare(&self.conn, sql)
            .and_then(|mut stmt| rows::collect(&mut stmt, bind))
            .map_err(rows::RowsError::into_capture)
    }

    /// The names of the copy's tables (`sqlite_master`, type `table`), listed
    /// as the in-place reader lists them ([`ReadTxn::tables`]).
    pub fn tables(&self) -> Result<std::collections::BTreeSet<String>, CaptureError> {
        rows::tables(&self.conn)
            .map_err(|error| CaptureError::InvalidConfig(format!("listing tables: {error}")))
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn seed_db(path: &Path, wal: bool) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open(path).unwrap();
        if wal {
            conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        }
        conn.execute_batch(
            "CREATE TABLE msg (id INTEGER PRIMARY KEY, session TEXT NOT NULL, body TEXT,
                               data BLOB, score REAL);
             INSERT INTO msg VALUES (1, 's-a', 'hello snapshot', x'0102', 0.5);
             INSERT INTO msg VALUES (2, 's-b', NULL, NULL, NULL);",
        )
        .unwrap();
        conn
    }

    #[test]
    fn snapshot_serializes_rows_deterministically() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("agent.db");
        drop(seed_db(&db, false));

        let SnapshotOutcome::Ready(snapshot) = snapshot(&db).unwrap() else {
            panic!("expected a ready snapshot");
        };
        let rows = snapshot
            .query_rows(
                "SELECT * FROM msg WHERE session = ?1 ORDER BY id",
                Some("s-a"),
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0],
            r#"{"body":"hello snapshot","data":{"$base64":"AQI="},"id":1,"score":0.5,"session":"s-a"}"#
        );
        let all = snapshot
            .query_rows("SELECT id FROM msg ORDER BY id", None)
            .unwrap();
        assert_eq!(all, [r#"{"id":1}"#, r#"{"id":2}"#]);
    }

    #[test]
    fn wal_content_not_yet_checkpointed_is_visible() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("agent.db");
        let conn = seed_db(&db, true);
        conn.execute(
            "INSERT INTO msg VALUES (3, 's-a', 'lives only in the wal', NULL, NULL)",
            [],
        )
        .unwrap();
        // Deliberately no checkpoint and the writer stays open.
        let SnapshotOutcome::Ready(snapshot) = snapshot(&db).unwrap() else {
            panic!("expected a ready snapshot");
        };
        let rows = snapshot
            .query_rows("SELECT COUNT(*) AS n FROM msg", None)
            .unwrap();
        assert_eq!(rows, [r#"{"n":3}"#]);
        drop(conn);
    }

    #[test]
    fn stamps_detect_change_and_missing_dbs_are_reported() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("agent.db");
        assert!(matches!(snapshot(&db).unwrap(), SnapshotOutcome::Missing));
        assert!(db_stamp(&db).unwrap().is_none());

        let conn = seed_db(&db, false);
        let before = db_stamp(&db).unwrap().unwrap();
        assert_eq!(
            DbStamp::from_encoded(before.as_str()).as_str(),
            before.as_str()
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
        conn.execute("INSERT INTO msg VALUES (9, 's-c', 'x', NULL, NULL)", [])
            .unwrap();
        drop(conn);
        let after = db_stamp(&db).unwrap().unwrap();
        assert_ne!(before, after, "a write must change the stamp");
    }

    #[test]
    fn sidecars_are_recognized() {
        assert!(is_db_sidecar("state.db-wal"));
        assert!(is_db_sidecar("state.db-shm"));
        assert!(is_db_sidecar("old.db-journal"));
        assert!(!is_db_sidecar("state.db"));
        assert!(!is_db_sidecar("opencode.db"));
    }

    #[test]
    fn sqlite_candidates_require_the_file_header() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("missing.db");
        assert_eq!(
            sqlite_file_status(&missing).unwrap(),
            SqliteFileStatus::Missing
        );

        let lock = dir.path().join("state.db.fts_rebuild.lock");
        std::fs::write(&lock, b"locked").unwrap();
        assert_eq!(
            sqlite_file_status(&lock).unwrap(),
            SqliteFileStatus::NotDatabase
        );

        let db = dir.path().join("state.db");
        drop(seed_db(&db, false));
        assert_eq!(sqlite_file_status(&db).unwrap(), SqliteFileStatus::Database);
    }
}
