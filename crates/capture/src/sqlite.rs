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

use crate::{CaptureError, io_error, scratch_error};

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
    beside(db_path, "-wal")
}

/// The file SQLite keeps beside a database under `suffix`.
fn beside(db_path: &Path, suffix: &str) -> PathBuf {
    let mut name = db_path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// What a failed read of an agent's database is reported as. SQLite's answer
/// names neither the file nor the system's error, and a failing copy may be
/// our own disk's. So the agent's files are read here directly, to their ends
/// only when SQLite met an IO error or says that the database is corrupt,
/// which is its word for a read the disk refused, too: a plain read that
/// fails for a reason of that file's own
/// ([`CaptureError::unreadable_source`]) is the answer, with its path and its
/// error. When every file reads, SQLite can still be unable
/// to read the database without writing: beside it ([`needs_its_folder`]), or
/// in it ([`needs_a_rollback`]). Those are that database's fault too.
/// Otherwise `what` and SQLite's words stand, and the pass fails as for any
/// other database it cannot use.
fn read_failure(db_path: &Path, what: &str, error: &rusqlite::Error) -> CaptureError {
    let code = error.sqlite_error_code();
    let to_the_end = matches!(
        code,
        Some(rusqlite::ErrorCode::SystemIoFailure | rusqlite::ErrorCode::DatabaseCorrupt)
    );
    let mut every_file_reads = true;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let path = beside(db_path, suffix);
        if let Err(source) = plain_read(&path, to_the_end) {
            every_file_reads &= source.kind() == std::io::ErrorKind::NotFound;
            let error = io_error("reading the database file", &path, source);
            if error.unreadable_source() {
                return error;
            }
        }
    }
    if every_file_reads
        && matches!(
            code,
            Some(rusqlite::ErrorCode::ReadOnly | rusqlite::ErrorCode::CannotOpen)
        )
    {
        let refusal = if let Some(refused) = needs_its_folder(db_path) {
            Some(format!(
                "SQLite must create its log beside it, and its folder refuses: {refused}"
            ))
        } else if needs_a_rollback(error) {
            Some(
                "it was met in the middle of a change, which only a writer can take back; it \
                 reads again once its agent has"
                    .to_owned(),
            )
        } else {
            None
        };
        if let Some(refusal) = refusal {
            return io_error(
                "reading the database",
                db_path,
                std::io::Error::new(std::io::ErrorKind::PermissionDenied, refusal),
            );
        }
    }
    CaptureError::InvalidConfig(format!("{what}: {error}"))
}

/// Whether SQLite met a rollback journal its writer never finished with. Its
/// pages have to be written back before anybody reads the database, and this
/// process never writes an agent's file. The journal itself is no evidence:
/// a writer that takes its change back by itself has removed it by now.
fn needs_a_rollback(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(failure, _)
            if failure.extended_code == rusqlite::ffi::SQLITE_READONLY_ROLLBACK
    )
}

/// The system's refusal to let this process write the folder of a database
/// in WAL mode whose `-wal` or `-shm` is not there. Every reader needs both
/// and creates what is missing, so such a database can be read by nobody who
/// may not write its folder. SQLite's own answer is not proof of that: it is
/// the same when the process has no file handle left.
#[cfg(unix)]
fn needs_its_folder(db_path: &Path) -> Option<std::io::Error> {
    // SQLite keeps the two beside the file a link leads to.
    let db_path = std::fs::canonicalize(db_path).ok()?;
    // Bytes 18 and 19 of the header: 2 is the WAL format.
    let mut header = [0_u8; 20];
    std::fs::File::open(&db_path)
        .and_then(|mut file| file.read_exact(&mut header))
        .ok()?;
    let missing = |suffix| !beside(&db_path, suffix).exists();
    if header[18..] != [2, 2] || !(missing("-wal") || missing("-shm")) {
        return None;
    }
    let refused = rustix::fs::access(db_path.parent()?, rustix::fs::Access::WRITE_OK).err()?;
    matches!(
        refused,
        rustix::io::Errno::ACCESS | rustix::io::Errno::PERM | rustix::io::Errno::ROFS
    )
    .then(|| refused.into())
}

#[cfg(not(unix))]
fn needs_its_folder(_db_path: &Path) -> Option<std::io::Error> {
    None
}

/// Open a file and read its first bytes, or all of it.
fn plain_read(path: &Path, whole: bool) -> std::io::Result<()> {
    let mut file = std::fs::File::open(path)?;
    if whole {
        std::io::copy(&mut file, &mut std::io::sink())?;
    } else {
        let _ = file.read(&mut [0_u8; SQLITE_HEADER.len()])?;
    }
    Ok(())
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
        .map_err(|error| scratch_error("creating snapshot dir for", db_path, error))?;
    let copy = dir.path().join("snapshot.db");
    let source = match rusqlite::Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(connection) => connection,
        Err(_) if !db_path.exists() => return Ok(SnapshotOutcome::Missing),
        Err(error) => {
            let what = format!("opening source snapshot {}", db_path.display());
            return Err(read_failure(db_path, &what, &error));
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
            .map_err(|error| read_failure(db_path, "starting backup", &error))?;
        let mut stalled = 0_u32;
        loop {
            match backup
                .step(256)
                .map_err(|error| read_failure(db_path, "backing up", &error))?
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

    /// SQLite says only "unable to open database file". The file that could
    /// not be read is named, with the system's own error, by reading the
    /// agent's files here. A directory at a sidecar's name stands in for one
    /// this process may not read, so the test needs no file mode.
    #[test]
    fn a_failed_read_names_the_agents_file_that_cannot_be_read() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("agent.db");
        drop(seed_db(&db, false));
        let answer = |code| {
            rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), Some("no".into()))
        };
        let cant_open = answer(rusqlite::ffi::SQLITE_CANTOPEN);
        let io_failed = answer(rusqlite::ffi::SQLITE_IOERR);
        let corrupt = answer(rusqlite::ffi::SQLITE_CORRUPT);

        // Every file reads: the answer stays SQLite's, and fatal.
        for error in [&cant_open, &io_failed, &corrupt] {
            let failure = read_failure(&db, "opening", error);
            assert!(!failure.unreadable_source(), "{failure}");
            assert!(matches!(&failure, CaptureError::InvalidConfig(text) if text == "opening: no"));
        }
        #[cfg(unix)]
        {
            std::fs::create_dir(wal_path(&db)).unwrap();
            for error in [&cant_open, &io_failed, &corrupt] {
                let failure = read_failure(&db, "opening", error);
                assert!(failure.unreadable_source(), "{failure}");
                assert!(failure.to_string().contains("agent.db-wal"), "{failure}");
            }
        }
    }

    /// A sound database in WAL mode, every file of it readable, which SQLite
    /// still cannot read where this process may not create what is missing
    /// beside it. It is a fault of that database, by the copy and in place;
    /// in a folder that can be written the same answers stay fatal.
    #[cfg(unix)]
    #[test]
    fn a_wal_database_whose_folder_cannot_be_written_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        let live = TempDir::new().unwrap();
        let writer = seed_db(&live.path().join("agent.db"), true);
        // Without its log, and with a log and no index of it.
        for files in [&["agent.db"][..], &["agent.db", "agent.db-wal"]] {
            let dir = TempDir::new().unwrap();
            let db = dir.path().join("agent.db");
            for file in files {
                std::fs::copy(live.path().join(file), dir.path().join(file)).unwrap();
            }
            for code in [
                rusqlite::ffi::SQLITE_READONLY_DIRECTORY,
                rusqlite::ffi::SQLITE_CANTOPEN,
            ] {
                let answer = rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None);
                assert!(!read_failure(&db, "backing up", &answer).unreadable_source());
            }

            let mode = |mode| {
                let mode = std::fs::Permissions::from_mode(mode);
                std::fs::set_permissions(dir.path(), mode).unwrap();
            };
            mode(0o555);
            let refuses = std::fs::File::create(dir.path().join("probe")).is_err();
            let copied = snapshot(&db).map(|_| ());
            let in_place = open_in_place(&db).and_then(|outcome| match outcome {
                InPlaceOutcome::Ready(reader) => reader.read(|txn| txn.tables()).map(|_| ()),
                InPlaceOutcome::Missing => panic!("the database is there"),
            });
            mode(0o755);
            if !refuses {
                eprintln!("skipped: this process writes a folder of mode 555 (it runs as root)");
                return;
            }
            for read in [copied, in_place] {
                let failure = read.unwrap_err();
                assert!(failure.unreadable_source(), "{failure}");
                let said = failure.to_string();
                assert!(said.contains(&db.display().to_string()), "{said}");
                assert!(said.contains("its folder refuses"), "{said}");
            }
        }
        drop(writer);
    }

    /// A writer killed in the middle of a change leaves a journal that has to
    /// be rolled back before anybody can read the database, and only a writer
    /// may do that. It costs that database, by the copy and in place, until
    /// its agent opens it again.
    #[test]
    fn a_database_left_in_the_middle_of_a_change_is_unreadable() {
        let live = TempDir::new().unwrap();
        let writer = seed_db(&live.path().join("agent.db"), false);
        // Pages of the open change reach the database, so the journal holds
        // what they replaced.
        writer
            .execute_batch("PRAGMA cache_size = 1; CREATE TABLE more (text TEXT); BEGIN;")
            .unwrap();
        for _ in 0..64 {
            writer
                .execute("INSERT INTO more VALUES (?1)", ["x".repeat(4_000)])
                .unwrap();
        }
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("agent.db");
        for file in ["agent.db", "agent.db-journal"] {
            std::fs::copy(live.path().join(file), dir.path().join(file)).unwrap();
        }
        let read = || {
            let copied = snapshot(&db).map(|_| ());
            let in_place = open_in_place(&db).and_then(|outcome| match outcome {
                InPlaceOutcome::Ready(reader) => reader.read(|txn| txn.tables()).map(|_| ()),
                InPlaceOutcome::Missing => panic!("the database is there"),
            });
            [copied, in_place]
        };
        for read in read() {
            let failure = read.unwrap_err();
            assert!(failure.unreadable_source(), "{failure}");
            let said = failure.to_string();
            assert!(said.contains("in the middle of a change"), "{said}");
        }
        // Its agent opens it, and SQLite takes the change back.
        let kept: i64 = rusqlite::Connection::open(&db)
            .and_then(|agent| agent.query_row("SELECT count(*) FROM more", [], |row| row.get(0)))
            .unwrap();
        assert_eq!(kept, 0);
        for read in read() {
            read.unwrap();
        }
        // It may do so between SQLite's answer and what is made of it.
        let code = rusqlite::ffi::SQLITE_READONLY_ROLLBACK;
        let answer = rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None);
        assert!(read_failure(&db, "reading", &answer).unreadable_source());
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
