//! A pass that opens only chosen sessions, over an agent that keeps its
//! sessions in databases: the shared database is read in place by statements
//! bound to the chosen sessions, never copied; a database of a session's own
//! is read only for its own session; a folder named for a session is opened
//! only once a database confirmed it.
//!
//! The agent here is written in the test. Its sessions are rows of one
//! shared database, `agent.db` (each with a parent, a root and a working
//! folder), with their messages beside them; a session may also keep a
//! database of its own, `own/<id>.db`, and a notes transcript in a folder
//! named for it, `notes/<id>/log.jsonl`, which is read only once a database
//! confirmed the id. Its statements read through indexes alone, so a full
//! scan counted by the reader is one the take-in made.
//!
//! "Never opened" is held by file modes: a file the pass must not open is
//! mode 000 for the length of the pass, so any open of it fails the pass.
//! Then the real adapters of two agents that keep their sessions in a
//! database are read the same way.
#![cfg(unix)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use rosetta_adapter_support::{
    AgentAdapter, BoundPlan, FileStat, GroundTruthDoc, LineOutcome, NamedPath, NormalizeCtx,
    ProjectTakeIn, SkimResult, SnapshotPlan, SnapshotQuery, StreamDriver,
};
use rosetta_capture::{Ledger, LedgerEntry, scan_ledger};
use rosetta_core::rows::{MessageKind, MessageRow, ProjectRow, RuntimeRow, SessionRow};
use rosetta_core::{IngestOp, ids};
use rosetta_pipeline::{
    CwdExclusions, EffectiveSelection, FilterSet, IngestOptions, Instrument, LedgerMetadata,
    MetaReport, Metric, PipeCheckpoint, PipelineError, Selections, SessionFile, SourceFilters,
    meta_ingest_into, stream_backfill_into,
};
use rosetta_store::{Store, queries};
use serde_json::Value;

const KIND: &str = "keeper";
const DATA_ROOT: &str = "~/.keeper";

/// The shared database's sessions, read by index: a root's row names no
/// root, a descendant's names its parent and its root.
const SESSIONS: &str = "SELECT id AS native_session_id, parent AS parent_native_session_id,
       root AS root_native_session_id, cwd, title FROM sessions";

fn layout() -> &'static GroundTruthDoc {
    static LAYOUT: OnceLock<GroundTruthDoc> = OnceLock::new();
    LAYOUT.get_or_init(|| {
        GroundTruthDoc::parse(
            r#"{"agent":"keeper","data_root":"~/.keeper","streams":[
                {"id":"db","glob":"agent.db*","file_format":"sqlite",
                 "discipline":"database","evidence":"fixture"},
                {"id":"own","glob":"own/*.db*","file_format":"sqlite",
                 "discipline":"database","evidence":"fixture"},
                {"id":"notes","glob":"notes/*/log.jsonl","file_format":"jsonl",
                 "discipline":"append_only","evidence":"fixture"}]}"#,
        )
        .unwrap()
    })
}

fn messages_query() -> SnapshotQuery {
    SnapshotQuery {
        name: "messages".into(),
        sql: "SELECT id, body FROM messages WHERE session = ?1 ORDER BY id".into(),
    }
}

/// The agent that keeps its sessions in databases.
struct Keeper;

impl AgentAdapter for Keeper {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn layout(&self) -> &GroundTruthDoc {
        layout()
    }

    fn stream_driver(&self, stream_id: &str) -> Option<StreamDriver> {
        match stream_id {
            "db" | "own" => Some(StreamDriver::SqliteSnapshot),
            "notes" => Some(StreamDriver::JsonLines),
            _ => None,
        }
    }

    fn normalizer_version(&self) -> u32 {
        1
    }

    fn snapshot_plan(&self, stream_id: &str) -> Option<SnapshotPlan> {
        let sessions_sql = match stream_id {
            "db" => format!("{SESSIONS} ORDER BY id"),
            "own" => "SELECT id AS native_session_id, cwd, title FROM meta ORDER BY id".into(),
            _ => return None,
        };
        Some(SnapshotPlan {
            sessions_sql,
            record_queries: vec![messages_query()],
        })
    }

    fn bound_plan(&self, stream_id: &str, _tables: &BTreeSet<String>) -> Option<BoundPlan> {
        (stream_id == "db").then(|| BoundPlan {
            sessions_sql: format!(
                "{SESSIONS} WHERE id IN (SELECT value FROM json_each(?1)) ORDER BY id"
            ),
            children_sql: Some(
                "SELECT id AS native_session_id FROM sessions
                 WHERE parent IN (SELECT value FROM json_each(?1))"
                    .into(),
            ),
            folders_sql: Some(
                "SELECT id AS native_session_id, cwd FROM sessions ORDER BY id".into(),
            ),
        })
    }

    fn database_owner(&self, stream_id: &str, relative_path: &str) -> Option<String> {
        let name = relative_path.strip_prefix("own/")?.strip_suffix(".db")?;
        (stream_id == "own" && !name.contains('/')).then(|| name.to_owned())
    }

    fn named_path(&self, relative_path: &str) -> Option<NamedPath> {
        let id = relative_path
            .strip_prefix("notes/")?
            .strip_suffix("/log.jsonl")?;
        Some(NamedPath {
            owner: id.to_owned(),
            session: Some(id.to_owned()),
            confirm: true,
        })
    }

    fn project_take_in(&self) -> ProjectTakeIn {
        ProjectTakeIn::Columns
    }

    fn skim(&self, _stream_id: &str, _stat: &FileStat, head: &[u8], _tail: &[u8]) -> SkimResult {
        let first = head.split(|byte| *byte == b'\n').next().unwrap_or_default();
        let Ok(record) = serde_json::from_slice::<Value>(first) else {
            return SkimResult::default();
        };
        SkimResult {
            session_id: record["session"].as_str().map(str::to_owned),
            started_at: Some(1_000),
            updated_at: Some(2_000),
            ..SkimResult::default()
        }
    }

    fn ingest_line(&self, ctx: &mut NormalizeCtx, _stream_id: &str, line: &[u8]) -> LineOutcome {
        let Ok(record) = serde_json::from_slice::<Value>(line) else {
            return LineOutcome::parsed(Vec::new());
        };
        let (native, body) = if record["query"] == "messages" {
            (
                format!("row-{}", record["row"]["id"]),
                record["row"]["body"].as_str(),
            )
        } else if record["type"] == "note" {
            (format!("note-{}", record["n"]), record["body"].as_str())
        } else {
            return LineOutcome::parsed(Vec::new());
        };
        LineOutcome::parsed(IngestOp::project_message(MessageRow {
            timeline_id: ids::timeline_id(&ctx.session_id, &native),
            session_id: ctx.session_id.clone(),
            ordinal: ctx.take_ordinal(),
            kind: MessageKind::User,
            subtype: None,
            uuid: Some(native),
            parent_uuid: None,
            ts: None,
            model: None,
            effort: None,
            content: body.map(str::to_owned),
            tool: None,
            attachments: Vec::new(),
            citations: Vec::new(),
            group: None,
            response: None,
            block_index: None,
            branch_tool_id: None,
            usage: None,
            agent_version: None,
            src_cursor: ctx.src_cursor,
            src_offset: ctx.src_offset,
        }))
    }
}

/// One session of the shared database: id, parent, root, folder, its body.
type Row<'a> = (&'a str, Option<&'a str>, Option<&'a str>, &'a str, &'a str);

/// One data root, written by the test.
struct World {
    _home: tempfile::TempDir,
    root: PathBuf,
    runtime: RuntimeRow,
}

impl World {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".keeper");
        std::fs::create_dir_all(root.join("own")).unwrap();
        Self {
            _home: home,
            root,
            runtime: RuntimeRow {
                id: ids::runtime_id(KIND, DATA_ROOT),
                kind: KIND.into(),
                data_root: DATA_ROOT.into(),
                enabled: true,
                account: None,
                config: None,
                skills: None,
                versions_seen: None,
                discovered_at: 0,
                label: None,
                provenance: Default::default(),
            },
        }
    }

    fn id(&self, native: &str) -> String {
        ids::session_id(&self.runtime.id, native)
    }

    /// The shared database, its sessions with a message each.
    fn shared(&self, rows: &[Row<'_>]) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open(self.root.join("agent.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, parent TEXT, root TEXT, cwd TEXT,
                                    title TEXT);
             CREATE INDEX sessions_parent ON sessions (parent);
             CREATE TABLE messages (id INTEGER PRIMARY KEY, session TEXT, body TEXT);
             CREATE INDEX messages_session ON messages (session);",
        )
        .unwrap();
        for (id, parent, root, cwd, body) in rows {
            conn.execute(
                "INSERT INTO sessions VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![id, parent, root, cwd, format!("title {id}")],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages (session, body) VALUES (?1, ?2)",
                rusqlite::params![id, body],
            )
            .unwrap();
        }
        conn
    }

    /// A database of `owner`'s own that lists `listed`, with one message.
    fn owned(&self, owner: &str, listed: &[&str], body: &str) -> String {
        let relative = format!("own/{owner}.db");
        let conn = rusqlite::Connection::open(self.root.join(&relative)).unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (id TEXT PRIMARY KEY, cwd TEXT, title TEXT);
             CREATE TABLE messages (id INTEGER PRIMARY KEY, session TEXT, body TEXT);
             CREATE INDEX messages_session ON messages (session);",
        )
        .unwrap();
        for id in listed {
            conn.execute(
                "INSERT INTO meta VALUES (?1, '/w/own', ?2)",
                rusqlite::params![id, format!("own {id}")],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO messages (session, body) VALUES (?1, ?2)",
            rusqlite::params![owner, body],
        )
        .unwrap();
        relative
    }

    /// A notes transcript in the folder named for `id`.
    fn notes(&self, id: &str, body: &str) -> String {
        let relative = format!("notes/{id}/log.jsonl");
        let path = self.root.join(&relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            format!(
                "{}\n{}\n",
                serde_json::json!({"type": "meta", "session": id}),
                serde_json::json!({"type": "note", "n": 1, "body": body})
            ),
        )
        .unwrap();
        relative
    }

    fn options(&self, selection: EffectiveSelection) -> IngestOptions {
        selected(&self.runtime, selection)
    }
}

fn plain() -> IngestOptions {
    IngestOptions {
        audit_files_per_run: 0,
        ..IngestOptions::default()
    }
}

fn selected(runtime: &RuntimeRow, selection: EffectiveSelection) -> IngestOptions {
    IngestOptions {
        selections: Some(Arc::new(
            [(runtime.id.clone(), Arc::new(selection))]
                .into_iter()
                .collect::<Selections>(),
        )),
        ..plain()
    }
}

fn filter(projects: &[&str], sessions: &[&str]) -> FilterSet {
    FilterSet {
        projects: CwdExclusions::new(projects.iter().map(|path| (*path).to_owned())).unwrap(),
        sessions: sessions.iter().map(|id| (*id).to_owned()).collect(),
    }
}

fn source(include: Option<FilterSet>, exclude: FilterSet) -> EffectiveSelection {
    EffectiveSelection {
        own: SourceFilters { include, exclude },
        shadowed_by: Vec::new(),
        root_read_whole: false,
    }
}

fn taking_in(projects: &[&str], sessions: &[&str]) -> EffectiveSelection {
    source(Some(filter(projects, sessions)), FilterSet::default())
}

/// One projection and one ledger reading a root.
struct Run {
    _dir: tempfile::TempDir,
    ledger_dir: PathBuf,
    ledger: Ledger,
    store: Store,
    instrument: Instrument,
}

impl Run {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ledger_dir = dir.path().join("ledger");
        Self {
            ledger: Ledger::open(&ledger_dir).unwrap(),
            _dir: dir,
            ledger_dir,
            store: Store::open_in_memory().unwrap(),
            instrument: Instrument::new(),
        }
    }

    /// The metadata phase, then every source it rostered read to its end.
    fn ingest(
        &mut self,
        adapter: &dyn AgentAdapter,
        runtime: &RuntimeRow,
        root: &Path,
        opts: &IngestOptions,
    ) -> Result<(MetaReport, Vec<SessionFile>), PipelineError> {
        let (report, files) = meta_ingest_into(
            adapter,
            runtime,
            root,
            &mut self.store,
            opts,
            &self.instrument,
            Some(&mut self.ledger),
        )?;
        let streamed = stream_backfill_into(
            adapter,
            runtime,
            root,
            &mut self.store,
            &files,
            opts,
            &self.instrument,
            Some(&mut self.ledger),
        )?;
        assert_eq!(streamed.hard_errors, 0);
        self.ledger.flush()?;
        Ok((report, files))
    }

    fn keeper(
        &mut self,
        world: &World,
        opts: &IngestOptions,
    ) -> Result<(MetaReport, Vec<SessionFile>), PipelineError> {
        self.ingest(&Keeper, &world.runtime, &world.root, opts)
    }

    fn natives(&self) -> Vec<String> {
        let mut natives: Vec<_> = queries::all_sessions(self.store.conn())
            .unwrap()
            .into_iter()
            .map(|row| row.native_session_id)
            .collect();
        natives.sort();
        natives
    }

    fn message_ids(&self, session_id: &str) -> Vec<String> {
        self.store
            .conn()
            .prepare("SELECT timeline_id FROM message WHERE session_id = ?1 ORDER BY ordinal")
            .unwrap()
            .query_map([session_id], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// Everything the ledger holds, rendered.
    fn ledger_text(&self) -> String {
        scan_ledger(&self.ledger_dir)
            .unwrap()
            .entries
            .into_iter()
            .map(|entry| match entry {
                LedgerEntry::Raw {
                    source, payload, ..
                } => format!(
                    "raw {} {}",
                    source.relative_path,
                    String::from_utf8_lossy(&payload)
                ),
                LedgerEntry::Meta { payload, .. } => format!("meta {payload}"),
                other => format!("{other:?}"),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The native id of every session a journaled metadata batch names.
    fn journaled(&self) -> BTreeSet<String> {
        let mut natives = BTreeSet::new();
        for entry in scan_ledger(&self.ledger_dir).unwrap().entries {
            if let LedgerEntry::Meta { payload, .. } = entry {
                for op in LedgerMetadata::decode(&payload).unwrap().ops {
                    if let IngestOp::SessionMeta(row) = op {
                        natives.insert(row.native_session_id);
                    }
                }
            }
        }
        natives
    }

    fn metric(&self, metric: Metric) -> u64 {
        self.instrument.snapshot().get(metric)
    }

    /// The ids a whole read and a selected read must agree on for one
    /// session: its row (its parent, root and project among it), its
    /// project's row, and its messages'.
    fn identity(&self, session_id: &str) -> (SessionRow, Option<ProjectRow>, Vec<String>) {
        let conn = self.store.conn();
        let row = queries::session(conn, session_id)
            .unwrap()
            .unwrap_or_else(|| panic!("{session_id} is held"));
        let project = queries::all_projects(conn)
            .unwrap()
            .into_iter()
            .find(|project| Some(&project.id) == row.project_id.as_ref());
        (row, project, self.message_ids(session_id))
    }

    /// The content revision the stream pass recorded for one source.
    fn revision(&self, runtime: &RuntimeRow, relative_path: &str) -> Option<String> {
        let cursor = queries::cursor_state(self.store.conn(), &runtime.id, relative_path)
            .unwrap()
            .unwrap_or_else(|| panic!("{relative_path} has a cursor"));
        PipeCheckpoint::decode(&cursor.checkpoint)
            .unwrap()
            .snapshot_revision
    }
}

/// Files made unreadable for as long as this lives. Any open of one fails.
struct Locked {
    paths: Vec<PathBuf>,
    /// Whether mode 000 keeps this user out. A superuser opens such files,
    /// and then the contrast proves nothing.
    enforced: bool,
}

impl Locked {
    fn new(root: &Path, relative: &[&str]) -> Self {
        let paths: Vec<PathBuf> = relative.iter().map(|path| root.join(path)).collect();
        for path in &paths {
            set_mode(path, 0o000);
        }
        let enforced = paths
            .first()
            .is_none_or(|path| std::fs::File::open(path).is_err());
        Self { paths, enforced }
    }

    /// The control of every "never opened" proof: a pass with no selection
    /// reads the whole root, and so fails on the first locked file.
    fn hold_against_a_whole_read(&self, world: &World) {
        if self.enforced {
            assert!(
                Run::new().keeper(world, &plain()).is_err(),
                "a whole read opens the locked files"
            );
        }
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        for path in &self.paths {
            set_mode(path, 0o644);
        }
    }
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn natives(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

#[test]
fn one_of_two_sessions_is_read_in_place_alone_and_keeps_a_whole_reads_ids() {
    let world = World::new();
    drop(world.shared(&[
        ("a", None, None, "/w/a", "alpha body"),
        ("b", None, None, "/w/b", "beta body"),
    ]));
    world.notes("a", "alpha notes");
    let b_notes = world.notes("b", "beta notes");
    let b_own = world.owned("b", &["b"], "beta own");
    let locked = Locked::new(&world.root, &[&b_notes, &b_own]);
    locked.hold_against_a_whole_read(&world);

    let mut picked = Run::new();
    let (report, _) = picked
        .keeper(&world, &world.options(taking_in(&[], &["a"])))
        .unwrap();
    drop(locked);

    // No copy was made, and no statement stepped through a table.
    assert_eq!(picked.metric(Metric::SqliteCopies), 0);
    assert!(picked.metric(Metric::SqliteInPlaceReads) > 0);
    assert_eq!(picked.metric(Metric::SqliteFullscanSteps), 0);
    assert_eq!((report.files_mismatched, report.sessions_not_found), (0, 0));
    assert!(report.selection_notes(KIND).is_empty());

    // The store and the ledger hold nothing of the other session.
    assert_eq!(picked.natives(), natives(&["a"]));
    assert_eq!(picked.journaled(), BTreeSet::from(["a".to_owned()]));
    let text = picked.ledger_text();
    assert!(text.contains("alpha body") && text.contains("alpha notes"));
    assert!(!text.contains("beta"), "{text}");
    assert!(
        queries::cursor_state(picked.store.conn(), &world.runtime.id, "agent.db#b")
            .unwrap()
            .is_none()
    );

    // A whole read copies, as it always has, and gives the same ids and the
    // same content revision.
    let mut whole = Run::new();
    whole.keeper(&world, &plain()).unwrap();
    assert!(whole.metric(Metric::SqliteCopies) > 0);
    assert_eq!(whole.metric(Metric::SqliteInPlaceReads), 0);
    assert_eq!(whole.natives(), natives(&["a", "b"]));
    let id = world.id("a");
    let taken = picked.identity(&id);
    assert_eq!(taken, whole.identity(&id));
    assert_eq!(taken.2.len(), 2, "a row's message and a note");
    assert_eq!(
        picked.revision(&world.runtime, "agent.db#a"),
        whole.revision(&world.runtime, "agent.db#a")
    );
}

#[test]
fn an_empty_take_in_opens_no_database() {
    let world = World::new();
    drop(world.shared(&[("a", None, None, "/w/a", "alpha body")]));
    let a_own = world.owned("a", &["a"], "alpha own");
    let a_notes = world.notes("a", "alpha notes");
    let locked = Locked::new(&world.root, &["agent.db", &a_own, &a_notes]);
    locked.hold_against_a_whole_read(&world);

    let mut run = Run::new();
    let (report, files) = run
        .keeper(
            &world,
            &world.options(source(Some(FilterSet::default()), FilterSet::default())),
        )
        .unwrap();
    drop(locked);

    assert!(files.is_empty());
    assert_eq!((report.files_matched, report.files_skimmed), (0, 0));
    assert!(run.natives().is_empty());
    assert_eq!(run.metric(Metric::SqliteInPlaceReads), 0);
    assert_eq!(run.metric(Metric::SqliteCopies), 0);
    for sidecar in ["agent.db-shm", "agent.db-wal", "own/a.db-shm"] {
        assert!(!world.root.join(sidecar).exists(), "{sidecar}");
    }
}

#[test]
fn a_project_is_taken_in_by_the_folder_column_on_component_boundaries() {
    let world = World::new();
    drop(world.shared(&[
        ("a", None, None, "/w/app", "app body"),
        ("ac", Some("a"), Some("a"), "/w/elsewhere", "app child body"),
        ("sub", None, None, "/w/app/sub", "sub body"),
        ("sib", None, None, "/w/app-b", "sibling body"),
        ("secret", None, None, "/w/app/secret", "secret body"),
        (
            "sc",
            Some("secret"),
            Some("secret"),
            "/w/app",
            "secret child body",
        ),
        ("far", None, None, "/w/far", "far body"),
        ("fc", Some("far"), Some("far"), "/w/app", "far child body"),
        (
            "as",
            Some("a"),
            Some("a"),
            "/w/app/secret/deep",
            "app secret body",
        ),
    ]));
    let locked: Vec<String> = ["sib", "secret", "sc", "far", "fc", "as"]
        .iter()
        .map(|id| world.notes(id, "locked notes"))
        .collect();
    let locked = Locked::new(
        &world.root,
        &locked.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    locked.hold_against_a_whole_read(&world);

    let mut run = Run::new();
    let opts = world.options(source(
        Some(filter(&["/w/app"], &[])),
        filter(&["/w/app/secret"], &[]),
    ));
    let (report, _) = run.keeper(&world, &opts).unwrap();
    drop(locked);

    // The folder's roots and their trees. Never a sibling folder that shares
    // a prefix; never a session under a left-out folder, nor a child of one,
    // nor a taken-in root's child that worked under one; never a child under
    // the folder whose root worked elsewhere.
    assert_eq!(run.natives(), natives(&["a", "ac", "sub"]));
    assert!(!report.project_clause_skipped);
    assert_eq!(report.sessions_not_found, 0);
    let text = run.ledger_text();
    assert!(
        !text.contains("sibling") && !text.contains("secret"),
        "{text}"
    );
    assert!(!text.contains("far"), "{text}");
    // Only the folder statement steps through a table.
    assert!(run.metric(Metric::SqliteFullscanSteps) > 0);
    assert_eq!(run.metric(Metric::SqliteCopies), 0);
}

#[test]
fn a_project_clause_no_database_can_apply_is_said_and_sessions_are_still_read() {
    let world = World::new();
    world.owned("x", &["x"], "x own body");
    let y_own = world.owned("y", &["y"], "y own body");
    let locked = Locked::new(&world.root, &[&y_own]);

    // No shared database is there to ask for folders: the clause is not
    // applied, and the pass says so. The named session is read all the same.
    let mut run = Run::new();
    let (report, _) = run
        .keeper(&world, &world.options(taking_in(&["/w/own"], &["x"])))
        .unwrap();
    drop(locked);

    assert!(report.project_clause_skipped);
    assert_eq!(
        report.selection_notes(KIND),
        [
            "keeper: folders are not named by this agent; a take-in by project applies only \
          while its whole folder is read; sessions only"
        ]
    );
    assert_eq!(run.natives(), natives(&["x"]));
    assert!(!run.ledger_text().contains("y own body"));
}

#[test]
fn a_child_comes_with_its_root_and_keeps_the_whole_reads_parent_and_root() {
    let world = World::new();
    drop(world.shared(&[
        ("r", None, None, "/w/r", "root body"),
        ("c", Some("r"), Some("r"), "/w/r", "child body"),
        ("g", Some("c"), Some("r"), "/w/r", "grandchild body"),
        ("o", None, None, "/w/o", "other body"),
    ]));
    for id in ["r", "c", "g"] {
        world.notes(id, &format!("{id} notes"));
    }
    let o_notes = world.notes("o", "other notes");
    let locked = Locked::new(&world.root, &[&o_notes]);

    let mut run = Run::new();
    run.keeper(&world, &world.options(taking_in(&[], &["r"])))
        .unwrap();
    drop(locked);
    assert_eq!(run.natives(), natives(&["c", "g", "r"]));
    assert_eq!(run.metric(Metric::SqliteFullscanSteps), 0);

    let mut whole = Run::new();
    whole.keeper(&world, &plain()).unwrap();
    for native in ["r", "c", "g"] {
        let id = world.id(native);
        let taken = run.identity(&id);
        assert_eq!(taken, whole.identity(&id), "{native}");
        assert_eq!(
            taken.2.len(),
            2,
            "{native}: its row's message and its notes"
        );
    }
    let grandchild = run.identity(&world.id("g")).0;
    assert_eq!(grandchild.parent_session_id, Some(world.id("c")));
    assert_eq!(grandchild.root_session_id, world.id("r"));
}

#[test]
fn a_child_named_alone_opens_nothing_of_its_tree() {
    let world = World::new();
    drop(world.shared(&[
        ("r", None, None, "/w/r", "root body"),
        ("c", Some("r"), Some("r"), "/w/r", "child body"),
        ("g", Some("c"), Some("r"), "/w/r", "grandchild body"),
    ]));
    // The folder named for each, and the child's own database.
    let mut closed: Vec<String> = ["r", "c", "g"]
        .iter()
        .map(|id| world.notes(id, "tree notes"))
        .collect();
    closed.push(world.owned("c", &["c"], "child own body"));
    let locked = Locked::new(
        &world.root,
        &closed.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    locked.hold_against_a_whole_read(&world);

    let mut run = Run::new();
    let (report, _) = run
        .keeper(&world, &world.options(taking_in(&[], &["c"])))
        .unwrap();
    drop(locked);

    // Its root is not taken in: the database confirms none of the tree,
    // neither its folder nor its own database is opened, nothing of it is
    // kept, and it is counted as not found. Its row is not read as a member
    // either, so nothing of it was there to withhold.
    assert!(run.natives().is_empty());
    assert!(run.journaled().is_empty());
    assert_eq!(report.sessions_not_found, 1);
    assert!(report.excluded_sessions.is_empty(), "{report:?}");
    let text = run.ledger_text();
    assert!(!text.contains("body") && !text.contains("notes"), "{text}");

    // Named with its root, the same child is read: its row, its folder and
    // its own database.
    let mut both = Run::new();
    let (report, _) = both
        .keeper(&world, &world.options(taking_in(&[], &["c", "r"])))
        .unwrap();
    assert_eq!(both.natives(), natives(&["c", "g", "r"]));
    assert_eq!(report.sessions_not_found, 0);
    let text = both.ledger_text();
    assert!(text.contains("child own body") && text.contains("tree notes"));
}

#[test]
fn a_named_session_under_a_left_out_folder_is_not_read_though_its_root_is() {
    let world = World::new();
    drop(world.shared(&[
        ("r", None, None, "/w/app", "root body"),
        (
            "c",
            Some("r"),
            Some("r"),
            "/w/app/secret",
            "secret child body",
        ),
        ("k", Some("r"), Some("r"), "/w/app", "kept child body"),
    ]));
    let c_notes = world.notes("c", "secret notes");
    let c_own = world.owned("c", &["c"], "secret own body");
    let locked = Locked::new(&world.root, &[&c_notes, &c_own]);
    locked.hold_against_a_whole_read(&world);

    let mut run = Run::new();
    let opts = world.options(source(
        Some(filter(&["/w/app"], &["r", "c"])),
        filter(&["/w/app/secret"], &[]),
    ));
    let (report, files) = run.keeper(&world, &opts).unwrap();
    drop(locked);

    // Named, and its root taken in, but its own folder is left out: the
    // database opens none of it, so no member of it is read or rostered, and
    // the pass reads exactly what the database said it opens.
    assert_eq!(run.natives(), natives(&["k", "r"]));
    assert!(
        files.iter().all(|file| file.relative_path != "agent.db#c"),
        "{files:?}"
    );
    assert!(!report.project_clause_skipped);
    // It is counted as left out by its folder, never as not found.
    assert_eq!(report.sessions_not_found, 0);
    assert!(
        report.excluded_sessions.contains(&world.id("c")),
        "{report:?}"
    );
    let text = run.ledger_text();
    assert!(!text.contains("secret"), "{text}");
    assert!(text.contains("kept child body"), "{text}");
}

#[test]
fn a_named_session_whose_folder_is_left_out_is_never_opened_with_no_project_taken_in() {
    let world = World::new();
    drop(world.shared(&[
        ("a", None, None, "/w/secret/x", "secret body"),
        ("b", None, None, "/w/b", "beta body"),
        (
            "d",
            Some("b"),
            Some("b"),
            "/w/secret/d",
            "secret child body",
        ),
    ]));
    let a_own = world.owned("a", &["a"], "secret own body");
    let a_notes = world.notes("a", "secret notes");
    // A child of the other chosen session, recorded under the left-out
    // folder: found down the parent column, it is left out by its own row.
    let d_own = world.owned("d", &["d"], "secret child own body");
    let d_notes = world.notes("d", "secret child notes");
    let locked = Locked::new(&world.root, &[&a_own, &a_notes, &d_own, &d_notes]);
    locked.hold_against_a_whole_read(&world);

    let mut run = Run::new();
    let opts = world.options(source(
        Some(filter(&[], &["a", "b"])),
        filter(&["/w/secret"], &[]),
    ));
    let (report, files) = run.keeper(&world, &opts).unwrap();
    drop(locked);

    // Its row gives its folder, which the source leaves out: neither its own
    // database nor the folder named for it is opened, and no member of it is
    // read. It is counted as left out, never as not found.
    let rostered: Vec<&str> = files
        .iter()
        .map(|file| file.relative_path.as_str())
        .collect();
    assert_eq!(rostered, ["agent.db#b"]);
    assert_eq!(run.natives(), natives(&["b"]));
    assert_eq!(report.sessions_not_found, 0);
    assert!(
        report.excluded_sessions.contains(&world.id("a")),
        "{report:?}"
    );
    assert!(!run.ledger_text().contains("secret"));
}

#[test]
fn a_database_of_a_sessions_own_is_read_whole_and_confirms_its_folder() {
    let world = World::new();
    drop(world.shared(&[("a", None, None, "/w/a", "alpha body")]));
    world.owned("x", &["x"], "x own body");
    world.notes("x", "x notes");
    let y_own = world.owned("y", &["y"], "y own body");
    let y_notes = world.notes("y", "y notes");
    let locked = Locked::new(&world.root, &[&y_own, &y_notes]);
    locked.hold_against_a_whole_read(&world);

    let mut run = Run::new();
    let (report, _) = run
        .keeper(&world, &world.options(taking_in(&[], &["x"])))
        .unwrap();
    drop(locked);

    assert_eq!(run.natives(), natives(&["x"]));
    assert_eq!((report.files_mismatched, report.sessions_not_found), (0, 0));
    let text = run.ledger_text();
    assert!(
        text.contains("x own body") && text.contains("x notes"),
        "{text}"
    );
    assert!(
        !text.contains("alpha") && !text.contains("y own body"),
        "{text}"
    );
    assert_eq!(run.metric(Metric::SqliteCopies), 0);
    assert_eq!(run.message_ids(&world.id("x")).len(), 2);
}

#[test]
fn a_database_of_a_sessions_own_that_lists_another_is_refused_and_said() {
    let world = World::new();
    world.owned("x", &["x", "z"], "x own body");
    let x_notes = world.notes("x", "x notes");
    let locked = Locked::new(&world.root, &[&x_notes]);

    let mut run = Run::new();
    let (report, _) = run
        .keeper(&world, &world.options(taking_in(&[], &["x"])))
        .unwrap();
    drop(locked);

    // Read by its name, refused for what it holds: its folder is not opened,
    // nothing of it is kept, and the pass says so.
    assert!(run.natives().is_empty());
    assert_eq!(report.files_mismatched, 1);
    assert_eq!(
        report.selection_notes(KIND),
        ["keeper: 1 files picked by name did not match their content; not read"]
    );
    assert!(!run.ledger_text().contains("x own body"));
}

#[test]
fn a_refused_database_of_a_sessions_own_is_refused_by_its_members_own_key() {
    let world = World::new();
    // The shared database opens `x`, so the databases' answer holds it.
    drop(world.shared(&[("x", None, None, "/w/x", "x shared body")]));
    world.owned("x", &["x", "z"], "x own body");
    world.notes("x", "x notes");

    let mut run = Run::new();
    let (report, files) = run
        .keeper(&world, &world.options(taking_in(&[], &["x"])))
        .unwrap();

    // Its own database is refused and said. Its row in the shared database
    // and the folder that row confirmed are read all the same.
    assert_eq!(report.files_mismatched, 1);
    let rostered: BTreeSet<&str> = files
        .iter()
        .map(|file| file.relative_path.as_str())
        .collect();
    assert_eq!(
        rostered,
        BTreeSet::from(["agent.db#x", "notes/x/log.jsonl"])
    );
    assert_eq!(run.natives(), natives(&["x"]));
    assert!(!run.ledger_text().contains("x own body"));

    // The refused member is not one the pass considered, by the key it
    // would be rostered by, though the pass keeps its database and opens
    // its session. Every path the pass rostered is.
    assert!(!report.considered(&Keeper, "own/x.db#x"));
    for path in rostered {
        assert!(report.considered(&Keeper, path), "{path}");
    }
}

#[test]
fn a_recheck_that_refuses_a_database_of_a_sessions_own_asks_for_a_full_admission() {
    let world = World::new();
    drop(world.shared(&[("x", None, None, "/w/x", "x shared body")]));
    let x_own = world.owned("x", &["x"], "x own body");
    let opts = world.options(taking_in(&[], &["x"]));

    let mut run = Run::new();
    let (mut report, files) = run.keeper(&world, &opts).unwrap();
    let member = format!("{x_own}#x");
    let candidate: Vec<SessionFile> = files
        .iter()
        .filter(|file| file.relative_path == member)
        .cloned()
        .collect();
    assert_eq!(candidate.len(), 1, "{files:?}");
    assert!(report.considered(&Keeper, &member));

    // The database comes to list another session beside its own.
    let conn = rusqlite::Connection::open(world.root.join(&x_own)).unwrap();
    conn.execute("INSERT INTO meta VALUES ('z', '/w/own', 'own z')", [])
        .unwrap();
    drop(conn);

    // The recheck reads it by its name and refuses it for what it holds:
    // the rostered member is not read on, and a full admission is asked for.
    let check = report
        .admission_sources
        .recheck(
            &Keeper,
            &world.runtime,
            &world.root,
            &mut run.store,
            &candidate,
            &opts,
            &run.instrument,
        )
        .unwrap();
    assert!(check.files.is_empty(), "{:?}", check.files);
    assert!(check.requires_admission);
}

#[test]
fn a_file_a_database_glob_matches_that_is_no_database_is_never_opened_as_one() {
    let world = World::new();
    drop(world.shared(&[
        ("a", None, None, "/w/a", "alpha body"),
        ("b", None, None, "/w/b", "beta body"),
    ]));
    // The agent's lock file beside its database, and a database of the
    // chosen session's own that is still empty. Each matches a database
    // glob; neither is a database.
    std::fs::write(world.root.join("agent.db.fts_rebuild.lock"), b"locked").unwrap();
    std::fs::write(world.root.join("own/a.db"), b"").unwrap();

    // A whole read leaves both alone, as it always has.
    let mut whole = Run::new();
    let (report, _) = whole.keeper(&world, &plain()).unwrap();
    assert_eq!(report.files_inventory_only, 2);
    assert_eq!(whole.natives(), natives(&["a", "b"]));

    // So does a pass that opens only the chosen session, named or found by
    // its folder: neither file is opened as a database, the session is read
    // from the shared database, and the lock file is no database that
    // failed to answer for its folders.
    let id = world.id("a");
    for take in [taking_in(&[], &["a"]), taking_in(&["/w/a"], &[])] {
        let mut picked = Run::new();
        let (report, files) = picked.keeper(&world, &world.options(take)).unwrap();
        let rostered: Vec<&str> = files
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect();
        assert_eq!(rostered, ["agent.db#a"]);
        assert_eq!((report.files_mismatched, report.sessions_not_found), (0, 0));
        assert!(!report.project_clause_skipped);
        assert_eq!(picked.metric(Metric::SqliteCopies), 0);
        assert_eq!(picked.natives(), natives(&["a"]));
        assert_eq!(picked.identity(&id), whole.identity(&id));
        assert!(!picked.ledger_text().contains("beta"));
    }
}

#[test]
fn a_live_writer_never_waits_on_the_take_in_and_the_chosen_rows_are_read() {
    let world = World::new();
    let conn = world.shared(&[
        ("a", None, None, "/w/a", "alpha 1"),
        ("b", None, None, "/w/b", "beta 1"),
    ]);
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    for n in 2..=20 {
        conn.execute(
            "INSERT INTO messages (session, body) VALUES ('a', ?1)",
            [format!("alpha {n}")],
        )
        .unwrap();
    }
    drop(conn);

    // Another session's writer commits all through the pass, with a short
    // busy timeout: the reader's transactions never hold it up.
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let db = world.root.join("agent.db");
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let conn = rusqlite::Connection::open(db).unwrap();
            conn.busy_timeout(std::time::Duration::from_millis(100))
                .unwrap();
            let mut commits = 0_u64;
            while !stop.load(Ordering::Relaxed) {
                conn.execute(
                    "INSERT INTO messages (session, body) VALUES ('b', 'beta more')",
                    [],
                )?;
                commits += 1;
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Ok::<_, rusqlite::Error>(commits)
        })
    };
    let mut run = Run::new();
    let ran = run.keeper(&world, &world.options(taking_in(&[], &["a"])));
    stop.store(true, Ordering::Relaxed);
    let commits = writer.join().unwrap().expect("the writer never failed");
    ran.unwrap();

    assert!(commits > 0);
    assert_eq!(run.natives(), natives(&["a"]));
    assert_eq!(run.message_ids(&world.id("a")).len(), 20);
    assert!(!run.ledger_text().contains("beta"));
}

#[path = "take_in_sqlite/door.rs"]
mod door;

#[path = "take_in_sqlite/left_out.rs"]
mod left_out;

#[path = "take_in_sqlite/real_agents.rs"]
mod real_agents;
