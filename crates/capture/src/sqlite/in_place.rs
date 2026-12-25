//! Reading an agent's database where it lies: read-only, one read transaction
//! per call, rows serialized exactly as the copy serializes them.
//!
//! [`snapshot`](super::snapshot) copies a whole database before one statement
//! runs, so every session's rows are read to answer for one. A caller that
//! wants a few sessions of a shared database reads them here instead, with
//! statements bound to those sessions. The rules:
//!
//! - The file is opened `READ_ONLY | NO_MUTEX` and never created: a missing
//!   database answers [`InPlaceOutcome::Missing`] and leaves no file behind.
//! - The path is never read as a URI, so neither `immutable=1` nor `nolock=1`
//!   can apply: both skip the locks (and `immutable` the `-wal`), which beside
//!   a live writer gives torn or stale pages. The open passes no
//!   `SQLITE_OPEN_URI`, and that alone is not enough: the bundled SQLite is
//!   built to read any name that begins `file:` as a URI. So a path that is
//!   not absolute is refused; an absolute one begins at its root, never with
//!   `file:`.
//! - The connection runs `PRAGMA query_only = ON` and the reader's busy
//!   timeout ([`Bounds::busy_timeout`]).
//! - [`DbReader::read`] runs its closure inside ONE deferred read transaction:
//!   the first statement takes the snapshot, every statement the closure runs
//!   sees that one committed state, and the transaction ends when the closure
//!   returns. None is held between two reads, so the agent's own writer waits
//!   at most one read: in WAL mode not at all, and in rollback-journal mode a
//!   commit waits for the read to end.
//! - A busy or locked step rolls the transaction back and runs the closure
//!   again, up to the copy's own bound ([`Bounds::COPY`]). Past it the read
//!   answers `Ok(None)`, as the copy answers
//!   [`SnapshotOutcome::Unstable`](super::SnapshotOutcome). Each busy answer
//!   comes only after the busy timeout has run out, so under a lock another
//!   connection holds throughout, that end comes after some 13 minutes, as
//!   the copy's does. [`open_in_place_bounded`] reads with a bound of its
//!   caller's.
//!
//! Opening may create `-wal`/`-shm` beside the database when they are absent,
//! as the copy's own source connection does; a `-shm` is never a watch hint.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, ErrorCode, OpenFlags, StatementStatus};

use super::rows::{self, RowsError};
use super::{BUSY_PAUSE, BUSY_STALLS, BUSY_TIMEOUT, DbStamp, db_stamp, read_failure};
use crate::CaptureError;

/// The in-place open's outcome.
pub enum InPlaceOutcome {
    Missing,
    Ready(Box<DbReader>),
}

/// What a reader has run, summed over every read it made, retries included.
/// It counts the statements [`ReadTxn::query_rows`] ran, their rows, and
/// SQLite's `SQLITE_STMTSTATUS_FULLSCAN_STEP`: the steps a loop took through
/// a table (or an index) it reads from end to end. The schema reads
/// ([`ReadTxn::schema_version`], [`ReadTxn::tables`]) are not counted, so a
/// full-scan count measures the declared statements alone.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReadStats {
    pub statements: u64,
    pub rows: u64,
    pub fullscan_steps: u64,
}

/// One agent database, opened read-only where it lies.
pub struct DbReader {
    path: PathBuf,
    conn: Connection,
    stamp: DbStamp,
    bounds: Bounds,
    stats: Cell<ReadStats>,
}

/// The statements of one [`DbReader::read`], all inside its one transaction.
pub struct ReadTxn<'r> {
    path: &'r Path,
    conn: &'r Connection,
    stats: &'r Cell<ReadStats>,
    busy: Cell<bool>,
}

/// How long a statement waits on another connection's lock, how many busy
/// answers a read tolerates, and the pause between two tries.
///
/// A read runs its closure at most `stalls + 1` times, and each busy answer
/// comes once `busy_timeout` has run out. So under a lock that another
/// connection holds throughout, a read answers `Ok(None)` after about
/// `(stalls + 1) × busy_timeout + stalls × pause`: some 13.4 minutes with
/// [`Bounds::COPY`]. A caller that must reach that answer sooner, a test of
/// what follows an unstable read for one, opens with a bound of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    pub busy_timeout: Duration,
    pub stalls: u32,
    pub pause: Duration,
}

impl Bounds {
    /// The copy's own bound: a read gives up where a copy would. It is the
    /// bound [`open_in_place`] reads with.
    pub const COPY: Self = Self {
        busy_timeout: BUSY_TIMEOUT,
        stalls: BUSY_STALLS,
        pause: BUSY_PAUSE,
    };
}

/// Open `db_path` for reading in place, with the copy's own bound.
/// `Missing` when there is no database file; nothing is created, ever. A
/// path that is not absolute is refused (see the module's rules).
pub fn open_in_place(db_path: &Path) -> Result<InPlaceOutcome, CaptureError> {
    open_in_place_bounded(db_path, Bounds::COPY)
}

/// [`open_in_place`], reading with `bounds` instead of the copy's own.
pub fn open_in_place_bounded(
    db_path: &Path,
    bounds: Bounds,
) -> Result<InPlaceOutcome, CaptureError> {
    // The bundled SQLite reads a name that begins `file:` as a URI whatever
    // the open's flags say, so `file:x.db?immutable=1` would skip the locks.
    // An absolute path cannot begin that way.
    if !db_path.is_absolute() {
        return Err(CaptureError::InvalidConfig(format!(
            "a database is read in place by its absolute path, and {} is not absolute",
            db_path.display()
        )));
    }
    let Some(stamp) = db_stamp(db_path)? else {
        return Ok(InPlaceOutcome::Missing);
    };
    // No SQLITE_OPEN_CREATE (a missing file stays missing) and no
    // SQLITE_OPEN_URI; with the absolute path above, no query parameter of
    // the path is ever honoured.
    let conn = match Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(conn) => conn,
        Err(_) if !db_path.exists() => return Ok(InPlaceOutcome::Missing),
        Err(error) => {
            let what = format!("opening {} in place", db_path.display());
            return Err(read_failure(db_path, &what, &error));
        }
    };
    conn.busy_timeout(bounds.busy_timeout)
        .map_err(|error| failed("configuring an in-place read", error))?;
    conn.execute_batch("PRAGMA query_only = ON")
        .map_err(|error| failed("configuring an in-place read", error))?;
    Ok(InPlaceOutcome::Ready(Box::new(DbReader {
        path: db_path.to_path_buf(),
        conn,
        stamp,
        bounds,
        stats: Cell::new(ReadStats::default()),
    })))
}

enum Attempt<T> {
    Read(T),
    Busy,
}

impl DbReader {
    /// The database's stamp when it was opened (diagnostic, as the copy's).
    pub fn stamp(&self) -> &DbStamp {
        &self.stamp
    }

    /// Run `f` inside one read transaction: every statement it runs sees one
    /// committed state of the database. `Ok(None)`: busy past the reader's
    /// bound ([`Bounds::COPY`] unless it was opened with
    /// [`open_in_place_bounded`]). A busy or locked step anywhere rolls back
    /// and runs `f` again, so `f` must build its answer afresh on every call.
    /// An error from `f` rolls back and is returned as it is. Reads do not
    /// nest.
    pub fn read<T>(
        &self,
        mut f: impl FnMut(&ReadTxn<'_>) -> Result<T, CaptureError>,
    ) -> Result<Option<T>, CaptureError> {
        if !self.conn.is_autocommit() {
            return Err(CaptureError::InvalidConfig(
                "a read is already open on this database; reads do not nest".to_string(),
            ));
        }
        let mut stalled = 0_u32;
        loop {
            match self.attempt(&mut f)? {
                Attempt::Read(value) => return Ok(Some(value)),
                Attempt::Busy => {
                    stalled += 1;
                    if stalled > self.bounds.stalls {
                        return Ok(None);
                    }
                    std::thread::sleep(self.bounds.pause);
                }
            }
        }
    }

    /// What every read so far has run.
    pub fn stats(&self) -> ReadStats {
        self.stats.get()
    }

    fn attempt<T, F>(&self, f: &mut F) -> Result<Attempt<T>, CaptureError>
    where
        F: FnMut(&ReadTxn<'_>) -> Result<T, CaptureError>,
    {
        if let Err(error) = self.conn.execute_batch("BEGIN DEFERRED") {
            return if is_busy(&error) {
                Ok(Attempt::Busy)
            } else {
                Err(failed("beginning a read", error))
            };
        }
        let mut open = Open {
            conn: &self.conn,
            settled: false,
        };
        let txn = ReadTxn {
            path: &self.path,
            conn: &self.conn,
            stats: &self.stats,
            busy: Cell::new(false),
        };
        let outcome = f(&txn);
        if txn.busy.get() {
            open.roll_back()?;
            return Ok(Attempt::Busy);
        }
        let value = match outcome {
            Ok(value) => value,
            Err(error) => {
                open.roll_back()?;
                return Err(error);
            }
        };
        match self.conn.execute_batch("COMMIT") {
            Ok(()) => {
                open.settled = true;
                Ok(Attempt::Read(value))
            }
            Err(error) if is_busy(&error) => {
                open.roll_back()?;
                Ok(Attempt::Busy)
            }
            Err(error) => {
                open.roll_back()?;
                Err(failed("ending a read", error))
            }
        }
    }
}

impl ReadTxn<'_> {
    /// `PRAGMA schema_version`, read in this transaction: a plan chosen on it
    /// runs against the same schema.
    pub fn schema_version(&self) -> Result<i64, CaptureError> {
        self.ensure_open()?;
        self.conn
            .query_row("PRAGMA schema_version", [], |row| row.get(0))
            .map_err(|error| self.failed("reading the schema version", error))
    }

    /// The names of the database's tables (`sqlite_master`, type `table`),
    /// read in this transaction.
    pub fn tables(&self) -> Result<BTreeSet<String>, CaptureError> {
        self.ensure_open()?;
        rows::tables(self.conn).map_err(|error| self.failed("listing tables", error))
    }

    /// Run one declared statement with an optional single text binding
    /// (`?1`). The bytes equal [`DbSnapshot::query_rows`](super::DbSnapshot::query_rows)'s
    /// for the same rows: both serialize through one module.
    pub fn query_rows(&self, sql: &str, bind: Option<&str>) -> Result<Vec<String>, CaptureError> {
        self.ensure_open()?;
        let mut stmt = rows::prepare(self.conn, sql).map_err(|error| self.refused(error))?;
        let result = rows::collect(&mut stmt, bind);
        let fullscan_steps = stmt.get_status(StatementStatus::FullscanStep);
        drop(stmt);
        let mut stats = self.stats.get();
        stats.statements += 1;
        stats.fullscan_steps += u64::from(fullscan_steps.cast_unsigned());
        if let Ok(rows) = &result {
            stats.rows += rows.len() as u64;
        }
        self.stats.set(stats);
        let rows = result.map_err(|error| self.refused(error))?;
        // A statement that ended the transaction (COMMIT, ROLLBACK, END)
        // would leave every later statement on a state of its own.
        self.ensure_open()?;
        Ok(rows)
    }

    fn ensure_open(&self) -> Result<(), CaptureError> {
        if self.conn.is_autocommit() {
            return Err(CaptureError::InvalidConfig(
                "the read transaction was ended by a statement inside it".to_string(),
            ));
        }
        Ok(())
    }

    fn refused(&self, error: RowsError) -> CaptureError {
        if is_busy(error.sqlite()) {
            self.busy.set(true);
        }
        read_failure(self.path, &error.what(), error.sqlite())
    }

    fn failed(&self, what: &str, error: rusqlite::Error) -> CaptureError {
        if is_busy(&error) {
            self.busy.set(true);
        }
        read_failure(self.path, what, &error)
    }
}

/// The open read transaction. It is rolled back unless it was committed, a
/// closure that panics included, so no transaction outlives its read.
struct Open<'c> {
    conn: &'c Connection,
    settled: bool,
}

impl Open<'_> {
    fn roll_back(&mut self) -> Result<(), CaptureError> {
        if self.conn.is_autocommit() {
            self.settled = true;
            return Ok(());
        }
        let result = self
            .conn
            .execute_batch("ROLLBACK")
            .map_err(|error| failed("rolling a read back", error));
        self.settled = result.is_ok();
        result
    }
}

impl Drop for Open<'_> {
    fn drop(&mut self) {
        if !self.settled && !self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

fn failed(what: &str, error: rusqlite::Error) -> CaptureError {
    CaptureError::InvalidConfig(format!("{what}: {error}"))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Instant;

    use tempfile::TempDir;

    use super::*;
    use crate::sqlite::{SnapshotOutcome, snapshot};

    #[derive(Clone, Copy)]
    enum Journal {
        Wal,
        Rollback,
    }

    fn seed(path: &Path, journal: Journal) -> Connection {
        let conn = Connection::open(path).unwrap();
        if matches!(journal, Journal::Wal) {
            conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        }
        conn.execute_batch(
            "CREATE TABLE msg (id INTEGER PRIMARY KEY, session TEXT NOT NULL, body TEXT,
                               data BLOB, score REAL);
             INSERT INTO msg VALUES (1, 's-a', 'hello in place', x'0102', 0.5);
             INSERT INTO msg VALUES (2, 's-b', NULL, NULL, NULL);",
        )
        .unwrap();
        conn
    }

    fn ready(path: &Path) -> Box<DbReader> {
        match open_in_place(path).unwrap() {
            InPlaceOutcome::Ready(reader) => reader,
            InPlaceOutcome::Missing => panic!("{} should open", path.display()),
        }
    }

    /// Wait for what another thread makes so. The ceiling means broken,
    /// never slow.
    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done() {
            assert!(Instant::now() < deadline, "{what}: not so after 30 s");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn count(txn: &ReadTxn<'_>) -> Result<Vec<String>, CaptureError> {
        txn.query_rows("SELECT COUNT(*) AS n FROM msg", None)
    }

    #[test]
    fn reads_wal_content_not_yet_checkpointed() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("agent.db");
        let writer = seed(&db, Journal::Wal);
        writer
            .execute(
                "INSERT INTO msg VALUES (3, 's-a', 'lives only in the wal', NULL, NULL)",
                [],
            )
            .unwrap();
        // No checkpoint, and the writer stays open.
        let wal = std::fs::metadata(dir.path().join("agent.db-wal")).unwrap();
        assert!(wal.len() > 0, "the row sits in the -wal");

        let reader = ready(&db);
        let rows = reader
            .read(|txn| {
                txn.query_rows(
                    "SELECT id, body FROM msg WHERE session = ?1 ORDER BY id",
                    Some("s-a"),
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            rows,
            [
                r#"{"body":"hello in place","id":1}"#,
                r#"{"body":"lives only in the wal","id":3}"#
            ]
        );
        drop(writer);
    }

    #[test]
    fn a_live_writer_never_errs_and_each_read_is_one_committed_prefix() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("agent.db");
        let setup = Connection::open(&db).unwrap();
        setup.pragma_update(None, "journal_mode", "WAL").unwrap();
        setup
            .execute_batch(
                "CREATE TABLE session (id TEXT PRIMARY KEY, turns INTEGER NOT NULL);
                 CREATE TABLE message (session TEXT NOT NULL, seq INTEGER NOT NULL, body TEXT,
                                       PRIMARY KEY (session, seq));
                 INSERT INTO session VALUES ('a', 0), ('b', 0);",
            )
            .unwrap();

        // Each commit adds one turn to BOTH sessions: a message, and the
        // session row's count of them.
        let stop = Arc::new(AtomicBool::new(false));
        let commits = Arc::new(AtomicU64::new(0));
        let mut writer = Some({
            let (db, stop, commits) = (db.clone(), stop.clone(), commits.clone());
            thread::spawn(move || -> Result<u64, String> {
                let conn = Connection::open(&db).map_err(|error| error.to_string())?;
                conn.busy_timeout(Duration::from_millis(100))
                    .map_err(|error| error.to_string())?;
                let mut turn = 0_u64;
                while !stop.load(Ordering::SeqCst) {
                    turn += 1;
                    conn.execute_batch(&format!(
                        "BEGIN IMMEDIATE;
                         INSERT INTO message VALUES ('a', {turn}, 'turn {turn}');
                         UPDATE session SET turns = {turn} WHERE id = 'a';
                         INSERT INTO message VALUES ('b', {turn}, 'turn {turn}');
                         UPDATE session SET turns = {turn} WHERE id = 'b';
                         COMMIT;"
                    ))
                    .map_err(|error| format!("commit {turn}: {error}"))?;
                    commits.store(turn, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(1));
                }
                Ok(turn)
            })
        });

        let reader = ready(&db);
        let mut last = 0_u64;
        for _ in 0..200 {
            // Each read waits for a commit it has not seen, so the 200 reads
            // meet 200 different states of a database being written.
            let running = writer.as_ref().unwrap();
            wait_until("the writer's next commit", || {
                commits.load(Ordering::SeqCst) > last || running.is_finished()
            });
            if commits.load(Ordering::SeqCst) <= last {
                let stopped = writer.take().unwrap().join();
                panic!("the writer stopped: {stopped:?}");
            }
            let (session, messages) = reader
                .read(|txn| {
                    let session =
                        txn.query_rows("SELECT turns FROM session WHERE id = ?1", Some("a"))?;
                    let messages = txn.query_rows(
                        "SELECT seq FROM message WHERE session = ?1 ORDER BY seq",
                        Some("a"),
                    )?;
                    Ok((session, messages))
                })
                .unwrap()
                .expect("a WAL read is never busy past the bound");
            let turns: serde_json::Value = serde_json::from_str(&session[0]).unwrap();
            let turns = turns["turns"].as_u64().unwrap();
            let prefix: Vec<String> = (1..=turns)
                .map(|seq| format!(r#"{{"seq":{seq}}}"#))
                .collect();
            assert_eq!(
                messages, prefix,
                "the session row and its messages come from one commit"
            );
            assert!(turns > last, "a read sees the commit it waited for");
            last = turns;
        }
        stop.store(true, Ordering::SeqCst);
        let committed = writer
            .take()
            .unwrap()
            .join()
            .unwrap()
            .expect("the writer never errs");
        assert!(committed >= last);
        assert!(reader.stats().statements >= 400);
    }

    #[test]
    fn a_rollback_journal_writer_commits_once_the_read_ends() {
        // A busy handler that waits up to 2 s, as a 2 s busy timeout does,
        // and says that the writer had to wait.
        static WRITER_WAITED: AtomicBool = AtomicBool::new(false);
        fn two_second_busy_timeout(tries: i32) -> bool {
            WRITER_WAITED.store(true, Ordering::SeqCst);
            if tries >= 2_000 {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
            true
        }

        let dir = TempDir::new().unwrap();
        let db = dir.path().join("agent.db");
        drop(seed(&db, Journal::Rollback));
        let committed = Arc::new(AtomicBool::new(false));
        let (go, went) = mpsc::channel::<()>();
        let writer = {
            let (db, committed) = (db.clone(), committed.clone());
            thread::spawn(move || -> rusqlite::Result<()> {
                let mut conn = Connection::open(&db)?;
                conn.busy_handler(Some(two_second_busy_timeout))?;
                went.recv().expect("the reader says go");
                conn.execute_batch(
                    "BEGIN IMMEDIATE;
                     INSERT INTO msg VALUES (3, 's-a', 'after the read', NULL, NULL);
                     COMMIT;",
                )?;
                committed.store(true, Ordering::SeqCst);
                Ok(())
            })
        };

        let reader = ready(&db);
        let mut go = Some(go);
        let (before, after) = reader
            .read(|txn| {
                let before = count(txn)?;
                if let Some(go) = go.take() {
                    go.send(()).unwrap();
                }
                wait_until("the writer waits on the read", || {
                    WRITER_WAITED.load(Ordering::SeqCst)
                });
                assert!(
                    !committed.load(Ordering::SeqCst),
                    "no commit lands while the read holds its lock"
                );
                let after = count(txn)?;
                Ok((before, after))
            })
            .unwrap()
            .unwrap();
        assert_eq!(before, [r#"{"n":2}"#]);
        assert_eq!(after, [r#"{"n":2}"#], "one state for the whole read");

        writer
            .join()
            .unwrap()
            .expect("the writer commits within its 2 s once the read has ended");
        assert!(committed.load(Ordering::SeqCst));
        let now = reader.read(count).unwrap().unwrap();
        assert_eq!(now, [r#"{"n":3}"#]);
    }

    #[test]
    fn query_only_refuses_a_write_sent_through_a_read() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("agent.db");
        drop(seed(&db, Journal::Wal));
        let reader = ready(&db);

        let pragma = reader
            .read(|txn| txn.query_rows("PRAGMA query_only", None))
            .unwrap()
            .unwrap();
        assert_eq!(pragma, [r#"{"query_only":1}"#]);

        let Err(error) = reader.read(|txn| {
            txn.query_rows(
                "INSERT INTO msg VALUES (7, 's-z', 'refused', NULL, NULL)",
                None,
            )
        }) else {
            panic!("a write through a read must fail");
        };
        assert!(error.to_string().contains("readonly"), "{error}");

        let rows = reader.read(count).unwrap().unwrap();
        assert_eq!(rows, [r#"{"n":2}"#], "nothing was written");
        let direct: i64 = Connection::open(&db)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM msg", [], |row| row.get(0))
            .unwrap();
        assert_eq!(direct, 2);
    }

    #[test]
    fn a_statement_that_ends_the_transaction_is_refused() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("agent.db");
        drop(seed(&db, Journal::Rollback));
        let reader = ready(&db);

        let Err(error) = reader.read(|txn| {
            count(txn)?;
            txn.query_rows("COMMIT", None)?;
            count(txn)
        }) else {
            panic!("a read cannot be ended from inside");
        };
        assert!(error.to_string().contains("ended"), "{error}");
        // Nothing is left open: the next read is an ordinary one.
        assert_eq!(reader.read(count).unwrap().unwrap(), [r#"{"n":2}"#]);
    }

    #[test]
    fn a_missing_database_is_missing_and_no_file_appears() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("agent.db");
        let names = || -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        assert!(matches!(
            open_in_place(&db).unwrap(),
            InPlaceOutcome::Missing
        ));
        assert_eq!(names(), Vec::<String>::new(), "no db, no -wal, no -shm");

        // A sidecar alone is not a database either, and stays alone.
        std::fs::write(dir.path().join("agent.db-wal"), b"").unwrap();
        assert!(matches!(
            open_in_place(&db).unwrap(),
            InPlaceOutcome::Missing
        ));
        assert_eq!(names(), ["agent.db-wal"]);
    }

    #[test]
    fn schema_version_moves_after_a_migration_and_holds_inside_a_read() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("agent.db");
        let writer = seed(&db, Journal::Wal);
        let reader = ready(&db);
        let only_msg = BTreeSet::from(["msg".to_string()]);

        let mut migrated = false;
        let (version, tables, held_version, held_tables) = reader
            .read(|txn| {
                let version = txn.schema_version()?;
                let tables = txn.tables()?;
                // The agent migrates while the read is open: WAL lets it
                // commit, and the read keeps its own state.
                if !migrated {
                    writer
                        .execute_batch(
                            "ALTER TABLE msg ADD COLUMN model TEXT;
                             CREATE TABLE turn (id INTEGER PRIMARY KEY);",
                        )
                        .unwrap();
                    migrated = true;
                }
                Ok((version, tables, txn.schema_version()?, txn.tables()?))
            })
            .unwrap()
            .unwrap();
        assert_eq!(tables, only_msg);
        assert_eq!(
            held_version, version,
            "the schema is read in the transaction"
        );
        assert_eq!(held_tables, only_msg);

        let (moved, now, rows) = reader
            .read(|txn| {
                Ok((
                    txn.schema_version()?,
                    txn.tables()?,
                    txn.query_rows("SELECT * FROM msg WHERE id = 2", None)?,
                ))
            })
            .unwrap()
            .unwrap();
        assert!(moved > version, "{moved} after {version}");
        assert_eq!(now, BTreeSet::from(["msg".to_string(), "turn".to_string()]));
        assert_eq!(
            rows,
            [r#"{"body":null,"data":null,"id":2,"model":null,"score":null,"session":"s-b"}"#]
        );
        drop(writer);
    }

    #[test]
    fn rows_serialize_byte_identical_to_the_copy() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("kinds.db");
        drop(rows::seed_value_kinds(&db));
        let SnapshotOutcome::Ready(copy) = snapshot(&db).unwrap() else {
            panic!("expected a ready snapshot");
        };
        let reader = ready(&db);
        let statements = [
            ("SELECT * FROM kinds ORDER BY id", None),
            (
                "SELECT * FROM kinds WHERE session = ?1 ORDER BY id",
                Some("s-b"),
            ),
            ("SELECT b, r, n, id FROM kinds ORDER BY id DESC", None),
            (
                "SELECT x'00ff' AS bytes, -2.5 AS half, NULL AS empty, -7 AS whole, 'é' AS word",
                None,
            ),
            ("SELECT id FROM kinds WHERE session = ?1", Some("nobody")),
        ];
        let in_place = reader
            .read(|txn| {
                statements
                    .iter()
                    .map(|(sql, bind)| txn.query_rows(sql, *bind))
                    .collect::<Result<Vec<_>, _>>()
            })
            .unwrap()
            .unwrap();
        for ((sql, bind), rows) in statements.iter().zip(&in_place) {
            assert_eq!(rows, &copy.query_rows(sql, *bind).unwrap(), "{sql}");
        }
        assert_eq!(in_place[0].len(), 5, "every value kind was compared");
        assert!(in_place[4].is_empty());
    }

    #[test]
    fn the_copy_and_the_reader_list_the_same_tables() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("tables.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE b (id INTEGER PRIMARY KEY);
             CREATE TABLE a (id INTEGER PRIMARY KEY, b INTEGER);
             CREATE INDEX a_b ON a (b);
             CREATE VIEW v AS SELECT id FROM a;",
        )
        .unwrap();
        drop(conn);
        let SnapshotOutcome::Ready(copy) = snapshot(&db).unwrap() else {
            panic!("expected a ready snapshot");
        };
        let reader = ready(&db);
        let listed = reader.read(|txn| txn.tables()).unwrap().unwrap();
        // Tables alone: an index or a view is not one.
        assert_eq!(listed, BTreeSet::from(["a".to_string(), "b".to_string()]));
        assert_eq!(copy.tables().unwrap(), listed);
        // Listing the tables is no declared statement.
        assert_eq!(reader.stats(), ReadStats::default());
    }

    #[test]
    fn stats_count_statements_rows_and_full_scan_steps() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("kinds.db");
        drop(rows::seed_value_kinds(&db));
        let reader = ready(&db);
        assert_eq!(reader.stats(), ReadStats::default());

        // A key lookup steps through nothing; the schema reads are not counted.
        reader
            .read(|txn| {
                txn.schema_version()?;
                txn.tables()?;
                txn.query_rows("SELECT id FROM kinds WHERE id = ?1", Some("3"))
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            reader.stats(),
            ReadStats {
                statements: 1,
                rows: 1,
                fullscan_steps: 0
            }
        );

        // An unindexed filter reads the table from end to end.
        reader
            .read(|txn| txn.query_rows("SELECT id FROM kinds WHERE label IS NULL", None))
            .unwrap()
            .unwrap();
        let stats = reader.stats();
        assert_eq!((stats.statements, stats.rows), (2, 2));
        assert!(stats.fullscan_steps > 0, "{stats:?}");
    }

    #[test]
    fn a_busy_step_rolls_back_and_runs_the_closure_again() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("agent.db");
        drop(seed(&db, Journal::Rollback));
        let (locked, is_locked) = mpsc::channel::<()>();
        let (release, is_released) = mpsc::channel::<()>();
        let (released, has_released) = mpsc::channel::<()>();
        let holder = {
            let db = db.clone();
            thread::spawn(move || -> rusqlite::Result<()> {
                let conn = Connection::open(&db)?;
                conn.execute_batch("BEGIN EXCLUSIVE")?;
                locked.send(()).unwrap();
                is_released.recv().unwrap();
                conn.execute_batch("COMMIT")?;
                released.send(()).unwrap();
                Ok(())
            })
        };
        is_locked
            .recv_timeout(Duration::from_secs(30))
            .expect("the holder takes its lock");

        let reader = ready(&db);
        let mut calls = 0;
        let mut release = Some(release);
        let answer = reader
            .read(|txn| {
                calls += 1;
                let rows = txn.query_rows("SELECT id FROM msg ORDER BY id", None);
                if let Some(release) = release.take() {
                    let error = rows.as_ref().expect_err("the first call meets the lock");
                    assert!(error.to_string().contains("locked"), "{error}");
                    release.send(()).unwrap();
                    has_released
                        .recv_timeout(Duration::from_secs(30))
                        .expect("the holder lets go");
                }
                rows
            })
            .unwrap();
        assert_eq!(calls, 2, "run once more after the busy answer");
        assert_eq!(
            answer,
            Some(vec![r#"{"id":1}"#.to_string(), r#"{"id":2}"#.to_string()]),
            "the second answer is the read's"
        );
        holder.join().unwrap().unwrap();
    }

    #[test]
    fn busy_past_the_bound_answers_none_and_leaves_nothing_open() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("agent.db");
        let holder = seed(&db, Journal::Rollback);
        holder.execute_batch("BEGIN EXCLUSIVE").unwrap();

        let bounds = Bounds {
            busy_timeout: Duration::from_millis(1),
            stalls: 3,
            pause: Duration::from_millis(1),
        };
        let InPlaceOutcome::Ready(reader) = open_in_place_bounded(&db, bounds).unwrap() else {
            panic!("expected a reader");
        };
        let mut calls = 0;
        let answer = reader
            .read(|txn| {
                calls += 1;
                count(txn)
            })
            .unwrap();
        assert_eq!(answer, None);
        assert_eq!(
            calls, 4,
            "the first try, then one per stall the bound allows"
        );

        holder.execute_batch("COMMIT").unwrap();
        assert_eq!(reader.read(count).unwrap().unwrap(), [r#"{"n":2}"#]);
    }

    #[test]
    fn the_default_open_reads_with_the_copys_own_bound() {
        assert_eq!(
            Bounds::COPY,
            Bounds {
                busy_timeout: Duration::from_secs(2),
                stalls: 400,
                pause: Duration::from_millis(5),
            }
        );
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("agent.db");
        drop(seed(&db, Journal::Rollback));
        assert_eq!(ready(&db).bounds, Bounds::COPY);
    }

    #[test]
    fn a_path_that_is_not_absolute_is_refused_before_anything_is_opened() {
        // The bundled SQLite reads a name that begins `file:` as a URI, and
        // `immutable=1` would skip the locks and the `-wal`.
        let short = Bounds {
            busy_timeout: Duration::from_millis(1),
            stalls: 0,
            pause: Duration::from_millis(1),
        };
        for name in ["file:agent.db?immutable=1", "agent.db", "./agent.db"] {
            let relative = Path::new(name);
            for outcome in [
                open_in_place(relative),
                open_in_place_bounded(relative, short),
            ] {
                let Err(error) = outcome else {
                    panic!("{name} must be refused");
                };
                assert!(error.to_string().contains("absolute"), "{name}: {error}");
            }
            assert!(!relative.exists(), "{name}: nothing was created");
        }
    }

    #[test]
    fn a_reader_moves_between_threads_and_reads_do_not_nest() {
        fn send<T: Send>(value: T) -> T {
            value
        }
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("agent.db");
        drop(seed(&db, Journal::Rollback));
        let reader = send(ready(&db));
        let reader = thread::spawn(move || reader).join().unwrap();

        let Err(error) = reader.read(|_| reader.read(count)) else {
            panic!("a read inside a read must fail");
        };
        assert!(error.to_string().contains("do not nest"), "{error}");
        assert_eq!(reader.read(count).unwrap().unwrap(), [r#"{"n":2}"#]);
        assert!(
            reader.stamp().as_str().contains('|'),
            "db and -wal are stamped"
        );
    }
}
