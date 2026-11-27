//! A pass that opens only chosen sessions reads a Hermes store by statements
//! bound to them (`AgentAdapter::bound_plan`), on the database in place. Each
//! statement is held to the whole plan's answer for the same ids, and to what
//! it may read: the session statement and the children statement read no
//! table from an end, and the folder statement reads each session's id and
//! working folder and nothing else of it.
//!
//! Every store here is a copy of a 0.20.5 fixture store (its schema, indexes
//! and triggers as the farm captured them), with sessions of every shape
//! added beside its own: roots, children, a grandchild, an orphan, a cycle and
//! a session that names itself as its parent.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rosetta_adapter_hermes::{HermesAdapter, spec};
use rosetta_adapter_support::{AgentAdapter, BoundPlan, ProjectTakeIn};
use rosetta_capture::{
    InPlaceOutcome, SnapshotOutcome, audit_statement, open_in_place, snapshot_db,
};
use serde_json::Value;
use tempfile::TempDir;

const SCENARIOS: [&str; 3] = ["basic-chat", "resume", "tool-use"];

/// id, parent, started_at, cwd: every shape a parent chain takes.
const ADDED: [(&str, Option<&str>, f64, Option<&str>); 10] = [
    ("r1", None, 10.0, Some("/w/a")),
    ("c1", Some("r1"), 11.0, Some("/w/a/sub")),
    ("g1", Some("c1"), 12.0, Some("")),
    ("r2", None, 10.0, None),
    ("c2", Some("r2"), 14.0, Some("/w/b")),
    ("o1", Some("gone"), 15.0, Some("/w/a")),
    ("x1", Some("x2"), 16.0, Some("/w/c")),
    ("x2", Some("x1"), 17.0, Some("/w/c")),
    ("s1", Some("s1"), 18.0, None),
    ("e1", Some(""), 19.0, Some("/w/e")),
];

fn fixture_db(scenario: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
        "../../../groundtruth/hermes/fixtures/0.20.5/{scenario}/hermes-home/state.db"
    ))
}

/// A copy of one fixture store with the sessions of [`ADDED`] beside its own.
fn store(dir: &TempDir, scenario: &str) -> PathBuf {
    let db = dir.path().join("state.db");
    std::fs::copy(fixture_db(scenario), &db).unwrap();
    let conn = rusqlite::Connection::open(&db).unwrap();
    // The bundled SQLite holds foreign keys by default; an orphan and a cycle
    // are shapes the whole plan already reads, written here with them off.
    conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
    for (id, parent, started_at, cwd) in ADDED {
        conn.execute(
            "INSERT INTO sessions (id, source, title, cwd, started_at, last_activity_at,
                                   parent_session_id)
             VALUES (?1, 'cli', ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                id,
                format!("added {id}"),
                cwd,
                started_at,
                started_at + 0.5,
                parent
            ],
        )
        .unwrap();
    }
    db
}

fn bound() -> BoundPlan {
    HermesAdapter
        .bound_plan(spec::STATE_DB, &BTreeSet::new())
        .expect("a session store has a bound plan")
}

fn json(ids: &[&str]) -> String {
    serde_json::to_string(ids).unwrap()
}

fn native(row: &str) -> String {
    let row: Value = serde_json::from_str(row).unwrap();
    row["native_session_id"].as_str().unwrap().to_owned()
}

/// The whole plan's session rows, from the copy a whole pass reads.
fn whole_rows(db: &Path) -> Vec<String> {
    let plan = HermesAdapter.snapshot_plan(spec::STATE_DB).unwrap();
    let SnapshotOutcome::Ready(copy) = snapshot_db(db).unwrap() else {
        panic!("{} did not copy", db.display());
    };
    copy.query_rows(&plan.sessions_sql, None).unwrap()
}

/// One statement's rows, read in place.
fn in_place(db: &Path, sql: &str, bind: Option<&str>) -> Vec<String> {
    let InPlaceOutcome::Ready(reader) = open_in_place(db).unwrap() else {
        panic!("{} should open", db.display());
    };
    reader
        .read(|txn| txn.query_rows(sql, bind))
        .unwrap()
        .expect("no other connection holds the store")
}

fn every_id(db: &Path) -> Vec<String> {
    whole_rows(db).iter().map(|row| native(row)).collect()
}

#[test]
fn the_bound_session_rows_are_the_whole_reads_rows_for_those_ids() {
    for scenario in SCENARIOS {
        let dir = TempDir::new().unwrap();
        let db = store(&dir, scenario);
        let whole = whole_rows(&db);
        let ids = every_id(&db);
        assert_eq!(
            ids.len(),
            ADDED.len() + 1,
            "{scenario}: the fixture's own and ours"
        );

        let mut asks: Vec<Vec<String>> = ids.iter().map(|id| vec![id.clone()]).collect();
        asks.push(ids.clone());
        // A child without its parent, an orphan, half a cycle; an unknown id
        // and a repeated one.
        asks.push(
            ["c1", "o1", "x2", "nobody", "c1"]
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
            let got = in_place(&db, &bound().sessions_sql, Some(json(&refs).as_str()));
            assert_eq!(
                got.iter().collect::<Vec<_>>(),
                expected,
                "{scenario}: {ask:?}"
            );
        }
    }
}

#[test]
fn each_root_is_the_one_the_whole_walk_gives() {
    let dir = TempDir::new().unwrap();
    let db = store(&dir, "basic-chat");
    let rows = in_place(
        &db,
        &bound().sessions_sql,
        Some(json(&ADDED.map(|(id, ..)| id)).as_str()),
    );
    let roots: Vec<(String, Value, String)> = rows
        .iter()
        .map(|row| {
            let row: Value = serde_json::from_str(row).unwrap();
            (
                row["native_session_id"].as_str().unwrap().to_owned(),
                row["root_native_session_id"].clone(),
                row["role"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let at = |id: &str| roots.iter().find(|(native, ..)| native == id).unwrap();
    assert_eq!(at("r1").1, "r1");
    assert_eq!(at("c1").1, "r1");
    assert_eq!(
        at("g1").1,
        "r1",
        "a grandchild's root is the top of its chain"
    );
    assert_eq!(at("c2").1, "r2");
    for no_root in ["o1", "x1", "x2", "s1", "e1"] {
        assert!(at(no_root).1.is_null(), "{no_root}: {:?}", at(no_root));
        assert_eq!(at(no_root).2, "subagent");
    }
    // Two sessions that started at once keep the whole plan's order.
    let order: Vec<&str> = roots.iter().map(|(native, ..)| native.as_str()).collect();
    assert_eq!(&order[..2], ["r1", "r2"]);
}

#[test]
fn the_children_are_the_direct_children_of_the_chosen_ids() {
    let dir = TempDir::new().unwrap();
    let db = store(&dir, "resume");
    let whole: Vec<Value> = whole_rows(&db)
        .iter()
        .map(|row| serde_json::from_str(row).unwrap())
        .collect();
    let children_sql = bound().children_sql.expect("a parent column");
    let ids = every_id(&db);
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
        let got: BTreeSet<String> = in_place(&db, &children_sql, Some(json(&ask).as_str()))
            .iter()
            .map(|row| native(row))
            .collect();
        assert_eq!(got, expected, "{ask:?}");
    }
    let of_r1 = in_place(&db, &children_sql, Some(json(&["r1"]).as_str()));
    assert_eq!(
        of_r1,
        [r#"{"native_session_id":"c1"}"#],
        "one column, direct only"
    );
}

#[test]
fn the_session_and_children_statements_read_no_table_from_an_end() {
    let dir = TempDir::new().unwrap();
    let db = store(&dir, "tool-use");
    let plan = bound();
    let children_sql = plan.children_sql.as_deref().unwrap();
    for (what, sql) in [
        ("sessions", plan.sessions_sql.as_str()),
        ("children", children_sql),
    ] {
        let audit = audit_statement(&db, sql).unwrap();
        assert!(audit.scanned.is_empty(), "{what}: {audit:?}");
    }
    // The authorizer also names `json_each`'s own `value`: the ids it binds,
    // not a column of the store.
    let children = audit_statement(&db, children_sql).unwrap();
    let of_the_store: BTreeSet<(String, String)> = children
        .read_columns
        .iter()
        .filter(|(table, _)| table != "json_each")
        .cloned()
        .collect();
    let id_and_parent: BTreeSet<(String, String)> =
        [("sessions", "id"), ("sessions", "parent_session_id")]
            .map(|(table, column)| (table.to_owned(), column.to_owned()))
            .into();
    assert_eq!(of_the_store, id_and_parent, "{children:?}");
}

#[test]
fn the_folder_statement_reads_each_sessions_id_and_folder_alone() {
    let dir = TempDir::new().unwrap();
    let db = store(&dir, "basic-chat");
    let folders_sql = bound().folders_sql.expect("a folder column");
    let audit = audit_statement(&db, &folders_sql).unwrap();
    assert_eq!(
        audit.read_columns,
        [("sessions", "cwd"), ("sessions", "id")]
            .map(|(table, column)| (table.to_owned(), column.to_owned()))
            .into()
    );

    let whole: Vec<Value> = whole_rows(&db)
        .iter()
        .map(|row| serde_json::from_str(row).unwrap())
        .collect();
    let rows: Vec<Value> = in_place(&db, &folders_sql, None)
        .iter()
        .map(|row| serde_json::from_str(row).unwrap())
        .collect();
    assert_eq!(rows.len(), whole.len(), "one row per session");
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
        assert_eq!(row["cwd"], same["cwd"], "{row}");
    }
}

#[test]
fn a_statement_binds_its_ids_exactly_when_it_names_them() {
    let plan = bound();
    assert!(plan.sessions_sql.contains("?1"));
    assert!(plan.children_sql.as_deref().unwrap().contains("?1"));
    assert!(!plan.folders_sql.as_deref().unwrap().contains("?1"));
}

#[test]
fn both_session_stores_are_bound_and_nothing_else_is() {
    for stream in [spec::STATE_DB, spec::PROFILE_STATE_DB] {
        assert!(HermesAdapter.bound_plan(stream, &BTreeSet::new()).is_some());
        assert_eq!(HermesAdapter.database_owner(stream, "state.db"), None);
    }
    for inventory in ["config", "soul", "sessions-legacy", "profile-home"] {
        assert!(
            HermesAdapter
                .bound_plan(inventory, &BTreeSet::new())
                .is_none()
        );
    }
    assert_eq!(HermesAdapter.project_take_in(), ProjectTakeIn::Columns);
}
