use rusqlite::{Connection, StatementStatus, params};

use super::APPEND_HAS_SIBLING;
use crate::schema;

fn single_source(count: i64) -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    schema::init(&conn).unwrap();
    conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
    conn.execute(
        "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i < ?1)
         INSERT INTO message(timeline_id, session_id, ordinal, group_id, group_kind,
                             group_derivation, type, content, src_cursor)
         SELECT 't'||i, 's', i, 'g', 'human_turn', 'native', 'user', 'text', 2 FROM seq",
        [count],
    )
    .unwrap();
    conn
}

#[test]
fn sibling_checks_skip_the_appending_sources_rows() {
    for analyzed in [false, true] {
        let cost = |count| {
            let conn = single_source(count);
            if analyzed {
                conn.execute_batch("ANALYZE").unwrap();
            }
            let mut stmt = conn.prepare(APPEND_HAS_SIBLING).unwrap();
            let sibling: bool = stmt.query_row(params![2, "s"], |row| row.get(0)).unwrap();
            assert!(!sibling);
            stmt.get_status(StatementStatus::VmStep)
        };
        let (few, many) = (cost(100), cost(4_000));
        assert!(
            many < 2 * few,
            "sibling check grew from {few} to {many} steps"
        );
    }
}

#[test]
fn sibling_seeks_agree_with_the_scan_after_bulk_finalization() {
    let conn = single_source(4);
    conn.execute_batch(
        "UPDATE message SET src_cursor = NULL WHERE ordinal = 1;
         UPDATE message SET session_id = 'other', src_cursor = 3 WHERE ordinal = 2;",
    )
    .unwrap();
    for ddl in [schema::BULK_DROP_INDEXES, schema::BULK_CREATE_INDEXES] {
        conn.execute_batch(ddl).unwrap();
        for (cursor, expected) in [(2, false), (1, true), (3, true)] {
            let sibling: bool = conn
                .query_row(APPEND_HAS_SIBLING, params![cursor, "s"], |row| row.get(0))
                .unwrap();
            assert_eq!(sibling, expected);
        }
    }
}
