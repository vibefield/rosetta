//! The commit watermark every timeline read binds. Each page read and each
//! entry read asks [`session_watermark`] for its session, so the statement
//! seeks that session's cursors on `ingest_cursor_session` and never scans
//! the cursor table: a scan costs every read tens of milliseconds at tens of
//! thousands of sources, and seconds on a cold page cache.

use rosetta_core::IngestOp;
use rosetta_core::rows::{RuntimeRow, SessionRole, SessionRow, StreamState};
use rusqlite::{Connection, StatementStatus};

use super::*;
use crate::{Batch, Store};

const RUNTIME: &str = "rt";

fn runtime() -> IngestOp {
    IngestOp::Runtime(RuntimeRow {
        id: RUNTIME.into(),
        kind: "claude-code".into(),
        data_root: "~/.claude".into(),
        enabled: true,
        account: None,
        config: None,
        skills: None,
        versions_seen: None,
        discovered_at: 1,
        label: None,
        provenance: Default::default(),
    })
}

fn session_row(id: &str) -> IngestOp {
    IngestOp::SessionMeta(SessionRow {
        id: id.into(),
        native_session_id: id.into(),
        runtime_id: RUNTIME.into(),
        project_id: None,
        cwd: None,
        parent_session_id: None,
        delegation: None,
        root_session_id: id.into(),
        role: SessionRole::Main,
        title: None,
        summary: None,
        started_at: 1,
        updated_at: 1,
        activity: None,
        stream_state: StreamState::Indexed,
    })
}

/// `sessions` sessions, each with one source bound to it; the first has a
/// second source, and one more source is bound to no session.
fn with_sources(mut store: Store, sessions: usize) -> Store {
    let mut ops = vec![runtime()];
    ops.extend((0..sessions).map(|index| session_row(&format!("s{index:05}"))));
    store
        .apply(&Batch {
            ops,
            ..Batch::default()
        })
        .unwrap();
    store
        .conn()
        .execute_batch(
            "INSERT INTO ingest_cursor
               (runtime_id, stream, path, session_id, active_generation, highest_generation,
                checkpoint)
             SELECT runtime_id, 'transcript', id || '.jsonl', id, 1, 1, '{}'
               FROM session ORDER BY id;
             INSERT INTO ingest_cursor
               (runtime_id, stream, path, session_id, active_generation, highest_generation,
                checkpoint)
             VALUES ('rt', 'subagent', 's00000/agent.jsonl', 's00000', 2, 2, '{}'),
                    ('rt', 'transcript', 'unbound.jsonl', NULL, 1, 1, '{}');",
        )
        .unwrap();
    store
}

/// The plan SQLite makes for `sql`, one detail line per step.
fn plan(conn: &Connection, sql: &str) -> Vec<String> {
    let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let nulls = vec![rusqlite::types::Null; statement.parameter_count()];
    statement
        .query_map(rusqlite::params_from_iter(nulls), |row| row.get(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn assert_seeks(conn: &Connection, what: &str) {
    let plan = plan(conn, SESSION_WATERMARK);
    assert!(
        plan.iter().any(|step| step
            .starts_with("SEARCH ingest_cursor USING INDEX ingest_cursor_session (session_id=?)")),
        "{what}: the watermark seeks its session's cursors: {plan:#?}"
    );
    assert!(
        !plan
            .iter()
            .any(|step| step.starts_with("SCAN ingest_cursor")),
        "{what}: the watermark scans no cursor table: {plan:#?}"
    );
}

/// What the cached statement `sql` cost SQLite since it was last asked:
/// virtual machine steps, which count work and not time.
fn steps(conn: &Connection, sql: &str) -> i64 {
    i64::from(
        conn.prepare_cached(sql)
            .unwrap()
            .reset_status(StatementStatus::VmStep),
    )
}

#[test]
fn the_watermark_seeks_its_sessions_cursors_on_every_store() {
    for (what, store) in [
        ("a projection", Store::open_in_memory().unwrap()),
        (
            "a cold planner",
            Store::open_in_memory_for_cold_planning().unwrap(),
        ),
        ("a rebuild", Store::open_in_memory_for_rebuild().unwrap()),
    ] {
        assert_seeks(store.conn(), what);
    }

    // Statistics are gathered when an import is finalized. One gathered
    // with the index, and one gathered before a projection held it (the
    // projection an earlier build finalized, given the index at its next
    // open): the planner reads them again only when told to.
    let store = with_sources(Store::open_in_memory().unwrap(), 200);
    let conn = store.conn();
    conn.execute_batch("ANALYZE; ANALYZE sqlite_schema;")
        .unwrap();
    assert_seeks(conn, "analyzed");
    conn.execute_batch(
        "DELETE FROM sqlite_stat1 WHERE idx = 'ingest_cursor_session'; ANALYZE sqlite_schema;",
    )
    .unwrap();
    assert_seeks(conn, "analyzed before the index");
}

#[test]
fn a_watermark_costs_the_same_over_any_number_of_sources() {
    let cost = |sessions: usize| -> i64 {
        let store = with_sources(Store::open_in_memory().unwrap(), sessions);
        let conn = store.conn();
        let second: i64 = conn
            .query_row(
                "SELECT id FROM ingest_cursor WHERE path = 's00000/agent.jsonl'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        steps(conn, SESSION_WATERMARK);
        // Two sources, generations 1 and 2, the newest cursor second.
        assert_eq!(
            session_watermark(conn, "s00000").unwrap(),
            format!("2.3.{second}")
        );
        let cost = steps(conn, SESSION_WATERMARK);
        assert_eq!(session_watermark(conn, "absent").unwrap(), "0.0.0");
        cost
    };
    let (few, many) = (cost(100), cost(3_000));
    assert!(few > 0, "the watermark ran");
    // Thirty times the sources; the watermark reads the same two.
    assert!(
        many < 2 * few,
        "{few} steps over 100 sources became {many} over 3,000"
    );
}

/// A projection finalized before the index existed gains it at its next
/// open, before any read, as every writer's open runs the base DDL; no cold
/// load drops it.
#[test]
fn every_projection_open_holds_the_watermark_index() {
    let held = |conn: &Connection| -> bool {
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_schema
             WHERE type = 'index' AND name = 'ingest_cursor_session'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    };
    assert!(crate::schema::DDL.contains("CREATE INDEX IF NOT EXISTS ingest_cursor_session"));
    assert!(!crate::schema::BULK_DROP_INDEXES.contains("ingest_cursor_session"));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("projection.sqlite");
    assert!(held(Store::open(&path).unwrap().conn()));
    let drop_by_hand = || {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("DROP INDEX ingest_cursor_session;")
            .unwrap();
        assert!(!held(&conn));
    };
    drop_by_hand();
    assert!(held(Store::open(&path).unwrap().conn()));
    drop_by_hand();
    assert!(held(Store::open_progressive(&path).unwrap().conn()));
}
