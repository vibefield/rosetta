//! SqliteSnapshot driver integration: a fake database-first agent (the shape
//! of opencode/hermes) proves the whole path — session enumeration at meta,
//! virtual per-session sources, stamp cheap-skips, per-session generation
//! swaps on content change, vanished-session sweeps, and rebuild from the
//! ledger with no SQLite involvement at all.

use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use rosetta_adapter_support::{
    AgentAdapter, FileStat, GroundTruthDoc, LineOutcome, LineStatus, NormalizeCtx, SkimResult,
    SnapshotPlan, SnapshotQuery, StreamDriver,
};
use rosetta_capture::{Ledger, ScriptedEvents, db_stamp};
use rosetta_core::rows::{MessageKind, MessageRow, RuntimeRow};
use rosetta_core::{IngestOp, ids};
use rosetta_pipeline::{
    IngestOptions, Instrument, LiveOptions, LiveRunner, Metric, discover, expand_data_root,
    meta_ingest_into, rebuild_runtime, stream_backfill_into,
};
use rosetta_store::{Store, queries};
use tempfile::TempDir;

fn assert_ram_only_reconciliation(store: &Store) {
    let private_objects: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_schema
             WHERE name IN (
               'source_op', 'pending_merge', 'tool_update_fact', 'session_title_fact'
             )",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(private_objects, 0);
}

struct FakeDbAgent;

impl AgentAdapter for FakeDbAgent {
    fn kind(&self) -> &'static str {
        "fakedb"
    }

    fn layout(&self) -> &GroundTruthDoc {
        static LAYOUT: OnceLock<GroundTruthDoc> = OnceLock::new();
        LAYOUT.get_or_init(|| {
            GroundTruthDoc::parse(
                r#"{"agent":"fakedb","data_root":"~/.fakedb","streams":[
                    {"id":"db","glob":"agent.db*","file_format":"sqlite",
                     "discipline":"database","evidence":"fixture"}]}"#,
            )
            .unwrap()
        })
    }

    fn stream_driver(&self, stream_id: &str) -> Option<StreamDriver> {
        (stream_id == "db").then_some(StreamDriver::SqliteSnapshot)
    }

    fn normalizer_version(&self) -> u32 {
        1
    }

    fn snapshot_plan(&self, stream_id: &str) -> Option<SnapshotPlan> {
        (stream_id == "db").then(|| SnapshotPlan {
            sessions_sql: "SELECT id AS native_session_id, title, cwd, updated_at
                           FROM sessions ORDER BY id"
                .to_string(),
            record_queries: vec![SnapshotQuery {
                name: "messages".to_string(),
                sql: "SELECT id, role, body FROM messages WHERE session = ?1 ORDER BY id"
                    .to_string(),
            }],
        })
    }

    fn skim(&self, _stream_id: &str, _stat: &FileStat, _head: &[u8], _tail: &[u8]) -> SkimResult {
        SkimResult::default()
    }

    fn init_state(&self) -> Option<Box<dyn Any + Send>> {
        None
    }

    fn ingest_line(&self, ctx: &mut NormalizeCtx, _stream_id: &str, line: &[u8]) -> LineOutcome {
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
            return LineOutcome {
                ops: vec![],
                status: LineStatus::HardError {
                    code: "invalid_json".to_string(),
                },
            };
        };
        if value.get("query").and_then(|v| v.as_str()) != Some("messages") {
            return LineOutcome {
                ops: vec![],
                status: LineStatus::UnknownType,
            };
        }
        let row = &value["row"];
        let id = row["id"].as_i64().unwrap_or_default();
        if row["role"].as_str() == Some("broken") {
            return LineOutcome {
                ops: vec![],
                status: LineStatus::HardError {
                    code: "broken_fixture_row".to_string(),
                },
            };
        }
        let kind = match row["role"].as_str() {
            Some("user") => MessageKind::User,
            _ => MessageKind::Agent,
        };
        let message = MessageRow {
            timeline_id: ids::timeline_id(&ctx.session_id, &format!("msg-{id}")),
            session_id: ctx.session_id.clone(),
            ordinal: ctx.take_ordinal(),
            kind,
            subtype: None,
            uuid: Some(format!("msg-{id}")),
            parent_uuid: None,
            ts: Some(id * 1_000),
            model: None,
            effort: None,
            content: row["body"].as_str().map(str::to_owned),
            tool: None,
            attachments: Vec::new(),
            citations: Vec::new(),
            group: None,
            response: None,
            block_index: None,
            branch_tool_id: None,
            usage: None,
            agent_version: ctx.agent_version.clone(),
            src_cursor: ctx.src_cursor,
            src_offset: ctx.src_offset,
        };
        LineOutcome::parsed(IngestOp::project_message(message))
    }
}

fn seed_db(path: &Path) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT, cwd TEXT, updated_at INTEGER);
         CREATE TABLE messages (id INTEGER PRIMARY KEY, session TEXT, role TEXT, body TEXT);
         INSERT INTO sessions VALUES ('sess-a', 'Alpha work', '/w/alpha', 1000);
         INSERT INTO sessions VALUES ('sess-b', 'Beta work', '/w/beta', 2000);
         INSERT INTO messages VALUES (1, 'sess-a', 'user', 'ometeotl first prompt');
         INSERT INTO messages VALUES (2, 'sess-a', 'agent', 'ometeotl first reply');
         INSERT INTO messages VALUES (3, 'sess-b', 'user', 'xolotl beta prompt');",
    )
    .unwrap();
    conn
}

struct Harness {
    _home: TempDir,
    root: PathBuf,
    db: PathBuf,
    runtime: RuntimeRow,
    store: Store,
    opts: IngestOptions,
    instrument: Instrument,
}

fn harness() -> Harness {
    let adapter = &FakeDbAgent;
    let home = TempDir::new().unwrap();
    let root = expand_data_root(&adapter.layout().data_root, home.path());
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("agent.db");
    drop(seed_db(&db));
    // Written a while ago, not in the last second.
    let written = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    let file = std::fs::File::options().write(true).open(&db).unwrap();
    file.set_modified(written).unwrap();

    let opts = IngestOptions::default();
    let instrument = Instrument::new();
    let discoveries = discover(&[adapter], home.path(), &opts, &instrument).unwrap();
    assert!(discoveries[0].installed);
    let mut runtime = discoveries[0].runtime.clone();
    runtime.enabled = true;

    Harness {
        _home: home,
        root,
        db,
        runtime,
        store: Store::open_in_memory().unwrap(),
        opts,
        instrument,
    }
}

#[test]
fn excluded_members_of_one_database_are_not_captured_or_rewritten() {
    let mut h = harness();
    let ledger_dir = h._home.path().join("ledger");
    let mut ledger = Ledger::open(&ledger_dir).unwrap();
    h.opts.exclude_cwds = rosetta_pipeline::CwdExclusions::new(["/w/beta".into()]).unwrap();
    let (meta, files) = meta_ingest_into(
        &FakeDbAgent,
        &h.runtime,
        &h.root,
        &mut h.store,
        &h.opts,
        &h.instrument,
        Some(&mut ledger),
    )
    .unwrap();
    assert_eq!(meta.sessions, 1);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].native_session_id, "sess-a");
    stream_backfill_into(
        &FakeDbAgent,
        &h.runtime,
        &h.root,
        &mut h.store,
        &files,
        &h.opts,
        &h.instrument,
        Some(&mut ledger),
    )
    .unwrap();
    ledger.flush().unwrap();
    assert!(
        queries::search(h.store.conn(), "xolotl", 5)
            .unwrap()
            .is_empty()
    );
    for entry in rosetta_capture::scan_ledger(&ledger_dir).unwrap().entries {
        if let rosetta_capture::LedgerEntry::Raw { source, .. } = entry {
            assert_eq!(source.native_session_id, "sess-a");
        }
    }
    // Retire the already indexed member while the same physical database
    // continues to admit and update other sessions.
    h.opts.exclude_cwds = rosetta_pipeline::CwdExclusions::new(["/w/alpha".into()]).unwrap();
    let before =
        queries::session(h.store.conn(), &ids::session_id(&h.runtime.id, "sess-a")).unwrap();
    let conn = rusqlite::Connection::open(&h.db).unwrap();
    conn.execute_batch("UPDATE messages SET body='excludedreplacement' WHERE session='sess-a'; UPDATE sessions SET title='Excluded new title' WHERE id='sess-a';").unwrap();
    drop(conn);
    let (_, files) = meta_ingest_into(
        &FakeDbAgent,
        &h.runtime,
        &h.root,
        &mut h.store,
        &h.opts,
        &h.instrument,
        Some(&mut ledger),
    )
    .unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].native_session_id, "sess-b");
    stream_backfill_into(
        &FakeDbAgent,
        &h.runtime,
        &h.root,
        &mut h.store,
        &files,
        &h.opts,
        &h.instrument,
        Some(&mut ledger),
    )
    .unwrap();
    assert_eq!(
        queries::session(h.store.conn(), &ids::session_id(&h.runtime.id, "sess-a")).unwrap(),
        before
    );
    assert_eq!(
        queries::search(h.store.conn(), "xolotl", 5).unwrap().len(),
        1
    );
    assert_eq!(
        queries::search(h.store.conn(), "ometeotl", 5)
            .unwrap()
            .len(),
        2
    );
    assert!(
        queries::search(h.store.conn(), "excludedreplacement", 5)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_retired_snapshot_generation_is_not_reused_when_capture_resumes() {
    let mut h = harness();
    let (_, files) = meta_ingest_into(
        &FakeDbAgent,
        &h.runtime,
        &h.root,
        &mut h.store,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();
    let file = &files[0];
    let source = rosetta_capture::SourceDef {
        ledger_only: file.ledger_only,
        relative_path: file.relative_path.clone(),
        stream_id: file.stream_id.clone(),
        session_id: file.session_id.clone(),
        native_session_id: file.native_session_id.clone(),
        agent_version: file.agent_version.clone(),
    };
    rosetta_pipeline::reserve_retired_generation(
        &FakeDbAgent,
        &h.runtime,
        &mut h.store,
        &source,
        7,
        &h.instrument,
    )
    .unwrap();
    stream_backfill_into(
        &FakeDbAgent,
        &h.runtime,
        &h.root,
        &mut h.store,
        &files,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();
    let cursor = queries::cursor_state(h.store.conn(), &h.runtime.id, &file.relative_path)
        .unwrap()
        .unwrap();
    assert_eq!(cursor.active_generation, 8);
    assert_eq!(cursor.highest_generation, 8);
}

#[test]
fn database_sessions_flow_end_to_end() {
    let adapter = &FakeDbAgent;
    let mut h = harness();

    let (meta, files) = meta_ingest_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();
    assert_eq!(meta.sessions, 2, "one session per db row, not per file");
    assert_eq!(meta.projects, 2);
    assert_eq!(files.len(), 2);
    assert!(files.iter().all(|file| file.relative_path.contains('#')));

    let stream = stream_backfill_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &files,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();
    assert_eq!(stream.records, 3);
    assert_eq!(stream.stats.messages_inserted, 3);
    assert_eq!(stream.hard_errors, 0);
    assert_eq!(stream.sessions_indexed, 2);
    assert_eq!(
        h.instrument.snapshot().get(Metric::PayloadBytes),
        stream.payload_bytes
    );
    assert_eq!(h.instrument.snapshot().get(Metric::SessionsDiscovered), 2);
    assert_eq!(
        queries::search(h.store.conn(), "ometeotl", 5)
            .unwrap()
            .len(),
        2
    );

    // Untouched declared content: a consistent backup is still audited, but
    // the revision check writes nothing.
    let quiet = stream_backfill_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &files,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();
    assert_eq!(quiet.batches, 0, "equal stamps must write nothing");
    assert_eq!(quiet.records, 0);

    // Same-size rewrite with the original mtime: metadata is deliberately
    // identical, yet the full declared-content audit must detect it.
    let metadata = std::fs::metadata(&h.db).unwrap();
    let modified = metadata.modified().unwrap();
    let before_stamp = db_stamp(&h.db).unwrap().unwrap();
    let conn = rusqlite::Connection::open(&h.db).unwrap();
    conn.execute(
        "UPDATE messages SET body = ?1 WHERE id = 2",
        ["changed same payload"],
    )
    .unwrap();
    drop(conn);
    assert_eq!(std::fs::metadata(&h.db).unwrap().len(), metadata.len());
    std::fs::File::options()
        .write(true)
        .open(&h.db)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(modified))
        .unwrap();
    assert_eq!(db_stamp(&h.db).unwrap().unwrap(), before_stamp);
    let audited = stream_backfill_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &files,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();
    assert_eq!(audited.generations_restarted, 1);
    assert_eq!(
        queries::search(h.store.conn(), "payload", 5).unwrap().len(),
        1
    );

    // Session A changes (an edit and an append); B's content is unchanged.
    std::thread::sleep(std::time::Duration::from_millis(5));
    let conn = rusqlite::Connection::open(&h.db).unwrap();
    conn.execute_batch(
        "UPDATE messages SET body = 'ometeotl corrected reply' WHERE id = 2;
         INSERT INTO messages VALUES (4, 'sess-a', 'user', 'ometeotl follow-up');
         UPDATE sessions SET updated_at = 5000 WHERE id = 'sess-a';",
    )
    .unwrap();
    drop(conn);

    let changed = stream_backfill_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &files,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();
    assert_eq!(
        changed.generations_restarted, 1,
        "only session A swaps generations"
    );
    assert_eq!(changed.records, 3, "only A's records are re-normalized");
    let total: i64 = h
        .store
        .conn()
        .query_row("SELECT COUNT(*) FROM message", [], |row| row.get(0))
        .unwrap();
    assert_eq!(total, 4);
    assert_eq!(
        queries::search(h.store.conn(), "corrected", 5)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        queries::search(h.store.conn(), "reply", 5).unwrap().len(),
        1,
        "the old body must be swept from FTS"
    );

    // Session B vanishes from the database entirely (the agent pruned it):
    // its last projected generation stays, like a deleted JSONL transcript's.
    std::thread::sleep(std::time::Duration::from_millis(5));
    let conn = rusqlite::Connection::open(&h.db).unwrap();
    conn.execute_batch(
        "DELETE FROM messages WHERE session = 'sess-b';
         DELETE FROM sessions WHERE id = 'sess-b';",
    )
    .unwrap();
    drop(conn);
    let (meta, current_files) = meta_ingest_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();
    assert_eq!(meta.sessions, 1);
    assert_eq!(
        current_files.len(),
        1,
        "the removed session is neither re-admitted nor tombstoned"
    );
    let kept = stream_backfill_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &current_files,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();
    assert_eq!(kept.generations_restarted, 0);
    assert_eq!(
        queries::search(h.store.conn(), "xolotl", 5).unwrap().len(),
        1,
        "a pruned session keeps its rows and usage"
    );
    assert_ram_only_reconciliation(&h.store);
}

#[test]
fn database_glob_auxiliary_files_are_inventory_only() {
    let adapter = &FakeDbAgent;
    let mut h = harness();
    std::fs::write(h.root.join("agent.db.fts_rebuild.lock"), b"locked").unwrap();

    let (meta, files) = meta_ingest_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();

    assert_eq!(meta.files_matched, 2);
    assert_eq!(meta.files_inventory_only, 1);
    assert_eq!(meta.files_vanished, 0);
    assert_eq!(meta.sessions, 2);
    assert_eq!(files.len(), 2);
    assert!(
        files
            .iter()
            .all(|file| file.relative_path.starts_with("agent.db#"))
    );
}

#[test]
fn live_database_hint_reenumerates_virtual_session_membership() {
    let adapter = &FakeDbAgent;
    let mut h = harness();
    let (_, files) = meta_ingest_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();
    stream_backfill_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &files,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();

    let mut events = ScriptedEvents::default();
    events.push_changed("agent.db");
    let mut runner = LiveRunner::start(
        adapter,
        h.runtime.clone(),
        h.root.clone(),
        Box::new(events),
        &mut h.store,
        h.opts.clone(),
        LiveOptions {
            tick: Duration::ZERO,
            poll_interval: Duration::from_secs(3600),
            max_coalesced: 8,
        },
        &h.instrument,
    )
    .unwrap();

    let connection = rusqlite::Connection::open(&h.db).unwrap();
    connection
        .execute_batch(
            "INSERT INTO sessions VALUES ('sess-c', 'Gamma work', '/w/gamma', 9000);
             INSERT INTO messages VALUES (9, 'sess-c', 'user', 'newly admitted tezcatlipoca');",
        )
        .unwrap();
    drop(connection);
    runner.tick(&mut h.store, &h.instrument).unwrap();

    assert_eq!(runner.report().admissions, 1);
    assert_eq!(
        queries::search(h.store.conn(), "tezcatlipoca", 5)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn deleted_database_keeps_every_virtual_member() {
    let adapter = &FakeDbAgent;
    let mut h = harness();
    let (_, files) = meta_ingest_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();
    stream_backfill_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &files,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();
    assert_eq!(
        queries::search(h.store.conn(), "ometeotl", 5)
            .unwrap()
            .len(),
        2
    );

    // The whole store disappears: every member keeps its last generation.
    std::fs::remove_file(&h.db).unwrap();
    let (_, files) = meta_ingest_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();
    assert!(
        files.is_empty(),
        "no tombstones are admitted for a vanished store"
    );
    assert_eq!(
        queries::search(h.store.conn(), "ometeotl", 5)
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        queries::search(h.store.conn(), "xolotl", 5).unwrap().len(),
        1
    );
}

#[test]
fn live_database_delete_hint_keeps_membership() {
    let adapter = &FakeDbAgent;
    let mut h = harness();
    let (_, files) = meta_ingest_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();
    stream_backfill_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &files,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();

    let mut events = ScriptedEvents::default();
    events.push_changed("agent.db");
    let mut runner = LiveRunner::start(
        adapter,
        h.runtime.clone(),
        h.root.clone(),
        Box::new(events),
        &mut h.store,
        h.opts.clone(),
        LiveOptions {
            tick: Duration::ZERO,
            poll_interval: Duration::from_secs(3600),
            max_coalesced: 8,
        },
        &h.instrument,
    )
    .unwrap();
    std::fs::remove_file(&h.db).unwrap();
    runner.tick(&mut h.store, &h.instrument).unwrap();

    // The hint was processed but nothing was admitted: every member keeps
    // its last generation.
    assert_eq!(runner.report().admissions, 1);
    assert_eq!(
        queries::search(h.store.conn(), "ometeotl", 5)
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        queries::search(h.store.conn(), "xolotl", 5).unwrap().len(),
        1
    );
}

#[test]
fn repeated_hard_snapshot_generations_are_abandoned_without_staging_growth() {
    let adapter = &FakeDbAgent;
    let mut h = harness();
    let (_, files) = meta_ingest_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();
    stream_backfill_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &files,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();
    let connection = rusqlite::Connection::open(&h.db).unwrap();
    connection
        .execute("UPDATE messages SET role = 'broken' WHERE id = 2", [])
        .unwrap();
    drop(connection);

    let path = files
        .iter()
        .find(|file| file.native_session_id == "sess-a")
        .unwrap()
        .relative_path
        .clone();
    let before = queries::cursor_state(h.store.conn(), &h.runtime.id, &path)
        .unwrap()
        .unwrap();
    for expected_highest in [before.highest_generation + 1, before.highest_generation + 2] {
        let report = stream_backfill_into(
            adapter,
            &h.runtime,
            &h.root,
            &mut h.store,
            &files,
            &h.opts,
            &h.instrument,
            None,
        )
        .unwrap();
        assert_eq!(report.hard_errors, 1);
        assert_ram_only_reconciliation(&h.store);
        let cursor = queries::cursor_state(h.store.conn(), &h.runtime.id, &path)
            .unwrap()
            .unwrap();
        assert_eq!(cursor.active_generation, before.active_generation);
        assert_eq!(cursor.highest_generation, expected_highest);
        assert_eq!(
            queries::search(h.store.conn(), "first reply", 5)
                .unwrap()
                .len(),
            1
        );
    }
}

/// A private build — nothing of which is published yet — activates an unclean
/// first snapshot generation's parseable rows with the session held
/// Streaming, the dirty-first-generation rule a transcript already follows;
/// any other pass still abandons it.
#[test]
fn a_private_build_activates_an_unclean_snapshot_generation() {
    let adapter = &FakeDbAgent;
    for (private_build, active, rows) in [(false, 0, 0), (true, 1, 1)] {
        let mut h = harness();
        let connection = rusqlite::Connection::open(&h.db).unwrap();
        connection
            .execute("UPDATE messages SET role = 'broken' WHERE id = 2", [])
            .unwrap();
        drop(connection);
        let opts = IngestOptions {
            private_build,
            ..h.opts.clone()
        };
        let (_, files) = meta_ingest_into(
            adapter,
            &h.runtime,
            &h.root,
            &mut h.store,
            &opts,
            &h.instrument,
            None,
        )
        .unwrap();
        let report = stream_backfill_into(
            adapter,
            &h.runtime,
            &h.root,
            &mut h.store,
            &files,
            &opts,
            &h.instrument,
            None,
        )
        .unwrap();
        let label = format!("private build: {private_build}");
        assert_eq!(report.hard_errors, 1, "{label}");
        let path = &files
            .iter()
            .find(|file| file.native_session_id == "sess-a")
            .unwrap()
            .relative_path;
        let cursor = queries::cursor_state(h.store.conn(), &h.runtime.id, path)
            .unwrap()
            .unwrap();
        assert_eq!(
            (cursor.active_generation, cursor.highest_generation),
            (active, 1),
            "{label}"
        );
        assert_eq!(
            queries::search(h.store.conn(), "ometeotl", 5)
                .unwrap()
                .len(),
            rows,
            "{label}"
        );
        let state: String = h
            .store
            .conn()
            .query_row(
                "SELECT stream_state FROM session WHERE native_session_id = 'sess-a'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "streaming", "{label}");
    }
}

#[test]
fn rebuild_reproduces_the_database_projection_without_sqlite() {
    let adapter = &FakeDbAgent;
    let mut h = harness();
    let ledger_dir = h.root.parent().unwrap().join("ledger/fakedb");
    let mut ledger = Ledger::open(&ledger_dir).unwrap();

    let (_, files) = meta_ingest_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &h.opts,
        &h.instrument,
        Some(&mut ledger),
    )
    .unwrap();
    stream_backfill_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &files,
        &h.opts,
        &h.instrument,
        Some(&mut ledger),
    )
    .unwrap();
    let original: (i64, usize) = (
        h.store
            .conn()
            .query_row("SELECT COUNT(*) FROM message", [], |row| row.get(0))
            .unwrap(),
        queries::session_list(h.store.conn(), None, 100)
            .unwrap()
            .len(),
    );
    assert_eq!(original, (3, 2));

    // The database is gone; the ledger's serialized rows are all that's left.
    std::fs::remove_file(&h.db).unwrap();
    let mut rebuilt = Store::open_in_memory().unwrap();
    let report = rebuild_runtime(
        adapter,
        &h.runtime,
        &ledger_dir,
        &mut rebuilt,
        &h.instrument,
    )
    .unwrap();
    assert_eq!(report.raw_records, 3);
    assert_eq!(report.hard_errors, 0);
    let after: (i64, usize) = (
        rebuilt
            .conn()
            .query_row("SELECT COUNT(*) FROM message", [], |row| row.get(0))
            .unwrap(),
        queries::session_list(rebuilt.conn(), None, 100)
            .unwrap()
            .len(),
    );
    assert_eq!(after, original);
    assert_eq!(
        queries::search(rebuilt.conn(), "ometeotl", 5)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn shm_touches_are_never_hints_and_wal_touches_are() {
    let adapter = &FakeDbAgent;
    let mut h = harness();
    let (_, files) = meta_ingest_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();

    // The daemon's own snapshot open writes `-shm`; treating that as a hint
    // fed the watcher the daemon's footsteps and starved the cold lanes.
    let shm = rosetta_pipeline::map_hint(adapter, &files, "agent.db-shm");
    assert!(shm.nominated.is_empty(), "-shm nominates nothing");
    assert!(!shm.needs_admission, "-shm admits nothing");

    // `-wal` carries committed content: it aliases to the database and
    // nominates every virtual source the db backs.
    let wal = rosetta_pipeline::map_hint(adapter, &files, "agent.db-wal");
    assert_eq!(wal.nominated.len(), files.len());
    assert!(wal.needs_admission, "content movement re-checks membership");
}

#[test]
fn quiet_database_polls_neither_admit_nor_reopen_the_source() {
    let adapter = &FakeDbAgent;
    let mut h = harness();
    let live = LiveOptions {
        tick: std::time::Duration::ZERO,
        poll_interval: std::time::Duration::ZERO,
        max_coalesced: 16,
    };
    let mut runner = LiveRunner::start(
        adapter,
        h.runtime.clone(),
        h.root.clone(),
        Box::new(rosetta_capture::ScriptedEvents::default()),
        &mut h.store,
        h.opts.clone(),
        live,
        &h.instrument,
    )
    .unwrap();

    // First tick backfills the database (construction meta named it). From
    // then on the corpus is frozen: polls must neither re-run bounded meta
    // (presence is not evidence) nor even OPEN the database — the stamp
    // gate stats it and stops, so the daemon generates no filesystem
    // events for the watcher to feed back.
    runner.tick(&mut h.store, &h.instrument).unwrap();
    let baseline = h.instrument.snapshot();
    for _ in 0..3 {
        runner.tick(&mut h.store, &h.instrument).unwrap();
    }
    let quiet = h.instrument.snapshot().delta_since(&baseline);
    assert_eq!(
        quiet.get(Metric::BytesRead),
        0,
        "a stamp-unchanged database is never copied or opened"
    );
    assert_eq!(
        runner.report().admissions,
        0,
        "presence is not evidence: known membership seeds silently"
    );

    // Content actually moves: the poll notices the stamp drift, re-checks
    // membership once, and the new row lands.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let conn = rusqlite::Connection::open(&h.db).unwrap();
    conn.execute_batch("INSERT INTO messages VALUES (4, 'sess-b', 'agent', 'xolotl beta reply');")
        .unwrap();
    drop(conn);
    runner.tick(&mut h.store, &h.instrument).unwrap();
    runner.tick(&mut h.store, &h.instrument).unwrap();
    assert_eq!(
        runner.report().admissions,
        1,
        "movement admits exactly once"
    );
    assert_eq!(
        queries::search(h.store.conn(), "\"beta reply\"", 5)
            .unwrap()
            .len(),
        1,
        "the moved database's new row is ingested"
    );
}

/// A database whose files cannot be read fails neither phase, keeps what the
/// store holds of its members, and is read again once it can be. SQLite only
/// says that it could not open the file; the file is asked why. The directory
/// in its place refuses every read, for root as well.
#[cfg(unix)]
#[test]
fn an_unreadable_database_keeps_its_members() {
    let mut h = harness();
    let (_, files) = meta_ingest_into(
        &FakeDbAgent,
        &h.runtime,
        &h.root,
        &mut h.store,
        &h.opts,
        &h.instrument,
        None,
    )
    .unwrap();
    let stream = |h: &mut Harness| {
        stream_backfill_into(
            &FakeDbAgent,
            &h.runtime,
            &h.root,
            &mut h.store,
            &files,
            &h.opts,
            &h.instrument,
            None,
        )
        .unwrap()
    };
    stream(&mut h);
    rusqlite::Connection::open(&h.db)
        .unwrap()
        .execute_batch("INSERT INTO messages VALUES (4, 'sess-b', 'agent', 'xolotl beta reply');")
        .unwrap();
    let aside = h.db.with_extension("aside");
    std::fs::rename(&h.db, &aside).unwrap();
    std::fs::create_dir(&h.db).unwrap();
    let report = stream(&mut h);
    assert_eq!((report.files_unreadable, report.files_missing), (2, 0));
    assert_eq!(report.unreadable.len(), 1, "one file, two members");
    let said = report.unreadable[0].to_string();
    assert!(
        said.contains("agent.db") && said.contains("Is a directory"),
        "{said}"
    );
    let found = |h: &Harness, word: &str| queries::search(h.store.conn(), word, 5).unwrap().len();
    assert_eq!((found(&h, "ometeotl"), found(&h, "xolotl")), (2, 1));

    std::fs::remove_dir(&h.db).unwrap();
    std::fs::rename(&aside, &h.db).unwrap();
    assert_eq!(stream(&mut h).files_unreadable, 0);
    assert_eq!(found(&h, "xolotl"), 2);
}
