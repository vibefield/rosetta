//! This test binary owns one copy of SQLite. Exercise real bundled VFSes
//! without changing the SQLite runtime of unrelated daemon tests.
#[path = "../src/admission/sqlite.rs"]
mod sqlite;

use rusqlite::{Connection, ErrorCode};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};

#[derive(Default)]
struct Budget {
    writes: AtomicU64,
    deny: AtomicBool,
}
impl Budget {
    fn take(&self) -> u64 {
        self.writes.swap(0, SeqCst)
    }
}

fn fill_temp(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "
        PRAGMA temp_store=FILE;
        PRAGMA temp.cache_size=4;
        CREATE TEMP TABLE spill(payload BLOB);
        WITH RECURSIVE series(i) AS (
            SELECT 1 UNION ALL SELECT i + 1 FROM series WHERE i < 128
        ) INSERT INTO spill SELECT zeroblob(16384) FROM series;
    ",
    )
}

#[test]
fn managed_sqlite_charges_wal_checkpoint_search_and_scratch_before_writing() {
    let home = tempfile::tempdir().unwrap();
    let scratch = home.path().join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    let budget = Arc::new(Budget::default());
    let observed = budget.clone();
    rosetta_admission::install(Box::new(move |bytes| {
        observed.writes.fetch_add(bytes, SeqCst);
        if observed.deny.load(SeqCst) {
            return Err(io::Error::other("full"));
        }
        Ok(Arc::new(()))
    }))
    .unwrap();
    let path = home.path().join("projection.sqlite");
    Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE messages(payload BLOB)")
        .unwrap();
    assert_eq!(budget.take(), 0, "standalone SQLite keeps its original VFS");
    sqlite::install(&scratch).unwrap();
    assert!(sqlite::install(&scratch).is_err());
    let db = Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    budget.take();
    db.execute_batch("INSERT INTO messages VALUES (zeroblob(524288));")
        .unwrap();
    let wal = home.path().join("projection.sqlite-wal");
    let wal_size = std::fs::metadata(&wal).unwrap().len();
    assert!(wal_size > 524288);
    assert!(budget.take() >= wal_size);
    db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
    assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
    assert!(budget.take() >= 524288, "checkpoint escaped admission");

    // Retaining an old reader forces new commits into the WAL. The WAL
    // bytes remain charged even though the projection file cannot grow.
    let reader = Connection::open(&path).unwrap();
    reader
        .execute_batch("BEGIN; SELECT count(*) FROM messages;")
        .unwrap();
    budget.take();
    db.execute_batch("INSERT INTO messages VALUES(zeroblob(262144))")
        .unwrap();
    let pinned_wal = std::fs::metadata(&wal).unwrap().len();
    assert!(pinned_wal >= 262144 && budget.take() >= pinned_wal);
    assert_eq!(
        reader
            .query_row("SELECT count(*) FROM messages", [], |r| r.get::<_, u64>(0))
            .unwrap(),
        1
    );
    drop(reader);
    db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
    assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);

    // Managed snapshot and RAM publication backups rely on actual VFS
    // writes, even when multiple backup steps write the same pages.
    let snapshot = home.path().join("copy.db");
    let mut copy = Connection::open(&snapshot).unwrap();
    copy.execute_batch("PRAGMA journal_mode=OFF").unwrap();
    budget.take();
    rusqlite::backup::Backup::new(&db, &mut copy)
        .unwrap()
        .run_to_completion(32, std::time::Duration::ZERO, None)
        .unwrap();
    let copy_size = std::fs::metadata(&snapshot).unwrap().len();
    assert!(copy_size > 786432 && budget.take() >= copy_size);

    // Force a second connection to create FTS5 shadow tables, write posting
    // lists and optimize with no journal, like a private search generation.
    let search = home.path().join("private.search");
    let fts = Connection::open(&search).unwrap();
    fts.execute_batch(
        "
        PRAGMA journal_mode=OFF;
        CREATE VIRTUAL TABLE hits USING fts5(prose);
        WITH RECURSIVE series(i) AS (
            SELECT 1 UNION ALL SELECT i + 1 FROM series WHERE i < 2048
        ) INSERT INTO hits SELECT 'document '||i FROM series;
        INSERT INTO hits(hits) VALUES('optimize');
    ",
    )
    .unwrap();
    let size = std::fs::metadata(&search).unwrap().len();
    assert!(size > 4096);
    assert!(budget.take() >= size);
    assert_eq!(
        fts.query_row(
            "SELECT count(*) FROM hits WHERE hits MATCH 'document'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        2048
    );

    // Deny an actual WAL append, leaving no partial logical transaction.
    budget.deny.store(true, SeqCst);
    let err = db
        .execute_batch("INSERT INTO messages VALUES (zeroblob(65536));")
        .unwrap_err();
    assert_eq!(err.sqlite_error_code(), Some(ErrorCode::DiskFull), "{err}");
    assert!(budget.take() > 0);
    assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
    budget.deny.store(false, SeqCst);
    drop(db);
    let reopened = Connection::open(&path).unwrap();
    assert_eq!(
        reopened
            .query_row("SELECT count(*) FROM messages", [], |r| r.get::<_, u64>(0))
            .unwrap(),
        2
    );
    assert_eq!(
        reopened
            .query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );

    budget.take();
    fill_temp(&Connection::open_in_memory().unwrap()).unwrap();
    assert!(budget.take() >= 1_048_576);
    assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);

    // Replacing the scratch path must not let SQLite choose global /tmp.
    std::fs::rename(&scratch, home.path().join("old")).unwrap();
    std::fs::create_dir(&scratch).unwrap();
    let err = fill_temp(&Connection::open_in_memory().unwrap()).unwrap_err();
    assert_eq!(
        err.sqlite_error_code(),
        Some(ErrorCode::CannotOpen),
        "{err}"
    );
    assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
}
