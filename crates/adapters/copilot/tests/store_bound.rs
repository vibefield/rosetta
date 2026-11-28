//! A pass that opens only chosen sessions reads the session store, which
//! every session shares, by a statement bound to them
//! (`AgentAdapter::bound_plan`), on the database in place. The bound
//! statement is held to the whole plan's answer for the same ids, and to what
//! it may read: with one session taken in, no statement reads a row of
//! another session, so no table is read from an end.
//!
//! Each store is built from the runtime's own DDL: 1.0.80's (with 1.0.88's
//! two added columns) as `store_usage.rs` quotes it, and the usage table of
//! the 1.0.105 schema the farm dumped. Numbers only.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rosetta_adapter_copilot::{CopilotAdapter, spec};
use rosetta_adapter_support::{AgentAdapter, BoundPlan, ProjectTakeIn};
use rosetta_capture::{
    InPlaceOutcome, SnapshotOutcome, audit_statement, open_in_place, snapshot_db,
};
use serde_json::Value;
use tempfile::TempDir;

/// runtime.node 1.0.80's usage table and its index, and 1.0.88's columns.
const DDL_1_0_80: &str = "
CREATE TABLE assistant_usage_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    turn_index INTEGER,
    agent_id TEXT,
    parent_tool_call_id TEXT,
    model TEXT NOT NULL,
    input_tokens INTEGER,
    output_tokens INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    reasoning_tokens INTEGER,
    total_nano_aiu INTEGER,
    request_multiplier REAL,
    duration_ms INTEGER,
    time_to_first_token_ms INTEGER,
    inter_token_latency_ms INTEGER,
    initiator TEXT,
    api_endpoint TEXT,
    reasoning_effort TEXT,
    finish_reason TEXT,
    content_filter_triggered INTEGER,
    token_details_json TEXT,
    created_at TEXT DEFAULT (datetime('now'))
);
CREATE INDEX idx_assistant_usage_events_session ON assistant_usage_events(session_id, id);
ALTER TABLE assistant_usage_events ADD COLUMN output_ttft_ms REAL;
ALTER TABLE assistant_usage_events ADD COLUMN copilot_usage_model TEXT;
";

const SCHEMA_1_0_105: &str =
    include_str!("../../../../groundtruth/copilot/sources/1.0.105.sqlite-schema.sql");

/// The usage table's statements of the 1.0.105 dump: the table and every
/// index on it. The dump's comments go first: one of them holds a `;`.
fn ddl_1_0_105() -> String {
    let statements: String = SCHEMA_1_0_105
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    statements
        .split(';')
        .filter(|statement| {
            let statement = statement.trim_start();
            statement.starts_with("CREATE TABLE assistant_usage_events")
                || (statement.starts_with("CREATE INDEX")
                    && statement.contains("ON assistant_usage_events"))
        })
        .map(|statement| format!("{statement};"))
        .collect()
}

/// Two metered sessions, one unmetered (BYOK) session and one with a metered
/// row among unmetered ones.
const SESSIONS: [(&str, &[i64]); 4] = [
    (
        "aaaaaaaa-0000-4000-8000-000000000001",
        &[5_000, 7_000, 9_000],
    ),
    ("bbbbbbbb-0000-4000-8000-000000000002", &[1_000, 2_000]),
    ("cccccccc-0000-4000-8000-000000000003", &[0, 0]),
    ("dddddddd-0000-4000-8000-000000000004", &[0, 3_000, 0]),
];
const A: &str = SESSIONS[0].0;
const B: &str = SESSIONS[1].0;
const BYOK: &str = SESSIONS[2].0;
const MIXED: &str = SESSIONS[3].0;

/// A store of `ddl`'s shape in `dir`, holding [`SESSIONS`], their rows
/// interleaved.
fn store(dir: &Path, ddl: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let db = dir.join("session-store.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    // The usage rows name a `sessions` row this store leaves out.
    conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
    conn.execute_batch(ddl).unwrap();
    let longest = SESSIONS.iter().map(|(_, rows)| rows.len()).max().unwrap();
    let mut minute = 0;
    for turn in 0..longest {
        for (session, rows) in SESSIONS {
            let Some(nano_aiu) = rows.get(turn) else {
                continue;
            };
            minute += 1;
            conn.execute(
                "INSERT INTO assistant_usage_events
                     (session_id, turn_index, model, input_tokens, output_tokens,
                      total_nano_aiu, created_at)
                 VALUES (?1, ?2, 'gpt-5.6-terra', 100, 10, ?3, ?4)",
                rusqlite::params![
                    session,
                    turn as i64,
                    nano_aiu,
                    format!("2026-08-27T01:{minute:02}:00.000Z")
                ],
            )
            .unwrap();
        }
    }
    db
}

/// One store of each shape, each in a folder of its own under `dir`.
fn stores(dir: &TempDir) -> Vec<(&'static str, PathBuf)> {
    vec![
        ("1.0.80", store(&dir.path().join("1.0.80"), DDL_1_0_80)),
        (
            "1.0.105",
            store(&dir.path().join("1.0.105"), &ddl_1_0_105()),
        ),
    ]
}

fn bound() -> BoundPlan {
    CopilotAdapter
        .bound_plan(spec::SESSION_STORE, &BTreeSet::new())
        .expect("the session store has a bound plan")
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
    let plan = CopilotAdapter.snapshot_plan(spec::SESSION_STORE).unwrap();
    let SnapshotOutcome::Ready(copy) = snapshot_db(db).unwrap() else {
        panic!("{} did not copy", db.display());
    };
    copy.query_rows(&plan.sessions_sql, None).unwrap()
}

/// One statement's rows, read in place, and the full-scan steps it took.
fn in_place(db: &Path, sql: &str, bind: Option<&str>) -> (Vec<String>, u64) {
    let InPlaceOutcome::Ready(reader) = open_in_place(db).unwrap() else {
        panic!("{} should open", db.display());
    };
    let rows = reader
        .read(|txn| txn.query_rows(sql, bind))
        .unwrap()
        .expect("no other connection holds the store");
    (rows, reader.stats().fullscan_steps)
}

#[test]
fn the_bound_session_rows_are_the_whole_reads_rows_for_those_ids() {
    let dir = TempDir::new().unwrap();
    for (version, db) in stores(&dir) {
        let whole = whole_rows(&db);
        let listed: Vec<String> = whole.iter().map(|row| native(row)).collect();
        assert_eq!(listed, [A, B, MIXED], "{version}: metered sessions alone");

        let asks: [&[&str]; 6] = [&[A], &[B], &[A, B], &[BYOK], &[MIXED, A], &[A, "nobody", A]];
        for ask in asks {
            let asked: BTreeSet<&str> = ask.iter().copied().collect();
            let expected: Vec<&String> = whole
                .iter()
                .filter(|row| asked.contains(native(row).as_str()))
                .collect();
            let (got, _) = in_place(&db, &bound().sessions_sql, Some(&json(ask)));
            assert_eq!(
                got.iter().collect::<Vec<_>>(),
                expected,
                "{version}: {ask:?}"
            );
        }
    }
}

#[test]
fn with_one_session_taken_in_no_statement_reads_another_sessions_row() {
    let dir = TempDir::new().unwrap();
    let records = CopilotAdapter
        .snapshot_plan(spec::SESSION_STORE)
        .unwrap()
        .record_queries;
    for (version, db) in stores(&dir) {
        // The plans: each statement steps through the session index alone,
        // never through a table from an end.
        let sessions = audit_statement(&db, &bound().sessions_sql).unwrap();
        assert!(sessions.scanned.is_empty(), "{version}: {sessions:?}");
        for query in &records {
            let audit = audit_statement(&db, &query.sql).unwrap();
            assert!(
                audit.scanned.is_empty(),
                "{version}: {}: {audit:?}",
                query.name
            );
        }

        // The reads: the chosen session's rows, and no other's.
        let (listed, steps) = in_place(&db, &bound().sessions_sql, Some(&json(&[A])));
        assert_eq!(
            listed.iter().map(|row| native(row)).collect::<Vec<_>>(),
            [A]
        );
        assert_eq!(steps, 0, "{version}");
        for query in &records {
            let (rows, steps) = in_place(&db, &query.sql, Some(A));
            assert_eq!(rows.len(), 3, "{version}: {}", query.name);
            for row in &rows {
                let row: Value = serde_json::from_str(row).unwrap();
                assert_eq!(row["session_id"], A, "{version}: {row}");
            }
            assert_eq!(steps, 0, "{version}: {}", query.name);
        }
    }
}

#[test]
fn the_session_statement_binds_its_ids_and_the_store_alone_is_bound() {
    let plan = bound();
    assert!(plan.sessions_sql.contains("?1"));
    assert_eq!(plan.children_sql, None, "the store names no parent");
    assert_eq!(plan.folders_sql, None, "nor a working folder");
    assert_eq!(
        CopilotAdapter.database_owner(spec::SESSION_STORE, "session-store.db"),
        None,
        "a store every session shares"
    );
    for stream in [spec::EVENTS, spec::SESSION_WORKSPACE, "session-db"] {
        assert!(
            CopilotAdapter
                .bound_plan(stream, &BTreeSet::new())
                .is_none(),
            "{stream}"
        );
    }
    assert_eq!(CopilotAdapter.project_take_in(), ProjectTakeIn::None);
}

#[test]
fn a_sessions_folder_is_named_for_it_and_nothing_else_is() {
    for file in ["events.jsonl", "workspace.yaml"] {
        let name = CopilotAdapter
            .named_path(&format!("session-state/{A}/{file}"))
            .unwrap_or_else(|| panic!("{file} is named"));
        assert_eq!(
            (name.owner.as_str(), name.session.as_deref(), name.confirm),
            (A, Some(A), false),
            "{file}"
        );
    }
    for unnamed in [
        "session-store.db".to_owned(),
        format!("session-state/{A}/session.db"),
        format!("session-state/{A}/checkpoints/index.md"),
        "session-state//events.jsonl".to_owned(),
        "logs/process.log".to_owned(),
    ] {
        assert_eq!(CopilotAdapter.named_path(&unnamed), None, "{unnamed}");
    }
}
