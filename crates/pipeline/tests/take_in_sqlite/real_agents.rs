//! The real adapters of two agents that keep their sessions in one shared
//! database, read through the metadata and stream phases with one session
//! taken in.

use std::path::{Path, PathBuf};

use rosetta_adapter_hermes::HermesAdapter;
use rosetta_adapter_opencode::OpenCodeAdapter;
use rosetta_adapter_support::AgentAdapter;
use rosetta_core::ids;
use rosetta_core::rows::RuntimeRow;
use rosetta_pipeline::{Instrument, Metric, discover, expand_data_root};

use super::{Run, plain, selected, taking_in};

/// The 1.x tables OpenCode's plans read, as its 1.18.22 schema declares them
/// (the columns no plan selects left out).
const OPENCODE_V1: &str = "
    CREATE TABLE session (
        id TEXT PRIMARY KEY, project_id TEXT NOT NULL, parent_id TEXT,
        slug TEXT NOT NULL, directory TEXT NOT NULL, title TEXT NOT NULL,
        version TEXT NOT NULL, time_created INTEGER NOT NULL,
        time_updated INTEGER NOT NULL
    );
    CREATE INDEX session_parent_idx ON session (parent_id);
    CREATE TABLE message (
        id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
        time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL,
        data TEXT NOT NULL
    );
    CREATE TABLE part (
        id TEXT PRIMARY KEY, message_id TEXT NOT NULL, session_id TEXT NOT NULL,
        time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL,
        data TEXT NOT NULL
    );
    CREATE TABLE event (
        id TEXT PRIMARY KEY, aggregate_id TEXT NOT NULL, seq INTEGER NOT NULL,
        type TEXT NOT NULL, data TEXT NOT NULL
    );";

/// An OpenCode 1.x session, with one user prompt of one text part.
fn opencode_session(id: &str, parent: Option<&str>, directory: &str, text: &str) -> String {
    let parent = parent.map_or("NULL".to_owned(), |parent| format!("'{parent}'"));
    let data = serde_json::json!({
        "role": "user",
        "agent": "build",
        "model": {"providerID": "mock", "modelID": "mock-model"},
        "time": {"created": 1_200}
    });
    let part = serde_json::json!({"type": "text", "text": text});
    format!(
        "INSERT INTO session VALUES ('{id}', 'p', {parent}, 's', '{directory}', 'T {id}', '1.18.22', 1000, 2000);
         INSERT INTO message VALUES ('{id}-m', '{id}', 1200, 1200, '{data}');
         INSERT INTO part VALUES ('{id}-p', '{id}-m', '{id}', 1200, 1200, '{part}');"
    )
}

/// A temp home, and the agent data root `adapter` discovers in it.
fn agent_home(adapter: &dyn AgentAdapter) -> (tempfile::TempDir, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let root = expand_data_root(&adapter.layout().data_root, home.path());
    std::fs::create_dir_all(&root).unwrap();
    (home, root)
}

fn discovered(adapter: &dyn AgentAdapter, home: &Path) -> RuntimeRow {
    let discoveries = discover(&[adapter], home, &plain(), &Instrument::new()).unwrap();
    assert!(discoveries[0].installed, "the database makes it installed");
    let mut runtime = discoveries[0].runtime.clone();
    runtime.enabled = true;
    runtime
}

/// Take in `chosen` through the real adapter and hold what it keeps to a
/// whole read of the same root.
fn read_through(adapter: &dyn AgentAdapter, home: &Path, root: &Path, chosen: &[&str]) -> Run {
    let runtime = discovered(adapter, home);
    let mut picked = Run::new();
    let opts = selected(&runtime, taking_in(&[], &chosen[..1]));
    picked.ingest(adapter, &runtime, root, &opts).unwrap();
    assert_eq!(picked.metric(Metric::SqliteCopies), 0);
    assert!(picked.metric(Metric::SqliteInPlaceReads) > 0);
    let mut kept = picked.natives();
    kept.retain(|native| chosen.contains(&native.as_str()));
    assert_eq!(kept.len(), chosen.len(), "{:?}", picked.natives());
    assert_eq!(picked.natives().len(), chosen.len());

    let mut whole = Run::new();
    whole.ingest(adapter, &runtime, root, &plain()).unwrap();
    assert!(whole.natives().len() > chosen.len());
    for native in chosen {
        let id = ids::session_id(&runtime.id, native);
        let taken = picked.identity(&id);
        assert_eq!(taken, whole.identity(&id), "{native}");
        assert!(!taken.2.is_empty(), "{native} has messages");
    }
    picked
}

#[test]
fn opencode_reads_one_session_and_its_child_in_place() {
    let (home, root) = agent_home(&OpenCodeAdapter);
    let conn = rusqlite::Connection::open(root.join("opencode.db")).unwrap();
    conn.execute_batch(&format!(
        "{OPENCODE_V1}
         {}
         {}
         {}",
        opencode_session("ses_one", None, "/w/one", "tonatiuh chosen prompt"),
        opencode_session("ses_kid", Some("ses_one"), "/w/one", "metztli child prompt"),
        opencode_session("ses_two", None, "/w/two", "citlali other prompt"),
    ))
    .unwrap();
    drop(conn);

    let picked = read_through(
        &OpenCodeAdapter,
        home.path(),
        &root,
        &["ses_one", "ses_kid"],
    );
    let text = picked.ledger_text();
    assert!(text.contains("tonatiuh") && text.contains("metztli"));
    assert!(!text.contains("citlali"), "{text}");
}

/// Hermes' home: its 0.20.5 fixture's database, with two roots and a child
/// of the first added.
fn hermes_home() -> (tempfile::TempDir, PathBuf) {
    let (home, root) = agent_home(&HermesAdapter);
    let db = root.join("state.db");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../groundtruth/hermes/fixtures/0.20.5/basic-chat/hermes-home/state.db"),
        &db,
    )
    .unwrap();
    let conn = rusqlite::Connection::open(&db).unwrap();
    for (id, parent, cwd, text) in [
        ("r1", None, "/w/one", "tonatiuh chosen prompt"),
        ("c1", Some("r1"), "/w/one", "metztli child prompt"),
        ("r2", None, "/w/two", "citlali other prompt"),
    ] {
        conn.execute(
            "INSERT INTO sessions (id, source, title, cwd, started_at, last_activity_at,
                                   parent_session_id)
             VALUES (?1, 'cli', ?2, ?3, 10.0, 10.5, ?4)",
            rusqlite::params![id, format!("added {id}"), cwd, parent],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (session_id, role, content, timestamp)
             VALUES (?1, 'user', ?2, 10.25)",
            rusqlite::params![id, text],
        )
        .unwrap();
    }
    drop(conn);
    (home, root)
}

#[test]
fn hermes_reads_one_session_and_its_child_in_place() {
    let (home, root) = hermes_home();
    let picked = read_through(&HermesAdapter, home.path(), &root, &["r1", "c1"]);
    let text = picked.ledger_text();
    assert!(text.contains("tonatiuh") && text.contains("metztli"));
    assert!(!text.contains("citlali"), "{text}");
}

#[test]
fn hermes_reads_one_session_beside_a_lock_file_its_database_glob_matches() {
    let (home, root) = hermes_home();
    // Hermes' database glob is `state.db*`, and its lock file matches it.
    std::fs::write(root.join("state.db.fts_rebuild.lock"), b"locked").unwrap();
    let picked = read_through(&HermesAdapter, home.path(), &root, &["r1", "c1"]);
    let text = picked.ledger_text();
    assert!(text.contains("tonatiuh") && text.contains("metztli"));
    assert!(!text.contains("citlali"), "{text}");
}
