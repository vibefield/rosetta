//! A pass that opens only chosen sessions reads an OpenCode database by
//! statements bound to them (`AgentAdapter::bound_plan`), on the database in
//! place, in each of its three shapes: the 1.x tables alone, the 2.x tables
//! alone, and the 2.x tables beside the 1.x tables they were upgraded from.
//! Each statement is held to the whole plan's answer for the same ids
//! (`snapshot_plan_for_tables` over the same tables), and to what it may read.
//!
//! The 1.x and upgraded stores are copies of a 1.18.22 fixture database (its
//! schema and indexes as the farm captured them); the upgraded one gains
//! `session_v2` as 2.x writes it. The 2.x store is the 2.x schema alone.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rosetta_adapter_opencode::{OpenCodeAdapter, spec};
use rosetta_adapter_support::{AgentAdapter, BoundPlan, ProjectTakeIn, SnapshotPlan};
use rosetta_capture::{
    InPlaceOutcome, SnapshotOutcome, audit_statement, open_in_place, snapshot_db,
};
use serde_json::Value;
use tempfile::TempDir;

/// `session_v2` as 2.x writes it (`packages/core/src/session/sql.ts`); no
/// index on `parent_id` is recorded for it.
const SESSION_V2: &str = "
    CREATE TABLE session_v2 (
        id TEXT PRIMARY KEY, project_id TEXT NOT NULL, parent_id TEXT,
        fork_session_id TEXT, fork_boundary TEXT, slug TEXT NOT NULL,
        directory TEXT NOT NULL, title TEXT, version TEXT NOT NULL,
        time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL
    );";

/// The rest of a renamed 2.x lineage's tables (`session/sql.ts`,
/// `event/sql.ts`).
const V2_REST: &str = "
    CREATE TABLE session_message (
        id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL,
        seq INTEGER NOT NULL, time_created INTEGER NOT NULL,
        time_updated INTEGER NOT NULL, data TEXT NOT NULL
    );
    CREATE TABLE event (
        id TEXT PRIMARY KEY, aggregate_id TEXT NOT NULL, seq INTEGER NOT NULL,
        created INTEGER NOT NULL DEFAULT 0, type TEXT NOT NULL, data TEXT NOT NULL
    );";

/// id, parent, created, folder: every shape a parent chain takes.
type Row = (&'static str, Option<&'static str>, i64, &'static str);

const CHAINS: [Row; 9] = [
    ("r1", None, 10, "/w/a"),
    ("c1", Some("r1"), 11, "/w/a/sub"),
    ("g1", Some("c1"), 12, "/w/a/sub"),
    ("r2", None, 13, "/w/b"),
    ("o1", Some("gone"), 14, "/w/a"),
    ("x1", Some("x2"), 15, "/w/c"),
    ("x2", Some("x1"), 16, "/w/c"),
    ("s1", Some("s1"), 17, "/w/d"),
    ("e1", Some(""), 18, "/w/e"),
];

#[derive(Clone, Copy, Debug)]
enum Shape {
    V1,
    Mixed,
    V2,
}

const SHAPES: [Shape; 3] = [Shape::V1, Shape::Mixed, Shape::V2];

fn fixture_db() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../groundtruth/opencode/fixtures/1.18.22/basic-chat/opencode-home/opencode.db")
}

fn insert_v1(conn: &rusqlite::Connection, (id, parent, created, folder): Row) {
    conn.execute(
        "INSERT INTO session (id, project_id, parent_id, slug, directory, title, version,
                              time_created, time_updated)
         VALUES (?1, 'p', ?2, 's', ?3, ?4, '1.18.22', ?5, ?5 + 1)",
        rusqlite::params![id, parent, folder, format!("v1 {id}"), created],
    )
    .unwrap();
}

fn insert_v2(
    conn: &rusqlite::Connection,
    (id, parent, created, folder): Row,
    fork_of: Option<&str>,
) {
    conn.execute(
        "INSERT INTO session_v2 (id, project_id, parent_id, fork_session_id, slug, directory,
                                 title, version, time_created, time_updated)
         VALUES (?1, 'p', ?2, ?3, 's', ?4, ?5, '2.0.14', ?6, ?6 + 9)",
        rusqlite::params![id, parent, fork_of, folder, format!("v2 {id}"), created],
    )
    .unwrap();
}

/// A store of one shape, with every shape of chain in it.
fn store(dir: &TempDir, shape: Shape) -> PathBuf {
    let db = dir.path().join("opencode.db");
    let conn = match shape {
        Shape::V1 | Shape::Mixed => {
            std::fs::copy(fixture_db(), &db).unwrap();
            rusqlite::Connection::open(&db).unwrap()
        }
        Shape::V2 => {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(SESSION_V2).unwrap();
            conn.execute_batch(V2_REST).unwrap();
            conn
        }
    };
    // The bundled SQLite holds foreign keys by default; an orphan and a cycle
    // are shapes the whole plan already reads, written here with them off.
    conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
    match shape {
        Shape::V1 => CHAINS.into_iter().for_each(|row| insert_v1(&conn, row)),
        Shape::V2 => {
            CHAINS
                .into_iter()
                .for_each(|row| insert_v2(&conn, row, None));
            // A fork names its source apart from its parent: a sibling.
            insert_v2(&conn, ("f1", None, 19, "/w/a"), Some("r1"));
        }
        Shape::Mixed => {
            conn.execute_batch(SESSION_V2).unwrap();
            // Before the upgrade: every chain in the 1.x tables.
            CHAINS.into_iter().for_each(|row| insert_v1(&conn, row));
            // The import has copied r1 and c1 (c1 under another folder since);
            // g1 and the rest are 1.x only. Born under 2.x: n1, its child n2
            // whose parent was imported, and a fork of r1.
            insert_v2(&conn, ("r1", None, 10, "/w/a"), None);
            insert_v2(&conn, ("c1", Some("r1"), 11, "/w/moved"), None);
            insert_v2(&conn, ("n1", None, 20, "/w/n"), None);
            insert_v2(&conn, ("n2", Some("c1"), 21, "/w/n"), None);
            insert_v2(&conn, ("f1", None, 22, "/w/a"), Some("r1"));
        }
    }
    db
}

fn reader(db: &Path) -> Box<rosetta_capture::DbReader> {
    match open_in_place(db).unwrap() {
        InPlaceOutcome::Ready(reader) => reader,
        InPlaceOutcome::Missing => panic!("{} should open", db.display()),
    }
}

fn tables(db: &Path) -> BTreeSet<String> {
    reader(db).read(|txn| txn.tables()).unwrap().unwrap()
}

fn plans(db: &Path) -> (SnapshotPlan, BoundPlan) {
    let tables = tables(db);
    (
        OpenCodeAdapter
            .snapshot_plan_for_tables(spec::DATABASE, &tables)
            .unwrap(),
        OpenCodeAdapter
            .bound_plan(spec::DATABASE, &tables)
            .expect("every shape has a bound plan"),
    )
}

fn json(ids: &[&str]) -> String {
    serde_json::to_string(ids).unwrap()
}

fn value(row: &str) -> Value {
    serde_json::from_str(row).unwrap()
}

fn native(row: &str) -> String {
    value(row)["native_session_id"].as_str().unwrap().to_owned()
}

/// The whole plan's session rows, from the copy a whole pass reads.
fn whole_rows(db: &Path) -> Vec<String> {
    let (whole, _) = plans(db);
    let SnapshotOutcome::Ready(copy) = snapshot_db(db).unwrap() else {
        panic!("{} did not copy", db.display());
    };
    copy.query_rows(&whole.sessions_sql, None).unwrap()
}

fn in_place(db: &Path, sql: &str, bind: Option<&str>) -> Vec<String> {
    reader(db)
        .read(|txn| txn.query_rows(sql, bind))
        .unwrap()
        .expect("no other connection holds the database")
}

/// The store's own columns an audit heard, without `json_each`'s `value`
/// (the ids a statement binds, not a column of the store).
fn store_columns(db: &Path, sql: &str) -> BTreeSet<(String, String)> {
    audit_statement(db, sql)
        .unwrap()
        .read_columns
        .into_iter()
        .filter(|(table, _)| table != "json_each")
        .collect()
}

fn columns<const N: usize>(pairs: [(&str, &str); N]) -> BTreeSet<(String, String)> {
    pairs
        .map(|(table, column)| (table.to_owned(), column.to_owned()))
        .into()
}

#[test]
fn each_shape_gets_the_bound_plan_of_the_shape_its_tables_pick() {
    for shape in SHAPES {
        let dir = TempDir::new().unwrap();
        let db = store(&dir, shape);
        let (whole, bound) = plans(&db);
        let reads_v2 = whole.sessions_sql.contains("session_v2");
        assert_eq!(
            bound.sessions_sql.contains("session_v2"),
            reads_v2,
            "{shape:?}"
        );
        let reads_v1 = whole.sessions_sql.contains("FROM session AS session");
        assert_eq!(
            bound.sessions_sql.contains("FROM session AS session"),
            reads_v1,
            "{shape:?}"
        );
        assert_eq!(
            (reads_v1, reads_v2),
            match shape {
                Shape::V1 => (true, false),
                Shape::Mixed => (true, true),
                Shape::V2 => (false, true),
            },
            "{shape:?}"
        );
        assert!(OpenCodeAdapter.bound_plan("log", &tables(&db)).is_none());
    }
    assert_eq!(OpenCodeAdapter.project_take_in(), ProjectTakeIn::Columns);
}

#[test]
fn the_bound_session_rows_are_the_whole_reads_rows_for_those_ids() {
    for shape in SHAPES {
        let dir = TempDir::new().unwrap();
        let db = store(&dir, shape);
        let whole = whole_rows(&db);
        let (_, bound) = plans(&db);
        let ids: Vec<String> = whole.iter().map(|row| native(row)).collect();
        assert!(ids.len() >= CHAINS.len(), "{shape:?}: {ids:?}");

        let mut asks: Vec<Vec<String>> = ids.iter().map(|id| vec![id.clone()]).collect();
        asks.push(ids.clone());
        asks.push(
            ["c1", "o1", "x2", "f1", "nobody", "c1"]
                .map(str::to_owned)
                .to_vec(),
        );
        for ask in asks {
            let asked: BTreeSet<&str> = ask.iter().map(String::as_str).collect();
            let expected: Vec<&String> = whole
                .iter()
                .filter(|row| asked.contains(native(row).as_str()))
                .collect();
            let refs: Vec<&str> = ask.iter().map(String::as_str).collect();
            let got = in_place(&db, &bound.sessions_sql, Some(json(&refs).as_str()));
            assert_eq!(
                got.iter().collect::<Vec<_>>(),
                expected,
                "{shape:?}: {ask:?}"
            );
        }
    }
}

#[test]
fn an_upgraded_store_reads_an_imported_session_from_its_2x_row() {
    let dir = TempDir::new().unwrap();
    let db = store(&dir, Shape::Mixed);
    let (_, bound) = plans(&db);
    let rows: Vec<Value> = in_place(
        &db,
        &bound.sessions_sql,
        Some(json(&["c1", "g1", "n2"]).as_str()),
    )
    .iter()
    .map(|row| value(row))
    .collect();
    let at = |id: &str| {
        rows.iter()
            .find(|row| row["native_session_id"] == id)
            .unwrap()
    };
    assert_eq!(at("c1")["cwd"], "/w/moved", "the imported row, read once");
    assert_eq!(
        at("g1")["root_native_session_id"],
        "r1",
        "1.x only, its 1.x root"
    );
    assert_eq!(at("n2")["root_native_session_id"], "r1", "born under 2.x");
    assert_eq!(rows.len(), 3);
}

#[test]
fn the_children_are_the_direct_children_of_the_chosen_ids() {
    for shape in SHAPES {
        let dir = TempDir::new().unwrap();
        let db = store(&dir, shape);
        let whole: Vec<Value> = whole_rows(&db).iter().map(|row| value(row)).collect();
        let (_, bound) = plans(&db);
        let children_sql = bound.children_sql.expect("a parent column");
        let ids: Vec<String> = whole
            .iter()
            .map(|row| row["native_session_id"].as_str().unwrap().to_owned())
            .collect();
        let mut asks: Vec<Vec<&str>> = ids.iter().map(|id| vec![id.as_str()]).collect();
        asks.push(vec!["r1", "c1", "x1", "gone", ""]);
        for ask in asks {
            let expected: BTreeSet<String> = whole
                .iter()
                .filter(|row| {
                    row["parent_native_session_id"]
                        .as_str()
                        .is_some_and(|parent| ask.contains(&parent))
                })
                .map(|row| row["native_session_id"].as_str().unwrap().to_owned())
                .collect();
            let got: Vec<String> = in_place(&db, &children_sql, Some(json(&ask).as_str()))
                .iter()
                .map(|row| native(row))
                .collect();
            let unique: BTreeSet<String> = got.iter().cloned().collect();
            assert_eq!(unique.len(), got.len(), "{shape:?}: each child once");
            assert_eq!(unique, expected, "{shape:?}: {ask:?}");
        }
        // A fork is its source's sibling.
        if !matches!(shape, Shape::V1) {
            let of_r1: BTreeSet<String> =
                in_place(&db, &children_sql, Some(json(&["r1"]).as_str()))
                    .iter()
                    .map(|row| native(row))
                    .collect();
            assert!(!of_r1.contains("f1"), "{shape:?}: {of_r1:?}");
            assert!(of_r1.contains("c1"), "{shape:?}: {of_r1:?}");
        }
    }
}

#[test]
fn the_session_statement_reads_no_table_from_an_end() {
    for shape in SHAPES {
        let dir = TempDir::new().unwrap();
        let db = store(&dir, shape);
        let (_, bound) = plans(&db);
        let audit = audit_statement(&db, &bound.sessions_sql).unwrap();
        assert!(audit.scanned.is_empty(), "{shape:?}: {audit:?}");
    }
}

#[test]
fn the_children_statement_reads_ids_and_parents_alone() {
    for shape in SHAPES {
        let dir = TempDir::new().unwrap();
        let db = store(&dir, shape);
        let children_sql = plans(&db).1.children_sql.unwrap();
        let audit = audit_statement(&db, &children_sql).unwrap();
        match shape {
            // `session_parent_idx` serves the 1.x parent column.
            Shape::V1 => assert!(audit.scanned.is_empty(), "{audit:?}"),
            // No index on `session_v2.parent_id` is recorded: its ids and
            // parents are read whole, as the SQL contract allows.
            Shape::Mixed | Shape::V2 => assert!(
                audit
                    .scanned
                    .is_subset(&BTreeSet::from(["session_v2".to_owned()])),
                "{shape:?}: {audit:?}"
            ),
        }
        let allowed = columns([
            ("session", "id"),
            ("session", "parent_id"),
            ("session_v2", "id"),
            ("session_v2", "parent_id"),
        ]);
        let read = store_columns(&db, &children_sql);
        assert!(read.is_subset(&allowed), "{shape:?}: {read:?}");
    }
}

#[test]
fn the_folder_statement_reads_each_sessions_id_and_folder_alone() {
    for shape in SHAPES {
        let dir = TempDir::new().unwrap();
        let db = store(&dir, shape);
        let folders_sql = plans(&db).1.folders_sql.expect("a folder column");
        let expected = match shape {
            Shape::V1 => columns([("session", "directory"), ("session", "id")]),
            Shape::V2 => columns([("session_v2", "directory"), ("session_v2", "id")]),
            Shape::Mixed => columns([
                ("session", "directory"),
                ("session", "id"),
                ("session_v2", "directory"),
                ("session_v2", "id"),
            ]),
        };
        assert_eq!(store_columns(&db, &folders_sql), expected, "{shape:?}");

        let whole: Vec<Value> = whole_rows(&db).iter().map(|row| value(row)).collect();
        let rows: Vec<Value> = in_place(&db, &folders_sql, None)
            .iter()
            .map(|row| value(row))
            .collect();
        assert_eq!(rows.len(), whole.len(), "{shape:?}: one row per session");
        for row in &rows {
            let keys: BTreeSet<&str> = row
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(keys, BTreeSet::from(["cwd", "native_session_id"]));
            let same = whole
                .iter()
                .find(|session| session["native_session_id"] == row["native_session_id"])
                .unwrap();
            assert_eq!(row["cwd"], same["cwd"], "{shape:?}: {row}");
        }
    }
}

#[test]
fn a_statement_binds_its_ids_exactly_when_it_names_them() {
    for shape in SHAPES {
        let dir = TempDir::new().unwrap();
        let db = store(&dir, shape);
        let bound = plans(&db).1;
        assert!(bound.sessions_sql.contains("?1"));
        assert!(bound.children_sql.as_deref().unwrap().contains("?1"));
        assert!(!bound.folders_sql.as_deref().unwrap().contains("?1"));
    }
}
