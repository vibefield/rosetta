//! A pass that opens only chosen threads reads Codex's state database in
//! place, by statements bound to their ids (`AgentAdapter::bound_plan`): a
//! thread's row is the row the whole plan reads for it, its children are the
//! ones Codex recorded under it, and its folder is the one the whole read
//! gives.
//!
//! The databases are copies of the `basic-chat` fixture's state database
//! (Codex 0.149.1, as the farm captured it), with threads of every shape
//! added beside its own.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rosetta_adapter_codex::{CodexAdapter, spec};
use rosetta_adapter_support::{AgentAdapter, BoundPlan};
use rosetta_capture::{
    InPlaceOutcome, SnapshotOutcome, audit_statement, open_in_place, snapshot_db,
};
use serde_json::Value;
use tempfile::TempDir;

/// The fixture's own thread.
const ROOT: &str = "01a036c5-6e18-73f3-8c07-d4430763840b";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../groundtruth/codex/fixtures/0.149.1/basic-chat/codex-home")
}

/// A thread's parent as a subagent's `source` names it.
fn spawned_by(parent: &str) -> String {
    serde_json::json!({"subagent": {"thread_spawn": {"parent_thread_id": parent, "depth": 1}}})
        .to_string()
}

/// id, source, working folder, and the parent a spawn edge records (if any):
/// a child by edge, a child by source, a grandchild, another root, and two
/// sources that name no parent.
fn added() -> Vec<(&'static str, String, &'static str, Option<&'static str>)> {
    vec![
        ("c1", "exec".to_owned(), "/w/a/one", Some(ROOT)),
        ("c2", spawned_by(ROOT), "/w/a/two", None),
        ("g1", spawned_by("c1"), "/w/a/one", None),
        ("r2", "cli".to_owned(), "/w/b", None),
        ("s1", "vscode {".to_owned(), "/w/c", None),
        ("s2", "\"cli\"".to_owned(), "/w/c", None),
    ]
}

/// A copy of the fixture's state database, with [`added`] beside its own
/// thread. `edges`: whether the copy keeps the spawn edges table.
fn state_db(dir: &TempDir, edges: bool) -> PathBuf {
    let db = dir.path().join("state_5.sqlite");
    std::fs::copy(fixture().join("state_5.sqlite"), &db).unwrap();
    std::fs::copy(
        fixture().join("state_5.sqlite-wal"),
        dir.path().join("state_5.sqlite-wal"),
    )
    .unwrap();
    let conn = rusqlite::Connection::open(&db).unwrap();
    for (minute, (id, source, cwd, parent)) in added().into_iter().enumerate() {
        conn.execute(
            "CREATE TEMP TABLE copied AS SELECT * FROM threads WHERE id = ?1",
            [ROOT],
        )
        .unwrap();
        conn.execute(
            "UPDATE copied SET id = ?1, source = ?2, cwd = ?3, created_at = created_at + ?4,
                 rollout_path = replace(rollout_path, ?5, ?1)",
            rusqlite::params![id, source, cwd, (minute as i64 + 1) * 60, ROOT],
        )
        .unwrap();
        conn.execute_batch("INSERT INTO threads SELECT * FROM copied; DROP TABLE copied;")
            .unwrap();
        if let Some(parent) = parent {
            conn.execute(
                "INSERT INTO thread_spawn_edges VALUES (?1, ?2, 'completed')",
                rusqlite::params![parent, id],
            )
            .unwrap();
        }
    }
    if !edges {
        conn.execute_batch("DROP TABLE thread_spawn_edges").unwrap();
    }
    db
}

fn tables(db: &Path) -> BTreeSet<String> {
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let mut statement = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
        .unwrap();
    statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn bound(db: &Path) -> BoundPlan {
    CodexAdapter
        .bound_plan(spec::STATE_DB, &tables(db))
        .expect("the state database has a bound plan")
}

fn json(ids: &[&str]) -> String {
    serde_json::to_string(ids).unwrap()
}

fn value(row: &str) -> Value {
    serde_json::from_str(row).unwrap()
}

/// `sql` run on the database in place, bound to `?1` exactly when the
/// statement has one.
fn in_place(db: &Path, sql: &str, ids: &[&str]) -> Vec<String> {
    let InPlaceOutcome::Ready(reader) = open_in_place(db).unwrap() else {
        panic!("{} should open", db.display());
    };
    let bind = json(ids);
    let bind = sql.contains("?1").then_some(bind.as_str());
    reader
        .read(|txn| txn.query_rows(sql, bind))
        .unwrap()
        .expect("no other connection holds the database")
}

/// The whole plan's session rows, read from a copy as a whole read reads
/// them.
fn whole_rows(db: &Path) -> Vec<String> {
    let plan = CodexAdapter.snapshot_plan(spec::STATE_DB).unwrap();
    let SnapshotOutcome::Ready(copy) = snapshot_db(db).unwrap() else {
        panic!("{} did not copy", db.display());
    };
    copy.query_rows(&plan.sessions_sql, None).unwrap()
}

fn natives(rows: &[String]) -> BTreeSet<String> {
    rows.iter()
        .map(|row| value(row)["native_session_id"].as_str().unwrap().to_owned())
        .collect()
}

fn strings(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

/// The store's own columns an audit heard, without `json_each`'s.
fn store_columns(db: &Path, sql: &str) -> BTreeSet<(String, String)> {
    audit_statement(db, sql)
        .unwrap()
        .read_columns
        .into_iter()
        .filter(|(table, _)| table != "json_each")
        .collect()
}

#[test]
fn the_state_database_has_a_bound_plan_for_an_empty_table_set_and_no_other_stream_has_one() {
    // A pass that opens only chosen threads asks with no tables first: `None`
    // there would mean the database is never read bound.
    let empty = CodexAdapter
        .bound_plan(spec::STATE_DB, &BTreeSet::new())
        .expect("the empty table set has a plan");
    assert!(empty.sessions_sql.contains("?1"));
    assert!(!empty.children_sql.unwrap().contains("thread_spawn_edges"));
    let dir = TempDir::new().unwrap();
    let with_edges = bound(&state_db(&dir, true));
    assert!(
        with_edges
            .children_sql
            .unwrap()
            .contains("thread_spawn_edges")
    );
    assert!(
        CodexAdapter
            .bound_plan(spec::STATE_DB, &strings(&["logs"]))
            .is_none(),
        "a database with no threads table is not read bound"
    );
    for stream in [
        spec::ROLLOUT,
        "rollout-compressed",
        "archived-rollout",
        "archived-rollout-compressed",
    ] {
        assert!(
            CodexAdapter.bound_plan(stream, &BTreeSet::new()).is_none(),
            "{stream}"
        );
    }
}

#[test]
fn the_bound_thread_rows_are_the_whole_reads_rows_for_those_ids() {
    let dir = TempDir::new().unwrap();
    let db = state_db(&dir, true);
    let plan = bound(&db);
    let whole = whole_rows(&db);
    assert_eq!(whole.len(), 1 + added().len());
    for ids in [
        vec![ROOT],
        vec!["r2", ROOT],
        vec!["c2", "g1", "s1"],
        vec!["nobody"],
        vec![],
    ] {
        let expected: Vec<&String> = whole
            .iter()
            .filter(|row| {
                let id = value(row)["id"].as_str().unwrap().to_owned();
                ids.contains(&id.as_str())
            })
            .collect();
        let rows = in_place(&db, &plan.sessions_sql, &ids);
        assert_eq!(rows.iter().collect::<Vec<_>>(), expected, "{ids:?}");
        for row in &rows {
            let skim = CodexAdapter.snapshot_session(spec::STATE_DB, &value(row));
            assert!(ids.contains(&skim.session_id.unwrap().as_str()));
        }
    }
}

#[test]
fn the_children_are_the_direct_children_codex_recorded() {
    let dir = TempDir::new().unwrap();
    let db = state_db(&dir, true);
    let children = bound(&db).children_sql.unwrap();
    assert_eq!(
        natives(&in_place(&db, &children, &[ROOT])),
        strings(&["c1", "c2"])
    );
    assert_eq!(
        natives(&in_place(&db, &children, &["c1"])),
        strings(&["g1"])
    );
    assert_eq!(
        natives(&in_place(&db, &children, &["r2", "s1", "s2"])),
        strings(&[])
    );
    assert_eq!(
        natives(&in_place(&db, &children, &[ROOT, "c1"])),
        strings(&["c1", "c2", "g1"])
    );

    // A release without the spawn edges table: the children a source names.
    let older = TempDir::new().unwrap();
    let db = state_db(&older, false);
    let children = bound(&db).children_sql.unwrap();
    assert!(!children.contains("thread_spawn_edges"));
    assert_eq!(
        natives(&in_place(&db, &children, &[ROOT])),
        strings(&["c2"])
    );
    assert_eq!(
        natives(&in_place(&db, &children, &["c1"])),
        strings(&["g1"])
    );
}

#[test]
fn each_folder_is_the_whole_reads() {
    let dir = TempDir::new().unwrap();
    let db = state_db(&dir, true);
    let folders = bound(&db).folders_sql.unwrap();
    let whole: Vec<Value> = whole_rows(&db).iter().map(|row| value(row)).collect();
    let rows: Vec<Value> = in_place(&db, &folders, &[])
        .iter()
        .map(|row| value(row))
        .collect();
    assert_eq!(rows.len(), whole.len(), "one row per thread");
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
            .find(|thread| thread["id"] == row["native_session_id"])
            .unwrap();
        let skim = CodexAdapter.snapshot_session(spec::STATE_DB, same);
        assert_eq!(row["cwd"].as_str(), skim.cwd.as_deref(), "{row}");
    }
}

#[test]
fn the_statements_read_what_the_contract_lets_them() {
    for edges in [true, false] {
        let dir = TempDir::new().unwrap();
        let db = state_db(&dir, edges);
        let plan = bound(&db);

        // The chosen threads' rows, by their key: no table is read from an end.
        let sessions = audit_statement(&db, &plan.sessions_sql).unwrap();
        assert!(sessions.scanned.is_empty(), "{sessions:?}");

        // No index serves a parent inside `source`: that half reads each
        // thread's id and source, nothing more of it. The edges are read by
        // their parent's index.
        let children_sql = plan.children_sql.unwrap();
        let children = audit_statement(&db, &children_sql).unwrap();
        assert!(
            children.scanned.is_subset(&strings(&["threads"])),
            "{children:?}"
        );
        let mut allowed = BTreeSet::from([
            ("threads".to_owned(), "id".to_owned()),
            ("threads".to_owned(), "source".to_owned()),
        ]);
        if edges {
            allowed.insert(("thread_spawn_edges".into(), "parent_thread_id".into()));
            allowed.insert(("thread_spawn_edges".into(), "child_thread_id".into()));
        }
        assert_eq!(store_columns(&db, &children_sql), allowed, "edges {edges}");

        let folders_sql = plan.folders_sql.unwrap();
        assert_eq!(
            store_columns(&db, &folders_sql),
            BTreeSet::from([
                ("threads".to_owned(), "id".to_owned()),
                ("threads".to_owned(), "cwd".to_owned()),
            ])
        );

        // Bound exactly where a statement takes the ids.
        assert!(plan.sessions_sql.contains("?1"));
        assert!(children_sql.contains("?1"));
        assert!(!folders_sql.contains("?1"));
    }
}
