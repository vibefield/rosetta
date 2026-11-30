//! The real adapters of three agents that keep their sessions in databases,
//! read through the metadata and stream phases with one session taken in.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rosetta_adapter_antigravity::AntigravityAdapter;
use rosetta_adapter_hermes::HermesAdapter;
use rosetta_adapter_opencode::OpenCodeAdapter;
use rosetta_adapter_support::AgentAdapter;
use rosetta_core::ids;
use rosetta_core::rows::RuntimeRow;
use rosetta_pipeline::{Instrument, Metric, discover, expand_data_root};

use super::{Locked, Run, plain, selected, taking_in};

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

/// The two conversations of Antigravity's 1.4.12 fixtures put in one root.
const CHOSEN: &str = "cd0b877e-f67e-4241-a1ba-f20ce86490cb";
const OTHER: &str = "e1db60b7-12b8-427e-98d4-2e6925df6e04";

fn antigravity_fixture(scenario: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
        "../../groundtruth/antigravity/fixtures/1.4.12/{scenario}/antigravity-cli"
    ))
}

/// Copy the tree at `from` into `to`, leaving out shared-memory files, which
/// a database rebuilds.
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else if !entry.file_name().to_string_lossy().ends_with("-shm") {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Every file under `dir`, relative to `root`.
fn files_under(root: &Path, dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(files_under(root, &path));
        } else {
            files.push(path.strip_prefix(root).unwrap().display().to_string());
        }
    }
    files
}

/// Antigravity's home with the `basic-chat` fixture's conversation and the
/// `resume` fixture's beside it: each its folder and its own database, and
/// both rows in the one summary index.
fn antigravity_home() -> (tempfile::TempDir, PathBuf) {
    let (home, root) = agent_home(&AntigravityAdapter);
    copy_tree(&antigravity_fixture("basic-chat"), &root);
    let other = antigravity_fixture("resume");
    copy_tree(
        &other.join(format!("brain/{OTHER}")),
        &root.join(format!("brain/{OTHER}")),
    );
    for suffix in ["", "-wal"] {
        std::fs::copy(
            other.join(format!("conversations/{OTHER}.db{suffix}")),
            root.join(format!("conversations/{OTHER}.db{suffix}")),
        )
        .unwrap();
    }
    // The other's summary row, from a copy of its index.
    let copied = home.path().join("other-summaries");
    copy_tree(&other, &copied);
    let conn = rusqlite::Connection::open(root.join("conversation_summaries.db")).unwrap();
    conn.execute(
        "ATTACH DATABASE ?1 AS other",
        [copied
            .join("conversation_summaries.db")
            .display()
            .to_string()],
    )
    .unwrap();
    let added = conn
        .execute(
            "INSERT INTO main.conversation_summaries
             SELECT * FROM other.conversation_summaries WHERE conversation_id = ?1",
            [OTHER],
        )
        .unwrap();
    assert_eq!(added, 1);
    conn.execute_batch("DETACH DATABASE other").unwrap();
    drop(conn);
    (home, root)
}

#[test]
fn antigravity_reads_one_conversation_in_place_and_answers_by_member_key() {
    let (home, root) = antigravity_home();
    let runtime = discovered(&AntigravityAdapter, home.path());
    // Everything of the other conversation but its row in the shared index.
    let mut closed = files_under(&root, &root.join(format!("brain/{OTHER}")));
    closed.push(format!("conversations/{OTHER}.db"));
    closed.push(format!("conversations/{OTHER}.db-wal"));
    let locked = Locked::new(
        &root,
        &closed.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    if locked.enforced {
        assert!(
            Run::new()
                .ingest(&AntigravityAdapter, &runtime, &root, &plain())
                .is_err(),
            "a whole read opens the locked files"
        );
    }

    let mut picked = Run::new();
    let opts = selected(&runtime, taking_in(&[], &[CHOSEN]));
    let (report, files) = picked
        .ingest(&AntigravityAdapter, &runtime, &root, &opts)
        .unwrap();
    drop(locked);

    // The chosen conversation's summary row, its own database and its
    // folder are read, in place; nothing of the other is.
    assert_eq!(picked.metric(Metric::SqliteCopies), 0);
    assert!(picked.metric(Metric::SqliteInPlaceReads) > 0);
    assert_eq!(picked.natives(), [CHOSEN]);
    assert_eq!(picked.journaled(), BTreeSet::from([CHOSEN.to_owned()]));
    assert_eq!((report.files_mismatched, report.sessions_not_found), (0, 0));
    let rostered: BTreeSet<&str> = files
        .iter()
        .map(|file| file.relative_path.as_str())
        .collect();
    let summary = format!("conversation_summaries.db#{CHOSEN}");
    let own = format!("conversations/{CHOSEN}.db#{CHOSEN}");
    assert!(rostered.contains(summary.as_str()), "{rostered:?}");
    assert!(rostered.contains(own.as_str()), "{rostered:?}");
    assert!(
        rostered
            .iter()
            .any(|path| path.starts_with(&format!("brain/{CHOSEN}/"))),
        "{rostered:?}"
    );
    assert!(!rostered.iter().any(|path| path.contains(OTHER)));
    assert!(!picked.ledger_text().contains(OTHER));

    // The door answers by the member's own key: every rostered path is
    // considered, and no source of the other conversation is.
    for path in &rostered {
        assert!(report.considered(&AntigravityAdapter, path), "{path}");
    }
    for path in [
        format!("conversation_summaries.db#{OTHER}"),
        format!("conversations/{OTHER}.db#{OTHER}"),
        format!("conversations/{OTHER}.db"),
        format!("brain/{OTHER}/.system_generated/logs/transcript.jsonl"),
    ] {
        assert!(!report.considered(&AntigravityAdapter, &path), "{path}");
    }

    // What it kept is what a whole read of the same root keeps for it.
    let mut whole = Run::new();
    whole
        .ingest(&AntigravityAdapter, &runtime, &root, &plain())
        .unwrap();
    assert_eq!(whole.natives().len(), 2);
    let id = ids::session_id(&runtime.id, CHOSEN);
    let taken = picked.identity(&id);
    assert_eq!(taken, whole.identity(&id));
    assert!(!taken.2.is_empty(), "the chosen conversation has messages");
}
