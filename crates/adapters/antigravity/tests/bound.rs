//! A pass that opens only chosen conversations: the shared summary index read
//! by statements bound to them (`AgentAdapter::bound_plan`), on the database
//! in place; a conversation's own database found by its name
//! (`database_owner`); a file of its folder named by the id and kept only once
//! a database confirmed it (`named_path`).
//!
//! The summary stores are copies of a 1.4.12 fixture index (its schema as the
//! farm captured it), with conversations of every shape added beside its own.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rosetta_adapter_antigravity::{AntigravityAdapter, spec};
use rosetta_adapter_support::{AgentAdapter, BoundPlan, NamedPath, ProjectTakeIn};
use rosetta_capture::{
    InPlaceOutcome, SnapshotOutcome, audit_statement, open_in_place, snapshot_db,
};
use serde_json::Value;
use tempfile::TempDir;

const SCENARIOS: [&str; 4] = ["basic-chat", "resume", "tool-use", "usage"];

/// id, parent (empty: none), minute, workspace_uris: every shape a parent
/// chain takes, and the three ways a folder has been written.
const ADDED: [(&str, &str, u32, &str); 9] = [
    ("r1", "", 10, r#"["file:///w/a"]"#),
    ("c1", "r1", 11, "file:///w/a/sub"),
    ("g1", "c1", 12, ""),
    ("r2", "", 13, "/w/b"),
    ("o1", "gone", 14, "file:///w/a"),
    ("x1", "x2", 15, "file:///w/c"),
    ("x2", "x1", 16, "file:///w/c"),
    ("s1", "s1", 17, ""),
    ("t1", "r2", 18, r#"["file:///w/b/t"]"#),
];

fn fixture(scenario: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
        "../../../groundtruth/antigravity/fixtures/1.4.12/{scenario}/antigravity-cli"
    ))
}

/// Copy a fixture database with its `-wal`, so a row the writer left there
/// is copied too.
fn copy_db(from: &Path, to: &Path) {
    std::fs::copy(from, to).unwrap();
    let mut wal = from.as_os_str().to_owned();
    wal.push("-wal");
    let wal = PathBuf::from(wal);
    if wal.is_file() {
        let mut copied = to.as_os_str().to_owned();
        copied.push("-wal");
        std::fs::copy(&wal, PathBuf::from(copied)).unwrap();
    }
}

/// A copy of one fixture's summary index with [`ADDED`] beside its own row.
fn summaries(dir: &TempDir, scenario: &str) -> PathBuf {
    let db = dir.path().join("conversation_summaries.db");
    copy_db(&fixture(scenario).join("conversation_summaries.db"), &db);
    let conn = rusqlite::Connection::open(&db).unwrap();
    for (id, parent, minute, uris) in ADDED {
        conn.execute(
            "INSERT INTO conversation_summaries (conversation_id, title, preview,
                 last_modified_time, workspace_uris, parent_conversation_id,
                 last_user_input_time)
             VALUES (?1, ?2, '', ?3, ?4, ?5, ?3)",
            rusqlite::params![
                id,
                format!("added {id}"),
                format!("2026-08-25 05:{minute:02}:00.000+00:00"),
                uris,
                parent
            ],
        )
        .unwrap();
    }
    db
}

fn bound() -> BoundPlan {
    AntigravityAdapter
        .bound_plan(spec::CONVERSATION_SUMMARIES, &BTreeSet::new())
        .expect("the summary index has a bound plan")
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

fn whole_rows(db: &Path, stream: &str) -> Vec<String> {
    let plan = AntigravityAdapter.snapshot_plan(stream).unwrap();
    let SnapshotOutcome::Ready(copy) = snapshot_db(db).unwrap() else {
        panic!("{} did not copy", db.display());
    };
    copy.query_rows(&plan.sessions_sql, None).unwrap()
}

fn in_place(db: &Path, sql: &str, bind: Option<&str>) -> Vec<String> {
    let InPlaceOutcome::Ready(reader) = open_in_place(db).unwrap() else {
        panic!("{} should open", db.display());
    };
    reader
        .read(|txn| txn.query_rows(sql, bind))
        .unwrap()
        .expect("no other connection holds the database")
}

/// The store's own columns an audit heard, without `json_each`'s `value`.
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
fn the_bound_summary_rows_are_the_whole_reads_rows_for_those_ids() {
    for scenario in SCENARIOS {
        let dir = TempDir::new().unwrap();
        let db = summaries(&dir, scenario);
        let whole = whole_rows(&db, spec::CONVERSATION_SUMMARIES);
        let ids: Vec<String> = whole.iter().map(|row| native(row)).collect();
        assert_eq!(
            ids.len(),
            ADDED.len() + 1,
            "{scenario}: the fixture's own and ours"
        );

        let mut asks: Vec<Vec<String>> = ids.iter().map(|id| vec![id.clone()]).collect();
        asks.push(ids.clone());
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
fn each_root_and_folder_is_the_whole_reads() {
    let dir = TempDir::new().unwrap();
    let db = summaries(&dir, "basic-chat");
    let rows: Vec<Value> = in_place(
        &db,
        &bound().sessions_sql,
        Some(json(&ADDED.map(|(id, ..)| id)).as_str()),
    )
    .iter()
    .map(|row| value(row))
    .collect();
    let at = |id: &str| {
        rows.iter()
            .find(|row| row["native_session_id"] == id)
            .unwrap()
    };
    assert_eq!(at("g1")["root_native_session_id"], "r1");
    assert_eq!(at("t1")["root_native_session_id"], "r2");
    assert_eq!(
        at("o1")["root_native_session_id"],
        "gone",
        "a missing parent stands in"
    );
    assert_eq!(at("r1")["cwd"], "/w/a");
    assert_eq!(at("c1")["cwd"], "/w/a/sub");
    assert_eq!(at("r2")["cwd"], "/w/b");
    assert!(at("g1")["cwd"].is_null(), "an empty folder is no folder");
    assert_eq!(at("r1")["role"], "main");
    assert_eq!(at("c1")["role"], "subagent");
}

#[test]
fn the_children_are_the_direct_children_of_the_chosen_ids() {
    let dir = TempDir::new().unwrap();
    let db = summaries(&dir, "resume");
    let whole: Vec<Value> = whole_rows(&db, spec::CONVERSATION_SUMMARIES)
        .iter()
        .map(|row| value(row))
        .collect();
    let children_sql = bound().children_sql.expect("a parent column");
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
        let got: BTreeSet<String> = in_place(&db, &children_sql, Some(json(&ask).as_str()))
            .iter()
            .map(|row| native(row))
            .collect();
        assert_eq!(got, expected, "{ask:?}");
    }
}

#[test]
fn the_statements_read_what_the_contract_lets_them() {
    let dir = TempDir::new().unwrap();
    let db = summaries(&dir, "tool-use");
    let plan = bound();
    let sessions = audit_statement(&db, &plan.sessions_sql).unwrap();
    assert!(sessions.scanned.is_empty(), "{sessions:?}");

    // No index serves the parent column: each row's id and parent are read,
    // nothing more of it.
    let children_sql = plan.children_sql.unwrap();
    let children = audit_statement(&db, &children_sql).unwrap();
    assert!(
        children
            .scanned
            .is_subset(&BTreeSet::from(["conversation_summaries".to_owned()])),
        "{children:?}"
    );
    assert_eq!(
        store_columns(&db, &children_sql),
        columns([
            ("conversation_summaries", "conversation_id"),
            ("conversation_summaries", "parent_conversation_id"),
        ])
    );

    let folders_sql = plan.folders_sql.unwrap();
    assert_eq!(
        store_columns(&db, &folders_sql),
        columns([
            ("conversation_summaries", "conversation_id"),
            ("conversation_summaries", "workspace_uris"),
        ])
    );
    let whole: Vec<Value> = whole_rows(&db, spec::CONVERSATION_SUMMARIES)
        .iter()
        .map(|row| value(row))
        .collect();
    let rows: Vec<Value> = in_place(&db, &folders_sql, None)
        .iter()
        .map(|row| value(row))
        .collect();
    assert_eq!(rows.len(), whole.len(), "one row per conversation");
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

    assert!(plan.sessions_sql.contains("?1"));
    assert!(children_sql.contains("?1"));
    assert!(!folders_sql.contains("?1"));
}

/// What a pass does with a conversation's own database: read it whole, in
/// place, and keep it only when every conversation it lists is its owner.
fn holds_only_its_owner(root: &Path, relative_path: &str) -> bool {
    let owner = AntigravityAdapter
        .database_owner(spec::CONVERSATION_DB, relative_path)
        .expect("a conversation's database names its owner");
    let db = root.join(relative_path);
    let plan = AntigravityAdapter
        .snapshot_plan(spec::CONVERSATION_DB)
        .unwrap();
    let listed: Vec<String> = in_place(&db, &plan.sessions_sql, None)
        .iter()
        .map(|row| native(row))
        .collect();
    !listed.is_empty() && listed.iter().all(|id| *id == owner)
}

#[test]
fn a_conversations_database_is_its_own_and_one_that_lists_another_is_refused() {
    let fixture_dir = fixture("basic-chat").join("conversations");
    let cascade = "cd0b877e-f67e-4241-a1ba-f20ce86490cb";
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join("conversations")).unwrap();
    let from = fixture_dir.join(format!("{cascade}.db"));

    let own = format!("conversations/{cascade}.db");
    copy_db(&from, &dir.path().join(&own));
    assert_eq!(
        AntigravityAdapter.database_owner(spec::CONVERSATION_DB, &own),
        Some(cascade.to_owned())
    );
    assert!(holds_only_its_owner(dir.path(), &own));

    // The same store under another conversation's name: its cascade is not
    // that conversation.
    let other = "conversations/11111111-2222-3333-4444-555555555555.db";
    copy_db(&from, &dir.path().join(other));
    assert!(!holds_only_its_owner(dir.path(), other));

    // A store that lists a second cascade beside its own.
    let shared = "conversations/22222222-2222-3333-4444-555555555555.db";
    copy_db(&from, &dir.path().join(shared));
    let conn = rusqlite::Connection::open(dir.path().join(shared)).unwrap();
    conn.execute(
        "UPDATE trajectory_meta SET cascade_id = '22222222-2222-3333-4444-555555555555'",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO trajectory_meta (trajectory_id, cascade_id) VALUES ('another', ?1)",
        [cascade],
    )
    .unwrap();
    drop(conn);
    assert!(!holds_only_its_owner(dir.path(), shared));

    // Its database is read whole: it is the conversation's alone.
    assert!(
        AntigravityAdapter
            .bound_plan(spec::CONVERSATION_DB, &BTreeSet::new())
            .is_none()
    );
}

#[test]
fn only_a_conversations_database_names_an_owner() {
    let owner = |stream: &str, path: &str| AntigravityAdapter.database_owner(stream, path);
    assert_eq!(
        owner(spec::CONVERSATION_DB, "conversations/abc.db").as_deref(),
        Some("abc")
    );
    for path in [
        "conversations/abc.db-wal",
        "conversations/abc.db-shm",
        "conversations/.db",
        "conversations/a/b.db",
        "conversation_summaries.db",
        "brain/abc/.system_generated/logs/transcript.jsonl",
    ] {
        assert_eq!(owner(spec::CONVERSATION_DB, path), None, "{path}");
    }
    assert_eq!(
        owner(spec::CONVERSATION_SUMMARIES, "conversations/abc.db"),
        None
    );
    assert_eq!(owner(spec::TRANSCRIPT, "conversations/abc.db"), None);
}

#[test]
fn a_conversations_folder_is_named_by_its_id_and_waits_for_a_database() {
    let id = "11111111-2222-3333-4444-555555555555";
    for path in [
        format!("brain/{id}/.system_generated/logs/transcript.jsonl"),
        format!("brain/{id}/.system_generated/logs/chunks/transcript/00000000.jsonl"),
        format!("brain/{id}/scratch/notes.md"),
    ] {
        assert_eq!(
            AntigravityAdapter.named_path(&path),
            Some(NamedPath {
                owner: id.to_owned(),
                session: Some(id.to_owned()),
                confirm: true,
            }),
            "{path}"
        );
    }
    let (folder, folder_slash, database) = (
        format!("brain/{id}"),
        format!("brain/{id}/"),
        format!("conversations/{id}.db"),
    );
    for path in [
        "brain",
        "brain/",
        "brain//logs/transcript.jsonl",
        folder.as_str(),
        folder_slash.as_str(),
        database.as_str(),
        "conversation_summaries.db",
        "settings.json",
    ] {
        assert_eq!(AntigravityAdapter.named_path(path), None, "{path}");
    }
    assert_eq!(AntigravityAdapter.project_take_in(), ProjectTakeIn::Columns);
}

#[test]
fn only_the_summary_index_is_bound() {
    for stream in [
        spec::TRANSCRIPT,
        spec::CONVERSATION_DB,
        spec::TRANSCRIPT_FULL,
        "settings",
    ] {
        assert!(
            AntigravityAdapter
                .bound_plan(stream, &BTreeSet::new())
                .is_none(),
            "{stream}"
        );
    }
}
