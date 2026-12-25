//! Source filters at the metadata phase: a pass reads only what its
//! enrollment source selects.
//!
//! The agent here is written in the test. A session is one transcript,
//! `sessions/<dir>/<id>.jsonl`, where `<dir>` is its working folder with `/`
//! written `+`; a child's transcript sits in its parent's folder,
//! `sessions/<dir>/<parent>/<child>.jsonl`. Every transcript opens with a
//! record that names its session and its working folder, so a name and a
//! content can be made to disagree.
//!
//! "Never opened" is held by file modes: a file the pass must not open is
//! mode 000 for the length of the pass, so any open of it fails the pass.
#![cfg(unix)]

mod locked;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use rosetta_adapter_codex::CodexAdapter;
use rosetta_adapter_support::{
    AgentAdapter, FileStat, FolderIndex, GroundTruthDoc, LineOutcome, NamedPath, NormalizeCtx,
    ProjectTakeIn, SkimResult, SnapshotPlan, SnapshotQuery, StreamDriver,
};
use rosetta_capture::{Ledger, LedgerEntry, scan_ledger};
use rosetta_core::rows::{
    MessageKind, MessageRow, ProjectRow, RuntimeRow, SessionRow, StreamState,
};
use rosetta_core::{IngestOp, ids};
use rosetta_pipeline::{
    CwdExclusions, EffectiveSelection, FilterSet, IngestOptions, Instrument, LedgerMetadata,
    MetaReport, Metric, PipelineError, Selections, SessionFile, SourceFilters, meta_ingest_into,
    reserve_unsealed_generation, stream_backfill_into,
};
use rosetta_store::{Store, queries};
use serde_json::{Value, json};

const KIND: &str = "named";
const DATA_ROOT: &str = "~/.named";

fn layout() -> &'static GroundTruthDoc {
    static LAYOUT: OnceLock<GroundTruthDoc> = OnceLock::new();
    LAYOUT.get_or_init(|| {
        GroundTruthDoc::parse(
            r#"{"agent":"named","data_root":"~/.named","streams":[
                {"id":"main","glob":"sessions/*/*.jsonl","file_format":"jsonl",
                 "discipline":"append_only","evidence":"fixture"},
                {"id":"child","glob":"sessions/*/*/*.jsonl","file_format":"jsonl",
                 "discipline":"append_only","evidence":"fixture"},
                {"id":"folders","glob":"folders.json","file_format":"json",
                 "discipline":"rewrite_in_place","evidence":"fixture"},
                {"id":"db","glob":"agent.db*","file_format":"sqlite",
                 "discipline":"database","evidence":"fixture"}]}"#,
        )
        .unwrap()
    })
}

fn stream_driver(stream_id: &str) -> Option<StreamDriver> {
    match stream_id {
        "main" | "child" => Some(StreamDriver::JsonLines),
        "db" => Some(StreamDriver::SqliteSnapshot),
        _ => None,
    }
}

fn snapshot_plan(stream_id: &str) -> Option<SnapshotPlan> {
    (stream_id == "db").then(|| SnapshotPlan {
        sessions_sql: "SELECT id AS native_session_id, cwd FROM sessions ORDER BY id".into(),
        record_queries: vec![SnapshotQuery {
            name: "messages".into(),
            sql: "SELECT id, body FROM messages WHERE session = ?1 ORDER BY id".into(),
        }],
    })
}

/// What a transcript's opening record says of it.
fn skim(head: &[u8]) -> SkimResult {
    let first = head.split(|byte| *byte == b'\n').next().unwrap_or_default();
    let Ok(record) = serde_json::from_slice::<Value>(first) else {
        return SkimResult::default();
    };
    let text = |key: &str| record[key].as_str().map(str::to_owned);
    match record["type"].as_str() {
        Some("meta") => SkimResult {
            ledger_only: record["internal"] == true,
            session_id: text("session"),
            parent_session_id: text("parent"),
            cwd: text("cwd"),
            started_at: Some(1_000),
            updated_at: Some(2_000),
            ..SkimResult::default()
        },
        // A file that names no session and still carries a fact of its own.
        Some("note") => SkimResult {
            cwd: text("cwd"),
            ops: vec![IngestOp::Project(ProjectRow {
                id: format!("note-{}", record["tag"].as_str().unwrap_or_default()),
                name: "note".into(),
                root_paths: Vec::new(),
                git_repo: None,
            })],
            ..SkimResult::default()
        },
        _ => SkimResult::default(),
    }
}

fn ingest_line(ctx: &mut NormalizeCtx, line: &[u8]) -> LineOutcome {
    let Ok(record) = serde_json::from_slice::<Value>(line) else {
        return LineOutcome::parsed(Vec::new());
    };
    let record = if record["query"] == "messages" {
        &record["row"]
    } else if record["type"] == "message" {
        &record
    } else {
        return LineOutcome::parsed(Vec::new());
    };
    let native = match &record["id"] {
        Value::String(id) => id.clone(),
        other => other.to_string(),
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
        content: record["body"].as_str().map(str::to_owned),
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

/// The agent whose paths name their sessions. `folders` is how it tells a
/// folder's sessions: by name (`<dir>`, or `folders.json` where it maps a
/// `<dir>`), or not at all.
#[derive(Clone, Copy)]
struct Named {
    folders: ProjectTakeIn,
}

const BY_NAME: Named = Named {
    folders: ProjectTakeIn::Names,
};

impl AgentAdapter for Named {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn layout(&self) -> &GroundTruthDoc {
        layout()
    }

    fn stream_driver(&self, stream_id: &str) -> Option<StreamDriver> {
        stream_driver(stream_id)
    }

    fn normalizer_version(&self) -> u32 {
        1
    }

    fn snapshot_plan(&self, stream_id: &str) -> Option<SnapshotPlan> {
        snapshot_plan(stream_id)
    }

    fn skim(&self, _stream_id: &str, _stat: &FileStat, head: &[u8], _tail: &[u8]) -> SkimResult {
        skim(head)
    }

    fn ingest_line(&self, ctx: &mut NormalizeCtx, _stream_id: &str, line: &[u8]) -> LineOutcome {
        ingest_line(ctx, line)
    }

    fn named_path(&self, relative_path: &str) -> Option<NamedPath> {
        let parts: Vec<&str> = relative_path.split('/').collect();
        let (owner, session) = match parts.as_slice() {
            ["sessions", _, file] => {
                let id = file.strip_suffix(".jsonl")?;
                (id, id)
            }
            ["sessions", _, parent, file] => (*parent, file.strip_suffix(".jsonl")?),
            _ => return None,
        };
        Some(NamedPath {
            owner: owner.to_owned(),
            session: Some(session.to_owned()),
            confirm: false,
        })
    }

    fn project_take_in(&self) -> ProjectTakeIn {
        self.folders
    }

    fn folder_index_paths(&self, names: &[&str]) -> Vec<String> {
        names
            .iter()
            .filter(|name| **name == "folders.json")
            .map(|name| (*name).to_owned())
            .collect()
    }

    fn folder_of_path(&self, relative_path: &str, index: &FolderIndex) -> Option<String> {
        let dir = relative_path.strip_prefix("sessions/")?.split('/').next()?;
        if let Some(map) = index.get("folders.json") {
            let map: Value = serde_json::from_slice(map).ok()?;
            if let Some(folder) = map[dir].as_str() {
                return Some(folder.to_owned());
            }
        }
        Some(dir.replace('+', "/"))
    }
}

/// The same agent with every naming answer left at the trait's default: no
/// path names its session.
struct Unnamed;

impl AgentAdapter for Unnamed {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn layout(&self) -> &GroundTruthDoc {
        layout()
    }

    fn stream_driver(&self, stream_id: &str) -> Option<StreamDriver> {
        stream_driver(stream_id)
    }

    fn normalizer_version(&self) -> u32 {
        1
    }

    fn snapshot_plan(&self, stream_id: &str) -> Option<SnapshotPlan> {
        snapshot_plan(stream_id)
    }

    fn skim(&self, _stream_id: &str, _stat: &FileStat, head: &[u8], _tail: &[u8]) -> SkimResult {
        skim(head)
    }

    fn ingest_line(&self, ctx: &mut NormalizeCtx, _stream_id: &str, line: &[u8]) -> LineOutcome {
        ingest_line(ctx, line)
    }
}

/// One data root, written by the test.
struct World {
    _home: tempfile::TempDir,
    root: PathBuf,
    runtime: RuntimeRow,
}

impl World {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".named");
        std::fs::create_dir_all(&root).unwrap();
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

    fn write(&self, relative: &str, records: &[Value]) {
        let path = self.root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut bytes = Vec::new();
        for record in records {
            serde_json::to_writer(&mut bytes, record).unwrap();
            bytes.push(b'\n');
        }
        std::fs::write(path, bytes).unwrap();
    }

    /// A session's transcript, at the path its id and working folder name.
    fn session(&self, native: &str, cwd: &str, body: &str) -> String {
        let relative = format!("sessions/{}/{native}.jsonl", dir(cwd));
        self.write(
            &relative,
            &[opening(native, Some(cwd), None), message(native, body)],
        );
        relative
    }

    /// A child's transcript, in its parent's folder.
    fn child(&self, native: &str, parent: &str, cwd: &str, body: &str) -> String {
        let relative = format!("sessions/{}/{parent}/{native}.jsonl", dir(cwd));
        self.write(
            &relative,
            &[opening(native, None, Some(parent)), message(native, body)],
        );
        relative
    }

    /// A source the agent keeps for itself: captured, with no session of its
    /// own. It hangs under `parent`, or under nothing.
    fn internal(&self, native: &str, parent: Option<&str>, cwd: &str, body: &str) -> String {
        let relative = match parent {
            Some(parent) => format!("sessions/{}/{parent}/{native}.jsonl", dir(cwd)),
            None => format!("sessions/{}/{native}.jsonl", dir(cwd)),
        };
        let mut first = opening(native, parent.is_none().then_some(cwd), parent);
        first["internal"] = json!(true);
        self.write(
            &relative,
            &[first, json!({"type": "internal", "body": body})],
        );
        relative
    }

    /// A file that names no session and carries one fact, a project `note-<tag>`.
    fn note(&self, tag: &str, cwd: Option<&str>, at: &str) -> String {
        let relative = format!("sessions/{}/note-{tag}.jsonl", dir(at));
        let mut record = json!({"type": "note", "tag": tag});
        if let Some(cwd) = cwd {
            record["cwd"] = json!(cwd);
        }
        self.write(&relative, &[record]);
        relative
    }

    /// A shared database holding two sessions of its own, last written a minute
    /// ago: one written within the last second goes by a time that is not its
    /// own yet (`rosetta_capture::settled_ms`), so two passes over it could
    /// keep different times.
    fn database(&self) -> String {
        let path = self.root.join("agent.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, cwd TEXT);
             CREATE TABLE messages (id INTEGER PRIMARY KEY, session TEXT, body TEXT);
             INSERT INTO sessions VALUES ('db-one', '/w/db'), ('db-two', '/w/db');
             INSERT INTO messages VALUES (1, 'db-one', 'database one'), (2, 'db-two', 'database two');",
        )
        .unwrap();
        drop(db);
        let written = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(written).unwrap();
        "agent.db".into()
    }

    fn options(&self, selection: EffectiveSelection) -> IngestOptions {
        IngestOptions {
            audit_files_per_run: 0,
            selections: Some(Arc::new(
                [(self.runtime.id.clone(), Arc::new(selection))]
                    .into_iter()
                    .collect::<Selections>(),
            )),
            ..IngestOptions::default()
        }
    }
}

fn dir(cwd: &str) -> String {
    cwd.replace('/', "+")
}

fn opening(native: &str, cwd: Option<&str>, parent: Option<&str>) -> Value {
    let mut record = json!({"type": "meta", "session": native});
    if let Some(cwd) = cwd {
        record["cwd"] = json!(cwd);
    }
    if let Some(parent) = parent {
        record["parent"] = json!(parent);
    }
    record
}

fn message(native: &str, body: &str) -> Value {
    json!({"type": "message", "id": format!("{native}-1"), "body": body})
}

fn plain() -> IngestOptions {
    IngestOptions {
        audit_files_per_run: 0,
        ..IngestOptions::default()
    }
}

fn filter(projects: &[&str], sessions: &[&str]) -> FilterSet {
    FilterSet {
        projects: CwdExclusions::new(projects.iter().map(|path| (*path).to_owned())).unwrap(),
        sessions: sessions.iter().map(|id| (*id).to_owned()).collect(),
    }
}

/// A source alone in its record: these filters, no earlier store, and no
/// other source that reads the root whole.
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

/// One projection and one ledger reading a [`World`].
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

    /// The metadata phase alone.
    fn meta(
        &mut self,
        world: &World,
        adapter: &dyn AgentAdapter,
        opts: &IngestOptions,
    ) -> Result<(MetaReport, Vec<SessionFile>), PipelineError> {
        let met = meta_ingest_into(
            adapter,
            &world.runtime,
            &world.root,
            &mut self.store,
            opts,
            &self.instrument,
            Some(&mut self.ledger),
        )?;
        locked::none_met(&self.instrument)?;
        Ok(met)
    }

    /// The metadata phase, then every source it rostered read to its end.
    fn ingest(
        &mut self,
        world: &World,
        adapter: &dyn AgentAdapter,
        opts: &IngestOptions,
    ) -> Result<(MetaReport, Vec<SessionFile>), PipelineError> {
        let (report, files) = self.meta(world, adapter, opts)?;
        stream_backfill_into(
            adapter,
            &world.runtime,
            &world.root,
            &mut self.store,
            &files,
            opts,
            &self.instrument,
            Some(&mut self.ledger),
        )?;
        locked::none_met(&self.instrument)?;
        self.ledger.flush()?;
        Ok((report, files))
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

    /// Everything the ledger holds, rendered: raw records as text, and each
    /// metadata batch as it was journaled.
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
    fn journaled_sessions(&self) -> BTreeSet<String> {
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

    fn skimmed(&self) -> u64 {
        self.instrument.snapshot().get(Metric::FilesSkimmed)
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

fn paths(files: &[SessionFile]) -> BTreeSet<&str> {
    files
        .iter()
        .map(|file| file.relative_path.as_str())
        .collect()
}

/// The control of every "never opened" proof: a pass with no selection reads
/// the whole root, and so fails on the first file it cannot open.
fn a_whole_read_fails(world: &World, adapter: &dyn AgentAdapter, locked: &Locked) {
    if locked.enforced {
        assert!(
            Run::new().meta(world, adapter, &plain()).is_err(),
            "a whole read opens the locked files"
        );
    }
}

#[test]
fn case_04_an_include_that_is_present_and_empty_opens_nothing() {
    let world = World::new();
    let a = world.session("a", "/w/app", "alpha");
    let b = world.session("b", "/w/app", "beta");
    let db = world.database();
    let locked = Locked::new(&world.root, &[&a, &b, &db]);
    a_whole_read_fails(&world, &BY_NAME, &locked);

    let mut run = Run::new();
    let opts = world.options(source(Some(FilterSet::default()), FilterSet::default()));
    let (report, files) = run.ingest(&world, &BY_NAME, &opts).unwrap();
    drop(locked);

    assert!(files.is_empty());
    assert_eq!((report.files_matched, report.files_skimmed), (0, 0));
    assert_eq!(report.sessions, 0);
    assert_eq!(report.sessions_not_found, 0);
    assert!(!report.project_clause_skipped);
    assert!(report.selection_notes(KIND).is_empty());
    assert!(run.natives().is_empty());
    assert_eq!(run.skimmed(), 0);
    assert!(!run.ledger_text().contains("raw "));
}

#[test]
fn case_09_a_runtime_with_no_selection_opens_nothing() {
    let world = World::new();
    let a = world.session("a", "/w/app", "alpha");
    let b = world.child("b", "a", "/w/app", "beta");
    let db = world.database();
    let locked = Locked::new(&world.root, &[&a, &b, &db]);
    a_whole_read_fails(&world, &BY_NAME, &locked);

    // Selections exist, and none is this runtime's.
    let opts = IngestOptions {
        selections: Some(Arc::new(Selections::default())),
        ..plain()
    };
    let mut run = Run::new();
    let (report, files) = run.ingest(&world, &BY_NAME, &opts).unwrap();
    drop(locked);

    assert!(files.is_empty());
    assert_eq!((report.files_matched, report.files_skimmed), (0, 0));
    assert!(report.selected.is_empty() && report.excluded_sessions.is_empty());
    assert!(run.natives().is_empty());
    assert_eq!(run.skimmed(), 0);
    assert_eq!(
        MetaReport::no_selection_note(KIND),
        "named: no selection for this runtime; nothing read"
    );
    // It considered no path, and neither did a report no inventory made.
    for path in [
        a.as_str(),
        b.as_str(),
        db.as_str(),
        "sessions/+w+new/new.jsonl",
    ] {
        assert!(!report.considered(&BY_NAME, path), "{path}");
        assert!(!MetaReport::default().considered(&BY_NAME, path), "{path}");
    }

    // What an empty root yields: the runtime's own row, and nothing else.
    let empty = World::new();
    let mut whole = Run::new();
    let (empty_report, empty_files) = whole.ingest(&empty, &BY_NAME, &plain()).unwrap();
    assert!(empty_files.is_empty());
    assert_eq!(empty_report.sessions, report.sessions);
    assert_eq!(
        queries::all_runtimes(run.store.conn()).unwrap(),
        queries::all_runtimes(whole.store.conn()).unwrap()
    );
    assert_eq!(run.ledger_text(), whole.ledger_text());
}

#[test]
fn case_10_a_selected_pass_opens_no_database_and_says_what_it_did_not_find() {
    let world = World::new();
    world.session("a", "/w/app", "alpha");
    let db = world.database();
    let locked = Locked::new(&world.root, &[&db]);
    a_whole_read_fails(&world, &BY_NAME, &locked);

    let mut run = Run::new();
    let opts = world.options(taking_in(&[], &["a", "db-one", "ghost"]));
    let (report, files) = run.ingest(&world, &BY_NAME, &opts).unwrap();
    drop(locked);

    assert_eq!(run.natives(), natives(&["a"]));
    assert_eq!(files.len(), 1);
    assert_eq!((report.files_matched, report.files_skimmed), (1, 1));
    assert_eq!(selected(&report), ["a"]);
    // Named, with no file of that name, and no database was asked.
    assert_eq!(report.sessions_not_found, 2);
    assert!(!run.ledger_text().contains("database"));
    assert!(!world.root.join("agent.db-shm").exists());
}

#[test]
fn case_11_an_adapter_that_names_no_path_reads_nothing() {
    let world = World::new();
    let a = world.session("a", "/w/app", "alpha");
    let b = world.child("b", "a", "/w/app", "beta");
    let locked = Locked::new(&world.root, &[&a, &b]);
    a_whole_read_fails(&world, &Unnamed, &locked);

    let mut run = Run::new();
    let opts = world.options(taking_in(&["/w"], &["a"]));
    let (report, files) = run.ingest(&world, &Unnamed, &opts).unwrap();
    drop(locked);

    assert!(files.is_empty());
    assert_eq!((report.files_matched, report.files_skimmed), (0, 0));
    assert!(run.natives().is_empty());
    assert_eq!(report.sessions_not_found, 1);
    // Folders are not named either: said, and nothing is read in their place.
    assert!(report.project_clause_skipped);
    assert_eq!(
        report.selection_notes(KIND),
        [
            "named: folders are not named by this agent; a take-in by project applies only \
          while its whole folder is read; sessions only"
        ]
    );
}

#[test]
fn case_12_a_project_clause_that_cannot_be_applied_by_name_is_skipped_and_said() {
    // A folder index over the bound, then an agent that names no folder.
    for oversized_index in [true, false] {
        let world = World::new();
        let a = world.session("a", "/w/app", "alpha");
        let b = world.session("b", "/w/app", "beta");
        let adapter = if oversized_index {
            std::fs::write(
                world.root.join("folders.json"),
                vec![b' '; 4 * 1024 * 1024 + 1],
            )
            .unwrap();
            BY_NAME
        } else {
            Named {
                folders: ProjectTakeIn::None,
            }
        };
        let locked = Locked::new(&world.root, &[&b]);

        let mut run = Run::new();
        let opts = world.options(taking_in(&["/w/app"], &["a"]));
        let (report, files) = run.ingest(&world, &adapter, &opts).unwrap();
        drop(locked);

        // Nothing is picked by project; the named session still comes in.
        assert_eq!(paths(&files), BTreeSet::from([a.as_str()]));
        assert_eq!(run.natives(), natives(&["a"]), "{oversized_index}");
        assert_eq!(selected(&report), ["a"]);
        assert!(report.project_clause_skipped, "{oversized_index}");
        assert_eq!(report.files_skimmed, 1);
        assert_eq!(report.selection_notes(KIND).len(), 1);
        assert!(!run.ledger_text().contains("beta"));
    }
}

#[test]
fn case_17_a_learned_root_is_followed_sixteen_links_and_a_cycle_ends() {
    let world = World::new();
    world.session("n0", "/w/app", "link 0");
    let mut chain = Vec::new();
    for link in 0..18 {
        chain.push(world.child(
            &format!("n{}", link + 1),
            &format!("n{link}"),
            "/w/app",
            &format!("link {}", link + 1),
        ));
    }
    // Two sessions that each sit in the other's folder.
    let x = world.child("x", "y", "/w/app", "cycle x");
    let y = world.child("y", "x", "/w/app", "cycle y");
    // `n18`'s transcript is seventeen links from the named session.
    let locked = Locked::new(&world.root, &[&chain[17], &x, &y]);
    a_whole_read_fails(&world, &BY_NAME, &locked);

    let mut run = Run::new();
    let opts = world.options(taking_in(&[], &["n0"]));
    let (report, files) = run.ingest(&world, &BY_NAME, &opts).unwrap();
    drop(locked);

    let mut expected: Vec<String> = (0..=17).map(|link| format!("n{link}")).collect();
    expected.sort();
    assert_eq!(run.natives(), expected);
    // Every one of them hangs under the one root that was named.
    assert_eq!(selected(&report), ["n0"]);
    assert!(report.excluded_sessions.is_empty());
    assert_eq!(files.len(), 18);
    assert_eq!(report.files_skimmed, 18);
    let text = run.ledger_text();
    assert!(text.contains("link 17") && !text.contains("link 18"));
    assert!(!text.contains("cycle"));
}

#[test]
fn a_pick_by_project_never_opens_a_folder_the_source_leaves_out() {
    let world = World::new();
    let open = world.session("open", "/w/open", "in the open");
    let hidden = world.session("hidden", "/w/secret/deep", "left out");
    let locked = Locked::new(&world.root, &[&hidden]);
    a_whole_read_fails(&world, &BY_NAME, &locked);

    let mut run = Run::new();
    let opts = world.options(source(
        Some(filter(&["/w"], &[])),
        filter(&["/w/secret"], &[]),
    ));
    let (report, files) = run.ingest(&world, &BY_NAME, &opts).unwrap();
    drop(locked);

    // The pick lists one path, and nothing under the left-out folder is read.
    assert_eq!(paths(&files), BTreeSet::from([open.as_str()]));
    assert_eq!((report.files_matched, report.files_skimmed), (1, 1));
    assert_eq!(run.skimmed(), 1);
    assert_eq!(run.natives(), natives(&["open"]));
    assert_eq!(selected(&report), ["open"]);
    assert_eq!(report.excluded_sessions, ids_of(&world, &["hidden"]));
    assert!(!report.project_clause_skipped);
    assert!(!run.ledger_text().contains("left out"));
}

fn selected(report: &MetaReport) -> Vec<&str> {
    report.selected.keys().map(String::as_str).collect()
}

fn ids_of(world: &World, natives: &[&str]) -> BTreeSet<String> {
    natives.iter().map(|native| world.id(native)).collect()
}

/// The ids a whole read and a selected read must agree on for one session:
/// its runtime's, its own row (session and project ids among it), its
/// project's row, and its messages'.
fn identity(
    run: &Run,
    session_id: &str,
) -> (Vec<String>, SessionRow, Option<ProjectRow>, Vec<String>) {
    let conn = run.store.conn();
    let row = queries::session(conn, session_id).unwrap().unwrap();
    let project = queries::all_projects(conn)
        .unwrap()
        .into_iter()
        .find(|project| Some(&project.id) == row.project_id.as_ref());
    (
        queries::all_runtimes(conn)
            .unwrap()
            .into_iter()
            .map(|runtime| runtime.id)
            .collect(),
        row,
        project,
        run.message_ids(session_id),
    )
}

/// The `note-` projects a projection holds.
fn notes(run: &Run) -> Vec<String> {
    queries::all_projects(run.store.conn())
        .unwrap()
        .into_iter()
        .map(|project| project.id)
        .filter(|id| id.starts_with("note-"))
        .collect()
}

#[test]
fn case_01_a_session_taken_in_by_id_is_read_alone_and_keeps_a_whole_reads_ids() {
    let world = World::new();
    let a = world.session("a", "/w/app", "alpha body");
    let b = world.session("b", "/w/other", "beta body");
    let locked = Locked::new(&world.root, &[&b]);
    a_whole_read_fails(&world, &BY_NAME, &locked);

    let mut picked = Run::new();
    let opts = world.options(taking_in(&[], &["a"]));
    let (report, files) = picked.ingest(&world, &BY_NAME, &opts).unwrap();
    drop(locked);

    assert_eq!(paths(&files), BTreeSet::from([a.as_str()]));
    assert_eq!((report.files_matched, report.files_skimmed), (1, 1));
    assert_eq!(picked.skimmed(), 1);
    assert_eq!(
        report.selected,
        BTreeMap::from([("a".to_owned(), world.id("a"))])
    );
    assert!(report.excluded_sessions.is_empty());
    assert_eq!((report.files_mismatched, report.sessions_not_found), (0, 0));
    assert!(report.selection_notes(KIND).is_empty());

    // The store and the ledger hold nothing of the other session.
    assert_eq!(picked.natives(), natives(&["a"]));
    assert_eq!(
        picked.journaled_sessions(),
        BTreeSet::from(["a".to_owned()])
    );
    let text = picked.ledger_text();
    assert!(text.contains("alpha body"));
    assert!(!text.contains("beta body") && !text.contains(&b));
    assert!(
        queries::cursor_state(picked.store.conn(), &world.runtime.id, &b)
            .unwrap()
            .is_none()
    );

    // Its ids are those of a whole read into a fresh store.
    let mut whole = Run::new();
    whole.ingest(&world, &BY_NAME, &plain()).unwrap();
    assert_eq!(whole.natives(), natives(&["a", "b"]));
    let id = world.id("a");
    let before = identity(&picked, &id);
    assert_eq!(before, identity(&whole, &id));
    assert!(before.2.is_some(), "the session has a project");
    assert_eq!(before.3.len(), 1, "and a message");
    assert_eq!(before.1.stream_state, StreamState::Indexed);

    // A later whole read over the same projection moves none of them.
    picked.ingest(&world, &BY_NAME, &plain()).unwrap();
    assert_eq!(picked.natives(), natives(&["a", "b"]));
    assert_eq!(identity(&picked, &id), before);
}

#[test]
fn case_02_a_project_takes_in_on_component_boundaries() {
    let world = World::new();
    let a = world.session("a", "/w/a", "alpha body");
    let sub = world.session("sub", "/w/a/sub", "sub body");
    let sibling = world.session("sibling", "/w/a-b", "sibling body");
    let locked = Locked::new(&world.root, &[&sibling]);
    a_whole_read_fails(&world, &BY_NAME, &locked);

    let mut run = Run::new();
    let opts = world.options(taking_in(&["/w/a"], &[]));
    let (report, files) = run.ingest(&world, &BY_NAME, &opts).unwrap();
    drop(locked);

    assert_eq!(paths(&files), BTreeSet::from([a.as_str(), sub.as_str()]));
    assert_eq!(run.natives(), natives(&["a", "sub"]));
    assert_eq!(selected(&report), ["a", "sub"]);
    assert_eq!(report.files_skimmed, 2);
    assert!(!report.project_clause_skipped);
    assert!(report.excluded_sessions.is_empty());
    assert_eq!(report.files_mismatched, 0);
    assert!(!run.ledger_text().contains("sibling body"));
}

#[test]
fn case_03_a_file_whose_content_names_another_session_is_refused() {
    let world = World::new();
    // Named `a`; its content says it is `c`.
    let a = "sessions/+w+app/a.jsonl";
    world.write(
        a,
        &[
            opening("c", Some("/w/app"), None),
            message("c", "gamma body"),
        ],
    );
    world.session("good", "/w/app", "good body");

    let mut run = Run::new();
    // `c` is taken in as well: under another session's name its content is
    // refused all the same.
    let opts = world.options(taking_in(&[], &["a", "c", "good"]));
    let (report, files) = run.ingest(&world, &BY_NAME, &opts).unwrap();

    assert_eq!(report.files_skimmed, 2);
    assert_eq!(report.files_mismatched, 1);
    assert_eq!(
        report.selection_notes(KIND),
        ["named: 1 files picked by name did not match their content; not read"]
    );
    // `c` has no file of its own name.
    assert_eq!(report.sessions_not_found, 1);
    assert_eq!(report.excluded_sessions, ids_of(&world, &["c"]));
    assert_eq!(selected(&report), ["good"]);
    // Nothing of `c` is in the store or the ledger.
    assert_eq!(run.natives(), natives(&["good"]));
    assert_eq!(
        run.journaled_sessions(),
        BTreeSet::from(["good".to_owned()])
    );
    assert!(!paths(&files).contains(a));
    assert!(!report.considered(&BY_NAME, a));
    assert!(report.considered(&BY_NAME, "sessions/+w+app/good.jsonl"));
    let text = run.ledger_text();
    assert!(text.contains("good body") && !text.contains("gamma body"));
    assert!(
        queries::cursor_state(run.store.conn(), &world.runtime.id, a)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_stray_copy_of_a_chosen_sessions_transcript_is_refused_alone() {
    let world = World::new();
    let good = world.session("good", "/w/app", "good body");
    let other = world.session("other", "/w/app", "other body");
    // What a whole read makes of `good`, before any copy exists.
    let mut whole = Run::new();
    whole.ingest(&world, &BY_NAME, &plain()).unwrap();
    // A byte copy of `good`'s transcript beside it, under a name that gives
    // another session: a backup, or an agent's own duplicate.
    let copy = "sessions/+w+app/good-copy.jsonl";
    std::fs::copy(world.root.join(&good), world.root.join(copy)).unwrap();

    let mut run = Run::new();
    let opts = world.options(taking_in(&["/w/app"], &[]));
    let (report, files) = run.ingest(&world, &BY_NAME, &opts).unwrap();

    // The copy is refused and counted, and nothing of it is kept.
    assert_eq!(report.files_skimmed, 3);
    assert_eq!(report.files_mismatched, 1);
    assert_eq!(
        report.selection_notes(KIND),
        ["named: 1 files picked by name did not match their content; not read"]
    );
    assert_eq!(
        paths(&files),
        BTreeSet::from([good.as_str(), other.as_str()])
    );
    assert!(
        queries::cursor_state(run.store.conn(), &world.runtime.id, copy)
            .unwrap()
            .is_none()
    );
    assert!(!run.ledger_text().contains(copy));
    // The report says the pass did not consider the copy's path, though its
    // name was picked; it considered the two transcripts it kept, and a path
    // that appears later under the project.
    assert!(!report.considered(&BY_NAME, copy));
    assert!(report.considered(&BY_NAME, &good));
    assert!(report.considered(&BY_NAME, &other));
    assert!(report.considered(&BY_NAME, "sessions/+w+app/later.jsonl"));
    // The session it copies keeps its own transcript: it is withheld from
    // nothing, and is what a whole read makes of it.
    assert!(report.excluded_sessions.is_empty());
    assert_eq!(selected(&report), ["good", "other"]);
    assert_eq!(run.natives(), natives(&["good", "other"]));
    assert_eq!(
        run.journaled_sessions(),
        BTreeSet::from(["good".to_owned(), "other".to_owned()])
    );
    let id = world.id("good");
    assert_eq!(identity(&run, &id), identity(&whole, &id));
}

/// The agent of documents, `docs/<owner>/index.json`: one document for each
/// tree, named for the session that owns the tree, holding that session and
/// others. A member is rostered as `<document>#<native id>`, and its name is
/// its document's, which gives only the tree.
struct Documents;

fn document_layout() -> &'static GroundTruthDoc {
    static LAYOUT: OnceLock<GroundTruthDoc> = OnceLock::new();
    LAYOUT.get_or_init(|| {
        GroundTruthDoc::parse(
            r#"{"agent":"named","data_root":"~/.named","streams":[
                {"id":"index","glob":"docs/*/index.json","file_format":"json",
                 "discipline":"rewrite_in_place","evidence":"fixture"}]}"#,
        )
        .unwrap()
    })
}

/// A document's sessions: each `{"id", "cwd"?, "parent"?, "body"}`.
fn document_entries(document: &[u8]) -> Vec<Value> {
    serde_json::from_slice::<Value>(document)
        .ok()
        .and_then(|value| value["sessions"].as_array().cloned())
        .unwrap_or_default()
}

impl AgentAdapter for Documents {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn layout(&self) -> &GroundTruthDoc {
        document_layout()
    }

    fn stream_driver(&self, stream_id: &str) -> Option<StreamDriver> {
        (stream_id == "index").then_some(StreamDriver::DocumentSnapshot)
    }

    fn normalizer_version(&self) -> u32 {
        1
    }

    fn skim(&self, _stream_id: &str, _stat: &FileStat, _head: &[u8], _tail: &[u8]) -> SkimResult {
        SkimResult::default()
    }

    fn document_sessions(
        &self,
        _stream_id: &str,
        _stat: &FileStat,
        document: &[u8],
    ) -> Vec<SkimResult> {
        document_entries(document)
            .iter()
            .filter_map(|entry| {
                let text = |key: &str| entry[key].as_str().map(str::to_owned);
                Some(SkimResult {
                    session_id: Some(text("id")?),
                    parent_session_id: text("parent"),
                    cwd: text("cwd"),
                    started_at: Some(1_000),
                    updated_at: Some(2_000),
                    ..SkimResult::default()
                })
            })
            .collect()
    }

    fn document_records(
        &self,
        _stream_id: &str,
        native_session_id: &str,
        document: &[u8],
    ) -> Vec<Vec<u8>> {
        document_entries(document)
            .iter()
            .filter(|entry| entry["id"].as_str() == Some(native_session_id))
            .map(|entry| {
                let body = entry["body"].as_str().unwrap_or_default();
                serde_json::to_vec(&message(native_session_id, body)).unwrap()
            })
            .collect()
    }

    fn ingest_line(&self, ctx: &mut NormalizeCtx, _stream_id: &str, line: &[u8]) -> LineOutcome {
        ingest_line(ctx, line)
    }

    fn named_path(&self, relative_path: &str) -> Option<NamedPath> {
        match relative_path.split('/').collect::<Vec<_>>().as_slice() {
            ["docs", owner, "index.json"] => Some(NamedPath {
                owner: (*owner).to_owned(),
                session: None,
                confirm: false,
            }),
            _ => None,
        }
    }
}

/// The document of `owner`'s tree, holding `sessions`.
fn document(world: &World, owner: &str, sessions: Value) -> String {
    let relative = format!("docs/{owner}/index.json");
    let path = world.root.join(&relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        serde_json::to_vec(&json!({ "sessions": sessions })).unwrap(),
    )
    .unwrap();
    relative
}

#[test]
fn a_member_of_a_document_is_considered_by_its_own_key() {
    let world = World::new();
    // `a`'s document holds `a`, a child of it, and a session of no tree of
    // `a`'s; `b`'s document holds `b`.
    let a = document(
        &world,
        "a",
        json!([
            {"id": "a", "cwd": "/w/app", "body": "alpha body"},
            {"id": "a-child", "parent": "a", "body": "child body"},
            {"id": "stray", "cwd": "/w/app", "body": "stray body"},
        ]),
    );
    let b = document(
        &world,
        "b",
        json!([{"id": "b", "cwd": "/w/app", "body": "beta body"}]),
    );
    let member = |document: &str, native: &str| format!("{document}#{native}");
    let (own, child, stray) = (member(&a, "a"), member(&a, "a-child"), member(&a, "stray"));

    let mut run = Run::new();
    let opts = world.options(taking_in(&[], &["a"]));
    let (report, files) = run.ingest(&world, &Documents, &opts).unwrap();

    // The pass read `a`'s document alone and kept the two members of `a`'s
    // tree. The stray is refused with its session.
    assert_eq!(
        paths(&files),
        BTreeSet::from([own.as_str(), child.as_str()])
    );
    assert_eq!(report.files_mismatched, 1);
    assert_eq!(report.excluded_sessions, ids_of(&world, &["stray"]));
    assert_eq!(selected(&report), ["a"]);
    assert_eq!(run.natives(), natives(&["a", "a-child"]));

    // A member the pass rostered is considered by its own key, as the
    // caller holds it.
    assert!(report.considered(&Documents, &own));
    assert!(report.considered(&Documents, &child));
    // The same shape of key under a document the names do not admit is not,
    // whichever session it names.
    assert!(!report.considered(&Documents, &b));
    assert!(!report.considered(&Documents, &member(&b, "b")));
    assert!(!report.considered(&Documents, &member(&b, "a")));
    // The member the pass refused is not considered. Its document is, and so
    // are the document's other members, one that appears there later among
    // them.
    assert!(!report.considered(&Documents, &stray));
    assert!(report.considered(&Documents, &a));
    assert!(report.considered(&Documents, &member(&a, "later")));
    // Every path the pass rostered is considered, by its own key.
    for file in &files {
        assert!(
            report.considered(&Documents, &file.relative_path),
            "{}",
            file.relative_path
        );
    }
}

#[test]
fn case_05_exclude_wins_over_include_and_an_earlier_stores_source_subtracts() {
    let world = World::new();
    let a = world.session("a", "/w/app", "alpha body");
    let b = world.session("b", "/w/app/private", "beta body");
    let c = world.session("c", "/w/other", "gamma body");
    let d = world.session("d", "/w/other", "delta body");

    // Exclude wins. `b` is named, and its folder is left out; `c` is named,
    // and left out by id, so it is not even opened.
    let locked = Locked::new(&world.root, &[&c, &d]);
    let mut run = Run::new();
    let opts = world.options(source(
        Some(filter(&[], &["a", "b", "c"])),
        filter(&["/w/app/private"], &["c"]),
    ));
    let (report, files) = run.ingest(&world, &BY_NAME, &opts).unwrap();
    drop(locked);
    assert_eq!(paths(&files), BTreeSet::from([a.as_str()]));
    assert_eq!(run.natives(), natives(&["a"]));
    assert_eq!(report.files_skimmed, 2);
    assert_eq!(report.excluded_sessions, ids_of(&world, &["b"]));
    assert_eq!(selected(&report), ["a"]);
    assert_eq!((report.files_mismatched, report.sessions_not_found), (0, 0));
    let text = run.ledger_text();
    assert!(text.contains("alpha body"));
    for withheld in ["beta body", "gamma body", "delta body"] {
        assert!(!text.contains(withheld), "{withheld}");
    }

    // An earlier store's source subtracts. This source reads its whole root,
    // less what the earlier one selects by id and by project.
    let mut later = Run::new();
    let opts = world.options(EffectiveSelection {
        own: SourceFilters::default(),
        shadowed_by: vec![SourceFilters {
            include: Some(filter(&["/w/other"], &["a"])),
            exclude: FilterSet::default(),
        }],
        root_read_whole: false,
    });
    let (report, files) = later.ingest(&world, &BY_NAME, &opts).unwrap();
    assert_eq!(paths(&files), BTreeSet::from([b.as_str()]));
    assert_eq!(later.natives(), natives(&["b"]));
    assert_eq!(report.files_skimmed, 4);
    assert_eq!(report.excluded_sessions, ids_of(&world, &["a", "c", "d"]));
    assert_eq!(selected(&report), ["b"]);
    assert_eq!((report.sessions, report.projects), (1, 1));
    // What the pass withholds is never counted as discovered.
    assert_eq!(
        later.instrument.snapshot().get(Metric::SessionsDiscovered),
        1
    );
    let text = later.ledger_text();
    assert!(text.contains("beta body"));
    for withheld in ["alpha body", "gamma body", "delta body"] {
        assert!(!text.contains(withheld), "{withheld}");
    }
}

/// Everything a projection holds that a metadata pass and its capture write.
fn projection(run: &Run, world: &World) -> String {
    let conn = run.store.conn();
    let messages: Vec<(String, String, i64, Option<String>)> = conn
        .prepare("SELECT timeline_id, session_id, ordinal, content FROM message ORDER BY 1")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let cursors: Vec<_> = queries::cursor_sources_with_prefix(conn, &world.runtime.id, "")
        .unwrap()
        .into_iter()
        .map(|(path, stream, session)| {
            let cursor = queries::cursor_state(conn, &world.runtime.id, &path)
                .unwrap()
                .unwrap();
            (
                path,
                stream,
                session,
                cursor.checkpoint,
                cursor.active_generation,
                cursor.highest_generation,
            )
        })
        .collect();
    format!(
        "{:#?}\n{:#?}\n{:#?}\n{messages:#?}\n{cursors:#?}",
        queries::all_runtimes(conn).unwrap(),
        queries::all_projects(conn).unwrap(),
        queries::all_sessions(conn).unwrap(),
    )
}

#[test]
fn case_06_no_selections_and_a_plain_selection_journal_and_apply_the_same() {
    let world = World::new();
    world.session("a", "/w/app", "alpha body");
    world.child("kid", "a", "/w/app", "kid body");
    world.session("b", "/w/other", "beta body");
    world.internal("aux", Some("a"), "/w/app", "aux body");
    world.note("plain", Some("/w/app"), "/w/app");
    world.database();

    let mut none = Run::new();
    let (none_report, none_files) = none.ingest(&world, &BY_NAME, &plain()).unwrap();

    // A source that is its whole root, with nothing left out and no earlier
    // store: the pass is the one a record with no selections runs.
    let opts = world.options(EffectiveSelection::default());
    assert!(opts.folder_policy_is_empty(&world.runtime.id));
    let mut whole = Run::new();
    let (report, files) = whole.ingest(&world, &BY_NAME, &opts).unwrap();

    // The ledgers hold the same entries, byte for byte, and the projections
    // the same rows.
    let entries = scan_ledger(&none.ledger_dir).unwrap().entries;
    assert!(entries.len() > 8, "{}", entries.len());
    assert_eq!(entries, scan_ledger(&whole.ledger_dir).unwrap().entries);
    assert_eq!(projection(&none, &world), projection(&whole, &world));
    assert_eq!(
        none.natives(),
        natives(&["a", "b", "db-one", "db-two", "kid"])
    );
    assert_eq!(notes(&none), ["note-plain"]);

    let counted = |report: &MetaReport| {
        (
            report.files_matched,
            report.files_skimmed,
            report.files_unidentified,
            report.files_inventory_only,
            report.sessions,
            report.projects,
        )
    };
    assert_eq!(counted(&none_report), counted(&report));
    assert_eq!(paths(&none_files), paths(&files));
    for report in [&none_report, &report] {
        assert!(report.selected.is_empty() && report.excluded_sessions.is_empty());
        assert_eq!((report.files_mismatched, report.sessions_not_found), (0, 0));
        assert!(report.selection_notes(KIND).is_empty());
    }
    assert_eq!(
        none.instrument.snapshot().get(Metric::SessionsDiscovered),
        whole.instrument.snapshot().get(Metric::SessionsDiscovered)
    );
    // Either pass considered every path, listed or not.
    for report in [&none_report, &report] {
        for path in [
            "sessions/+w+app/a.jsonl",
            "sessions/+w+other/b.jsonl",
            "agent.db",
            "sessions/+w+new/new.jsonl",
            "notes.txt",
        ] {
            assert!(report.considered(&BY_NAME, path), "{path}");
        }
    }
}

#[test]
fn case_07_a_child_comes_with_its_root_and_only_with_it() {
    let world = World::new();
    let root = world.session("root", "/w/app", "root body");
    let kid = world.child("kid", "root", "/w/app", "kid body");
    // Another tree, not taken in: its root, a child in its folder, and a
    // child whose transcript sits at the top under its own name.
    let other = world.session("other", "/w/app", "other body");
    let other_kid = world.child("other-kid", "other", "/w/app", "other kid body");
    let loose = "sessions/+w+app/loose.jsonl";
    world.write(
        loose,
        &[
            opening("loose", None, Some("other")),
            message("loose", "loose body"),
        ],
    );
    let locked = Locked::new(&world.root, &[&other, &other_kid]);

    let mut run = Run::new();
    // Both of those children are named. A child goes where its root goes.
    let opts = world.options(taking_in(&[], &["root", "other-kid", "loose"]));
    let (report, files) = run.ingest(&world, &BY_NAME, &opts).unwrap();
    drop(locked);

    assert_eq!(paths(&files), BTreeSet::from([root.as_str(), kid.as_str()]));
    assert_eq!(run.natives(), natives(&["kid", "root"]));
    assert_eq!(
        report.selected,
        BTreeMap::from([("root".to_owned(), world.id("root"))])
    );
    let row = queries::session(run.store.conn(), &world.id("kid"))
        .unwrap()
        .unwrap();
    assert_eq!(row.parent_session_id, Some(world.id("root")));
    // `loose` was opened, by its own name. Its root is not taken in, so
    // nothing of it is kept, and no row is left to stand in for that root.
    assert_eq!(report.files_skimmed, 3);
    assert_eq!(report.files_mismatched, 0);
    assert_eq!(
        report.excluded_sessions,
        ids_of(&world, &["loose", "other"])
    );
    assert_eq!(
        run.journaled_sessions(),
        BTreeSet::from(["kid".to_owned(), "root".to_owned()])
    );
    // `other-kid` owns no path: its transcript is its root's to pick.
    assert_eq!(report.sessions_not_found, 1);
    let text = run.ledger_text();
    assert!(text.contains("kid body"));
    assert!(!text.contains("loose body") && !text.contains("other"));
}

#[test]
fn a_named_child_of_a_root_not_taken_in_opens_nothing_of_its_tree() {
    let world = World::new();
    // `top` is not taken in. Its child `mid` is named, and `mid`'s own child
    // `low` sits in a folder of `mid`'s name.
    let top = world.session("top", "/w/app", "top body");
    let mid = world.child("mid", "top", "/w/app", "mid body");
    let low = world.child("low", "mid", "/w/app", "low body");
    let locked = Locked::new(&world.root, &[&top, &mid, &low]);
    a_whole_read_fails(&world, &BY_NAME, &locked);

    let mut run = Run::new();
    let opts = world.options(taking_in(&[], &["mid"]));
    let (report, files) = run.ingest(&world, &BY_NAME, &opts).unwrap();
    drop(locked);

    // By the names, `mid`'s root is `top`: nothing of that tree is opened,
    // and nothing of it is kept.
    assert!(files.is_empty());
    assert_eq!((report.files_matched, report.files_skimmed), (0, 0));
    assert!(run.natives().is_empty());
    assert!(report.selected.is_empty());
    assert_eq!(report.sessions_not_found, 1);
    assert!(!run.ledger_text().contains("low body"));
}

#[test]
fn case_13_a_file_picked_by_project_must_report_a_folder_under_it() {
    let world = World::new();
    let at = |native: &str, cwd: Option<&str>, body: &str| {
        // Every one sits in the taken-in project's folder by its name.
        let relative = format!("sessions/+w+app/{native}.jsonl");
        world.write(
            &relative,
            &[opening(native, cwd, None), message(native, body)],
        );
    };
    at("inside", Some("/w/app"), "inside body");
    at("deeper", Some("/w/app/sub"), "deeper body");
    // Its content reports a folder outside the project.
    at("moved", Some("/elsewhere"), "moved body");
    // Its content reports no folder: nothing against its name, and no folder
    // recorded for a project to select it by.
    at("silent", None, "silent body");
    // Named as well: its folder is not what it was opened for.
    at("named", Some("/elsewhere"), "named body");

    let mut run = Run::new();
    let opts = world.options(taking_in(&["/w/app"], &["named"]));
    let (report, _) = run.ingest(&world, &BY_NAME, &opts).unwrap();

    assert_eq!(report.files_skimmed, 5);
    assert_eq!(report.files_mismatched, 1);
    assert_eq!(report.selection_notes(KIND).len(), 1);
    assert_eq!(run.natives(), natives(&["deeper", "inside", "named"]));
    assert_eq!(selected(&report), ["deeper", "inside", "named"]);
    assert_eq!(
        report.excluded_sessions,
        ids_of(&world, &["moved", "silent"])
    );
    let text = run.ledger_text();
    assert!(!text.contains("moved body") && !text.contains("silent body"));
    // A transcript refused with its session was not considered. One whose
    // session the selection did not keep was: the pass read it, and refused
    // nothing of what it held.
    assert!(!report.considered(&BY_NAME, "sessions/+w+app/moved.jsonl"));
    assert!(report.considered(&BY_NAME, "sessions/+w+app/silent.jsonl"));
    assert!(report.considered(&BY_NAME, "sessions/+w+app/inside.jsonl"));
}

#[test]
fn case_14_a_whole_pass_keeps_what_its_source_selects_internal_sources_included() {
    let world = World::new();
    world.session("keep", "/w/keep", "keep body");
    world.session("drop", "/w/drop", "drop body");
    // Sources kept for the ledger alone. One hangs under each session; two
    // hang under nothing.
    world.internal("keep-aux", Some("keep"), "/w/keep", "keep aux body");
    world.internal("drop-aux", Some("drop"), "/w/drop", "drop aux body");
    world.internal("lone-keep", None, "/w/keep", "lone keep body");
    world.internal("lone-drop", None, "/w/drop", "lone drop body");

    // The whole root, less a folder.
    let mut run = Run::new();
    let opts = world.options(source(None, filter(&["/w/drop"], &[])));
    let (report, files) = run.ingest(&world, &BY_NAME, &opts).unwrap();

    assert_eq!(report.files_skimmed, 6);
    assert_eq!(files.len(), 3);
    assert_eq!(run.natives(), natives(&["keep"]));
    assert_eq!(selected(&report), ["keep"]);
    assert_eq!(
        report.excluded_sessions,
        ids_of(&world, &["drop", "drop-aux", "lone-drop"])
    );
    // An internal source is captured raw with what it hangs under, and not
    // otherwise: nothing of an unselected session reaches the ledger.
    let text = run.ledger_text();
    for kept in ["keep body", "keep aux body", "lone keep body"] {
        assert!(text.contains(kept), "{kept}");
    }
    for withheld in ["drop body", "drop aux body", "lone drop body"] {
        assert!(!text.contains(withheld), "{withheld}");
    }
    // A pass that read its whole root considered every path, those of the
    // sessions it did not keep among them.
    for path in [
        "sessions/+w+keep/keep.jsonl",
        "sessions/+w+drop/drop.jsonl",
        "sessions/+w+new/new.jsonl",
    ] {
        assert!(report.considered(&BY_NAME, path), "{path}");
    }

    // The same by session id.
    let mut by_id = Run::new();
    let opts = world.options(source(None, filter(&[], &["keep", "lone-keep"])));
    let (report, _) = by_id.ingest(&world, &BY_NAME, &opts).unwrap();
    assert_eq!(by_id.natives(), natives(&["drop"]));
    assert_eq!(
        report.excluded_sessions,
        ids_of(&world, &["keep", "keep-aux", "lone-keep"])
    );
    let text = by_id.ledger_text();
    for kept in ["drop body", "drop aux body", "lone drop body"] {
        assert!(text.contains(kept), "{kept}");
    }
    for withheld in ["keep body", "keep aux body", "lone keep body"] {
        assert!(!text.contains(withheld), "{withheld}");
    }
}

#[test]
fn case_15_a_held_session_the_pass_did_not_pick_is_left_as_it_is() {
    let world = World::new();
    let a = world.session("a", "/w/app", "alpha body");
    let b = world.session("b", "/w/app", "beta body");
    let mut run = Run::new();
    run.ingest(&world, &BY_NAME, &plain()).unwrap();

    let id = world.id("b");
    let held = |run: &Run| {
        let cursor = queries::cursor_state(run.store.conn(), &world.runtime.id, &b)
            .unwrap()
            .unwrap();
        (
            identity(run, &id),
            cursor.checkpoint,
            cursor.active_generation,
            cursor.highest_generation,
            cursor.session_id,
        )
    };
    let before = held(&run);
    assert_eq!(before.0.1.stream_state, StreamState::Indexed);

    // The source now takes in `a` alone. `b` grows meanwhile, and is not
    // opened.
    let mut grown = std::fs::read(world.root.join(&b)).unwrap();
    grown.extend_from_slice(b"{\"type\":\"message\",\"id\":\"b-2\",\"body\":\"beta grows\"}\n");
    std::fs::write(world.root.join(&b), grown).unwrap();
    let locked = Locked::new(&world.root, &[&b]);
    let opts = world.options(taking_in(&[], &["a"]));
    let (report, files) = run.ingest(&world, &BY_NAME, &opts).unwrap();
    drop(locked);

    // Its rows, its cursor and its readiness are untouched, and no field of
    // the report names it.
    assert_eq!(held(&run), before);
    assert_eq!(run.natives(), natives(&["a", "b"]));
    assert!(!paths(&files).contains(b.as_str()));
    assert!(report.excluded_sessions.is_empty());
    assert_eq!(selected(&report), ["a"]);
    assert_eq!((report.files_mismatched, report.sessions_not_found), (0, 0));
    assert_eq!((report.files_matched, report.files_skimmed), (1, 1));
    assert!(!run.ledger_text().contains("beta grows"));
    // The report says the pass did not consider `b`'s path. It considered
    // `a`'s, and the paths of `a`'s that its names admit and the walk did not
    // list: under another folder, and in `a`'s own tree.
    assert!(!report.considered(&BY_NAME, &b));
    assert!(report.considered(&BY_NAME, &a));
    assert!(report.considered(&BY_NAME, "sessions/+w+moved/a.jsonl"));
    assert!(report.considered(&BY_NAME, "sessions/+w+app/a/later.jsonl"));
}

#[test]
fn a_file_that_names_no_session_keeps_its_fact_only_where_the_source_selects_it() {
    let world = World::new();
    world.session("keep", "/w/keep", "keep body");
    world.note("keep", Some("/w/keep"), "/w/keep");
    world.note("drop", Some("/w/drop"), "/w/drop");
    world.note("bare", None, "/w/keep");

    // No selection: every such fact is kept, as always.
    let mut none = Run::new();
    let (report, _) = none.ingest(&world, &BY_NAME, &plain()).unwrap();
    assert_eq!(notes(&none), ["note-bare", "note-drop", "note-keep"]);
    assert_eq!(report.files_unidentified, 3);

    // The whole root less a folder: the fact from that folder is dropped.
    let mut less = Run::new();
    let opts = world.options(source(None, filter(&["/w/drop"], &[])));
    let (report, _) = less.ingest(&world, &BY_NAME, &opts).unwrap();
    assert_eq!(notes(&less), ["note-bare", "note-keep"]);
    assert_eq!(report.files_unidentified, 3);
    assert!(!less.ledger_text().contains("note-drop"));

    // A project, read while another source reads the root whole: only a fact
    // whose own source reports a folder under the project.
    let mut by_project = Run::new();
    let opts = world.options(EffectiveSelection {
        own: SourceFilters {
            include: Some(filter(&["/w/keep"], &[])),
            exclude: FilterSet::default(),
        },
        shadowed_by: Vec::new(),
        root_read_whole: true,
    });
    by_project.ingest(&world, &BY_NAME, &opts).unwrap();
    assert_eq!(notes(&by_project), ["note-keep"]);
    assert_eq!(by_project.natives(), natives(&["keep"]));

    // Sessions alone: no id can show such a fact selected.
    let mut by_session = Run::new();
    let opts = world.options(taking_in(&[], &["keep", "note-keep", "note-bare"]));
    let (report, _) = by_session.ingest(&world, &BY_NAME, &opts).unwrap();
    assert!(notes(&by_session).is_empty());
    assert_eq!(by_session.natives(), natives(&["keep"]));
    assert_eq!((report.files_skimmed, report.files_unidentified), (3, 2));
    assert!(!by_session.ledger_text().contains("note-"));
}

#[test]
fn a_withheld_session_has_its_interrupted_capture_retired() {
    let world = World::new();
    world.session("kept", "/w/app", "kept body");
    world.session("dropped", "/w/app", "dropped body");
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open_progressive(&dir.path().join("projection.sqlite")).unwrap();
    let instrument = Instrument::new();
    let meta = |store: &mut Store, opts: &IngestOptions| {
        meta_ingest_into(
            &BY_NAME,
            &world.runtime,
            &world.root,
            store,
            opts,
            &instrument,
            None,
        )
        .unwrap()
    };

    // A first load reads one session to its end and stops inside the other.
    let (_, files) = meta(&mut store, &plain());
    let (kept, dropped): (Vec<SessionFile>, Vec<SessionFile>) = files
        .into_iter()
        .partition(|file| file.native_session_id == "kept");
    stream_backfill_into(
        &BY_NAME,
        &world.runtime,
        &world.root,
        &mut store,
        &kept,
        &plain(),
        &instrument,
        None,
    )
    .unwrap();
    reserve_unsealed_generation(
        &BY_NAME,
        &world.runtime,
        &mut store,
        &dropped[0],
        3,
        &instrument,
    )
    .unwrap();
    assert_eq!(
        queries::incomplete_cursors(store.conn(), &world.runtime.id)
            .unwrap()
            .len(),
        1
    );
    // The interrupted source holds the load open.
    assert!(store.finish_progressive_load().is_err());

    // A pass whose source selects that session leaves it interrupted.
    let (report, _) = meta(
        &mut store,
        &world.options(taking_in(&[], &["kept", "dropped"])),
    );
    assert!(report.excluded_sessions.is_empty());
    assert!(store.finish_progressive_load().is_err());

    // A pass whose source leaves it out withholds it, and retires its
    // capture: nothing waits for it any longer.
    let (report, files) = meta(
        &mut store,
        &world.options(source(None, filter(&[], &["dropped"]))),
    );
    assert_eq!(report.excluded_sessions, ids_of(&world, &["dropped"]));
    assert_eq!(files.len(), 1);
    store.finish_progressive_load().unwrap();
    // Its history stays.
    let mut held: Vec<_> = queries::all_sessions(store.conn())
        .unwrap()
        .into_iter()
        .map(|row| row.native_session_id)
        .collect();
    held.sort();
    assert_eq!(held, natives(&["dropped", "kept"]));
}

#[test]
fn a_withheld_session_leaves_no_placeholder_is_not_discovered_and_has_its_capture_retired() {
    let world = World::new();
    world.session("root", "/w/app", "root body");
    let other = world.session("other", "/w/app", "other body");
    // A child kept under its own name, which hangs under `other`.
    let loose = "sessions/+w+app/loose.jsonl";
    world.write(
        loose,
        &[
            opening("loose", None, Some("other")),
            message("loose", "loose body"),
        ],
    );
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open_progressive(&dir.path().join("projection.sqlite")).unwrap();
    let first = Instrument::new();

    // A first load reads `root` and `other` to their ends and stops inside
    // `loose`.
    let (_, files) = meta_ingest_into(
        &BY_NAME,
        &world.runtime,
        &world.root,
        &mut store,
        &plain(),
        &first,
        None,
    )
    .unwrap();
    let (ended, interrupted): (Vec<SessionFile>, Vec<SessionFile>) = files
        .into_iter()
        .partition(|file| file.native_session_id != "loose");
    stream_backfill_into(
        &BY_NAME,
        &world.runtime,
        &world.root,
        &mut store,
        &ended,
        &plain(),
        &first,
        None,
    )
    .unwrap();
    reserve_unsealed_generation(
        &BY_NAME,
        &world.runtime,
        &mut store,
        &interrupted[0],
        3,
        &first,
    )
    .unwrap();
    assert!(store.finish_progressive_load().is_err());

    // The source now takes in `root` and `loose` by id. `loose` is opened by
    // its own name; the session it hangs under is not taken in, and is not
    // opened.
    let locked = Locked::new(&world.root, &[&other]);
    let ledger_dir = dir.path().join("ledger");
    let mut ledger = Ledger::open(&ledger_dir).unwrap();
    let counted = Instrument::new();
    let (report, files) = meta_ingest_into(
        &BY_NAME,
        &world.runtime,
        &world.root,
        &mut store,
        &world.options(taking_in(&[], &["root", "loose"])),
        &counted,
        Some(&mut ledger),
    )
    .unwrap();
    ledger.flush().unwrap();
    drop(locked);

    assert_eq!(report.files_skimmed, 2);
    assert_eq!(
        report.excluded_sessions,
        ids_of(&world, &["loose", "other"])
    );
    assert_eq!(selected(&report), ["root"]);
    assert_eq!(paths(&files).len(), 1);
    // No row of this pass stands in for the session `loose` hangs under: the
    // journaled batch names `root` alone.
    let mut journaled = BTreeSet::new();
    for entry in scan_ledger(&ledger_dir).unwrap().entries {
        if let LedgerEntry::Meta { payload, .. } = entry {
            for op in LedgerMetadata::decode(&payload).unwrap().ops {
                if let IngestOp::SessionMeta(row) = op {
                    journaled.insert(row.native_session_id);
                }
            }
        }
    }
    assert_eq!(journaled, BTreeSet::from(["root".to_owned()]));
    // Only what the pass keeps is counted as discovered.
    assert_eq!(counted.snapshot().get(Metric::SessionsDiscovered), 1);
    // The withheld session's interrupted capture is retired: nothing waits
    // for it any longer, and its history stays.
    store.finish_progressive_load().unwrap();
    assert!(
        queries::session(store.conn(), &world.id("loose"))
            .unwrap()
            .is_some()
    );
}

#[test]
fn case_08_a_recheck_under_a_selection_rereads_only_its_own_source() {
    let world = World::new();
    let a = world.session("a", "/w/app", "alpha body");
    let kid = world.child("kid", "a", "/w/app", "kid body");
    let b = world.session("b", "/w/other", "beta body");
    let only = |files: &[SessionFile], path: &str| -> Vec<SessionFile> {
        files
            .iter()
            .filter(|file| file.relative_path == path)
            .cloned()
            .collect()
    };

    // `b`'s source as a whole read rosters it, taken while it can be read.
    let (_, every) = Run::new().meta(&world, &BY_NAME, &plain()).unwrap();
    let b_source = only(&every, &b);
    assert_eq!(b_source.len(), 1);

    // A pass that takes in `a` by id.
    let mut run = Run::new();
    let opts = world.options(taking_in(&[], &["a"]));
    let (mut report, files) = run.meta(&world, &BY_NAME, &opts).unwrap();
    assert_eq!(paths(&files), BTreeSet::from([a.as_str(), kid.as_str()]));
    let candidate = only(&files, &a);
    let sources = &mut report.admission_sources;

    // Every other file is closed: the recheck reads `a`'s own source alone.
    let locked = Locked::new(&world.root, &[&kid, &b]);
    let before = run.skimmed();
    let check = sources
        .recheck(
            &BY_NAME,
            &world.runtime,
            &world.root,
            &mut run.store,
            &candidate,
            &opts,
            &run.instrument,
        )
        .unwrap();
    assert_eq!(paths(&check.files), BTreeSet::from([a.as_str()]));
    assert!(check.excluded_sessions.is_empty());
    assert!(!check.requires_admission);
    assert_eq!(run.skimmed() - before, 1);

    // A source the names never picked, handed to the recheck (as a sighting
    // hands one in), is not read: nothing is admitted, withheld or left to
    // a full admission.
    let before = run.skimmed();
    let check = sources
        .recheck(
            &BY_NAME,
            &world.runtime,
            &world.root,
            &mut run.store,
            &b_source,
            &opts,
            &run.instrument,
        )
        .unwrap();
    assert!(check.files.is_empty());
    assert!(check.excluded_sessions.is_empty());
    assert!(!check.requires_admission);
    assert_eq!(run.skimmed(), before);

    // A runtime with no selection admits nothing at a recheck, and reads
    // nothing to say so. With no selection and no folder policy at all, a
    // recheck reads nothing and admits what it was given.
    let everything = Locked::new(&world.root, &[&a]);
    let nothing = IngestOptions {
        selections: Some(Arc::new(Selections::default())),
        ..plain()
    };
    for (opts, admitted) in [(&nothing, 0), (&plain(), 1)] {
        let check = sources
            .recheck(
                &BY_NAME,
                &world.runtime,
                &world.root,
                &mut run.store,
                &candidate,
                opts,
                &run.instrument,
            )
            .unwrap();
        assert_eq!(check.files.len(), admitted);
        assert!(check.excluded_sessions.is_empty() && !check.requires_admission);
    }
    drop(everything);
    drop(locked);

    // `a`'s file now holds another session's content: refused at the
    // recheck as at the inventory, and left to a full admission.
    let original = std::fs::read(world.root.join(&a)).unwrap();
    world.write(
        &a,
        &[
            opening("c", Some("/w/app"), None),
            message("c", "gamma body"),
        ],
    );
    let locked = Locked::new(&world.root, &[&kid, &b]);
    let check = sources
        .recheck(
            &BY_NAME,
            &world.runtime,
            &world.root,
            &mut run.store,
            &candidate,
            &opts,
            &run.instrument,
        )
        .unwrap();
    drop(locked);
    assert!(check.files.is_empty());
    assert!(check.requires_admission);
    assert!(check.excluded_sessions.contains(&world.id("c")));
    std::fs::write(world.root.join(&a), original).unwrap();

    // A whole pass less a folder: a source whose content now reports that
    // folder is withheld at the recheck, with what hangs under it, and only
    // its own source is read.
    let mut whole = Run::new();
    let opts = world.options(source(None, filter(&["/w/moved"], &[])));
    let (mut report, files) = whole.meta(&world, &BY_NAME, &opts).unwrap();
    assert_eq!(paths(&files).len(), 3);
    let candidate = only(&files, &a);
    world.write(
        &a,
        &[
            opening("a", Some("/w/moved"), None),
            message("a", "alpha body"),
        ],
    );
    let locked = Locked::new(&world.root, &[&kid, &b]);
    let before = whole.skimmed();
    let check = report
        .admission_sources
        .recheck(
            &BY_NAME,
            &world.runtime,
            &world.root,
            &mut whole.store,
            &candidate,
            &opts,
            &whole.instrument,
        )
        .unwrap();
    drop(locked);
    assert!(check.files.is_empty());
    assert_eq!(check.excluded_sessions, ids_of(&world, &["a", "kid"]));
    assert!(!check.requires_admission);
    assert_eq!(whole.skimmed() - before, 1);
}

#[test]
fn a_recheck_refuses_a_rewritten_transcript_alone_and_keeps_the_session_it_names() {
    let world = World::new();
    let a = world.session("a", "/w/app", "alpha body");
    let s = world.session("s", "/w/app", "sigma body");
    let mut run = Run::new();
    let opts = world.options(taking_in(&[], &["a", "s"]));
    let (mut report, files) = run.meta(&world, &BY_NAME, &opts).unwrap();
    assert_eq!(paths(&files), BTreeSet::from([a.as_str(), s.as_str()]));

    // `s`'s transcript is written over with a copy of `a`'s. One recheck
    // re-reads both: `a`'s own source, and the file named for `s` that now
    // holds `a`.
    std::fs::copy(world.root.join(&a), world.root.join(&s)).unwrap();
    let before = run.skimmed();
    let check = report
        .admission_sources
        .recheck(
            &BY_NAME,
            &world.runtime,
            &world.root,
            &mut run.store,
            &files,
            &opts,
            &run.instrument,
        )
        .unwrap();
    assert_eq!(run.skimmed() - before, 2);
    // The copy is refused alone, and its source changed identity: it is not
    // among the check's files, and a full admission must settle it. `a`,
    // whose own source verified, is withheld from nothing and stays.
    assert_eq!(paths(&check.files), BTreeSet::from([a.as_str()]));
    assert!(check.requires_admission);
    assert!(
        check.excluded_sessions.is_empty(),
        "{:?}",
        check.excluded_sessions
    );
}

/// Codex's agent, giving two answers Codex's own adapter does not give yet:
/// whose a rollout is, from its name (`rollout-<time>-<thread>[_<source>]`),
/// and, when `source_ids`, the source id that name carries.
///
/// Codex holds a rollout's header to its file's name. With `headers_named`
/// false the agent does not: a header is read as Codex reads one named for
/// the thread its record holds, and keeps the source id its own name carries.
struct NamedRollouts {
    source_ids: bool,
    headers_named: bool,
}

/// A rollout's thread and source id, from its name.
fn rollout_ids(relative_path: &str) -> Option<(String, String)> {
    let location = CodexAdapter.transcript_location(relative_path)?;
    let name = location.logical_path.rsplit('/').next()?;
    let ids = name
        .strip_prefix("rollout-")?
        .get(20..)?
        .strip_suffix(".jsonl")?;
    let (thread, source) = ids.split_once('_').unwrap_or((ids, ids));
    Some((thread.to_owned(), source.to_owned()))
}

impl AgentAdapter for NamedRollouts {
    fn named_path(&self, relative_path: &str) -> Option<NamedPath> {
        let (thread, _) = rollout_ids(relative_path)?;
        Some(NamedPath {
            owner: thread.clone(),
            session: Some(thread),
            confirm: false,
        })
    }

    fn transcript_source_id(&self, relative_path: &str) -> Option<String> {
        self.source_ids
            .then(|| rollout_ids(relative_path).map(|(_, source)| source))
            .flatten()
    }

    // Everything else is Codex's own.
    fn transcript_record_index(&self, record: &[u8]) -> Option<u64> {
        CodexAdapter.transcript_record_index(record)
    }

    fn transcript_header(
        &self,
        path: &str,
        first: &[u8],
    ) -> Result<Option<rosetta_adapter_support::transcripts::TranscriptHeader>, String> {
        if self.headers_named {
            return CodexAdapter.transcript_header(path, first);
        }
        let (Some((_, source)), Some(location)) =
            (rollout_ids(path), CodexAdapter.transcript_location(path))
        else {
            return CodexAdapter.transcript_header(path, first);
        };
        let record: Value = serde_json::from_slice(first).map_err(|error| error.to_string())?;
        let Some(thread) = record["payload"]["id"].as_str() else {
            return CodexAdapter.transcript_header(path, first);
        };
        // `rollout-<time>-` is 28 bytes: the name the record's own thread gives.
        let (folder, name) = location
            .logical_path
            .rsplit_once('/')
            .ok_or("a rollout without a folder")?;
        let renamed = format!(
            "{folder}/{}{thread}.jsonl",
            name.get(..28).unwrap_or_default()
        );
        Ok(CodexAdapter
            .transcript_header(&renamed, first)?
            .map(|mut header| {
                header.source_id = source;
                header
            }))
    }

    fn snapshot_is_metadata_only(&self, stream: &str) -> bool {
        CodexAdapter.snapshot_is_metadata_only(stream)
    }

    fn transcript_selection(
        &self,
        stream: &str,
        row: &Value,
    ) -> Option<rosetta_adapter_support::transcripts::TranscriptSelection> {
        CodexAdapter.transcript_selection(stream, row)
    }

    fn transcript_location(
        &self,
        path: &str,
    ) -> Option<rosetta_adapter_support::adapter::TranscriptLocation> {
        CodexAdapter.transcript_location(path)
    }

    fn kind(&self) -> &'static str {
        CodexAdapter.kind()
    }

    fn layout(&self) -> &GroundTruthDoc {
        CodexAdapter.layout()
    }

    fn stream_driver(&self, stream_id: &str) -> Option<StreamDriver> {
        CodexAdapter.stream_driver(stream_id)
    }

    fn census_session_streams(&self) -> Option<&'static [&'static str]> {
        CodexAdapter.census_session_streams()
    }

    fn cold_admission(&self) -> rosetta_adapter_support::ColdAdmission {
        CodexAdapter.cold_admission()
    }

    fn normalizer_version(&self) -> u32 {
        CodexAdapter.normalizer_version()
    }

    fn html_artifact_hints(
        &self,
        ctx: &NormalizeCtx,
        publication: &rosetta_core::html_artifacts::HtmlArtifactPublication,
        data_root: &str,
    ) -> rosetta_adapter_support::html_artifacts::CaptureHints {
        CodexAdapter.html_artifact_hints(ctx, publication, data_root)
    }

    fn html_artifact_record(&self, record: &[u8], path: &str) -> Option<Vec<u8>> {
        CodexAdapter.html_artifact_record(record, path)
    }

    fn snapshot_plan(&self, stream_id: &str) -> Option<SnapshotPlan> {
        CodexAdapter.snapshot_plan(stream_id)
    }

    fn snapshot_session(&self, stream_id: &str, row: &Value) -> SkimResult {
        CodexAdapter.snapshot_session(stream_id, row)
    }

    fn init_state(&self) -> Option<Box<dyn std::any::Any + Send>> {
        CodexAdapter.init_state()
    }

    fn checkpoint_state(
        &self,
        state: Option<&(dyn std::any::Any + Send)>,
    ) -> Result<Option<Value>, String> {
        CodexAdapter.checkpoint_state(state)
    }

    fn restore_state(
        &self,
        checkpoint: Option<&Value>,
    ) -> Result<Option<Box<dyn std::any::Any + Send>>, String> {
        CodexAdapter.restore_state(checkpoint)
    }

    fn skim(&self, stream_id: &str, stat: &FileStat, head: &[u8], tail: &[u8]) -> SkimResult {
        CodexAdapter.skim(stream_id, stat, head, tail)
    }

    fn wants_skim_fallback(&self, stream_id: &str, skim: &SkimResult) -> bool {
        CodexAdapter.wants_skim_fallback(stream_id, skim)
    }

    fn absorb_skim_fallback_record(
        &self,
        stream_id: &str,
        record: &[u8],
        skim: &mut SkimResult,
    ) -> bool {
        CodexAdapter.absorb_skim_fallback_record(stream_id, record, skim)
    }

    fn ingest_line(&self, ctx: &mut NormalizeCtx, stream_id: &str, line: &[u8]) -> LineOutcome {
        CodexAdapter.ingest_line(ctx, stream_id, line)
    }
}

fn rollout_line(value: Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(&value).unwrap();
    bytes.push(b'\n');
    bytes
}

/// A rollout's opening record; with `base`, it continues that rollout's
/// history up to (ordinal, byte offset).
fn rollout_header(thread: &str, base: Option<(&str, u64, u64)>) -> Vec<u8> {
    let mut payload = json!({"id": thread, "timestamp": "2026-11-01T12:00:00Z",
        "cwd": "/w/app", "originator": "codex_cli", "cli_version": "0.167.2",
        "source": "cli", "model_provider": "openai", "history_mode": "paginated"});
    if let Some((source, end, offset)) = base {
        payload["history_base"] =
            json!({"thread_id": source, "end_ordinal_exclusive": end, "end_byte_offset": offset});
    }
    rollout_line(json!({"timestamp": "2026-11-01T12:00:00Z",
        "ordinal": base.map_or(0, |base| base.1), "type": "session_meta", "payload": payload}))
}

fn rollout_message(ordinal: u64, text: &str) -> Vec<u8> {
    rollout_line(
        json!({"timestamp": "2026-11-01T12:00:01Z", "ordinal": ordinal,
        "type": "response_item", "payload": {"type": "message", "role": "assistant",
        "content": [{"type": "output_text", "text": text}]}}),
    )
}

#[test]
fn case_16_a_base_transcript_outside_the_pick_is_found_by_name_and_read_to_its_first_record() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join(".codex");
    let runtime = RuntimeRow {
        id: ids::runtime_id("codex", "~/.codex"),
        kind: "codex".into(),
        data_root: "~/.codex".into(),
        enabled: true,
        account: None,
        config: None,
        skills: None,
        versions_seen: None,
        discovered_at: 0,
        label: None,
        provenance: Default::default(),
    };
    let child_id = ids::session_id(&runtime.id, "child");
    let indexed = |run: &Run| {
        queries::session(run.store.conn(), &child_id)
            .unwrap()
            .is_some_and(|row| row.stream_state == StreamState::Indexed)
    };
    let rollout = |thread: &str, bytes: &[u8]| {
        let relative = format!("sessions/2026/11/01/rollout-2026-11-01T12-00-00-{thread}.jsonl");
        let path = root.join(&relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
        relative
    };
    // `child` continues `base` after its first message. Nobody takes `base`
    // in: its second message is past the cut, and no part of `child`.
    let first_cut = (rollout_header("base", None).len() + rollout_message(1, "first").len()) as u64;
    let base = rollout(
        "base",
        &[
            rollout_header("base", None),
            rollout_message(1, "first"),
            rollout_message(2, "past the cut"),
        ]
        .concat(),
    );
    rollout(
        "child",
        &[
            rollout_header("child", Some(("base", 2, first_cut))),
            rollout_message(3, "child own"),
        ]
        .concat(),
    );
    let other = rollout(
        "other",
        &[
            rollout_header("other", None),
            rollout_message(1, "other own"),
        ]
        .concat(),
    );
    let selections: Selections = [(runtime.id.clone(), Arc::new(taking_in(&[], &["child"])))]
        .into_iter()
        .collect();
    let opts = IngestOptions {
        audit_files_per_run: 0,
        selections: Some(Arc::new(selections)),
        ..IngestOptions::default()
    };
    let read = |adapter: &NamedRollouts| {
        let locked = Locked::new(&root, &[&other]);
        let mut run = Run::new();
        let (report, files) = meta_ingest_into(
            adapter,
            &runtime,
            &root,
            &mut run.store,
            &opts,
            &run.instrument,
            Some(&mut run.ledger),
        )
        .unwrap();
        stream_backfill_into(
            adapter,
            &runtime,
            &root,
            &mut run.store,
            &files,
            &opts,
            &run.instrument,
            Some(&mut run.ledger),
        )
        .unwrap();
        run.ledger.flush().unwrap();
        drop(locked);
        (run, report, files)
    };
    let texts = |run: &Run| -> Vec<String> {
        run.store
            .conn()
            .prepare("SELECT content FROM message WHERE session_id = ?1 ORDER BY ordinal")
            .unwrap()
            .query_map([&child_id], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };

    let (run, report, files) = read(&NamedRollouts {
        source_ids: true,
        headers_named: true,
    });
    // The base was found by its name and joined the child's history; it is
    // no session of its own, and nothing past its cut was read.
    assert_eq!(texts(&run), ["first", "child own"]);
    assert!(indexed(&run));
    assert_eq!(run.natives(), natives(&["child"]));
    assert_eq!(files.len(), 1);
    assert_eq!(report.files_skimmed, 1);
    assert_eq!(run.skimmed(), 1);
    assert_eq!(selected(&report), ["child"]);
    let text = run.ledger_text();
    assert!(text.contains("child own") && text.contains("first"));
    assert!(!text.contains("past the cut") && !text.contains("other own"));

    // Without the name's source id, the base is not looked for: the child's
    // history stays incomplete, as with a base that is missing, and nothing
    // else is opened in its place.
    let (run, report, _) = read(&NamedRollouts {
        source_ids: false,
        headers_named: true,
    });
    assert!(texts(&run).is_empty());
    assert!(!indexed(&run));
    assert_eq!(run.natives(), natives(&["child"]));
    assert_eq!(report.files_skimmed, 1);
    assert!(!run.ledger_text().contains("first"));

    // A base found by its name that cannot be opened ends the walk there,
    // as a missing one does: the picked session is admitted with its history
    // incomplete, and the pass goes on.
    let locked = Locked::new(&root, &[&base]);
    let (run, report, files) = read(&NamedRollouts {
        source_ids: true,
        headers_named: true,
    });
    if locked.enforced {
        assert!(texts(&run).is_empty());
        assert!(!indexed(&run));
        assert!(!run.ledger_text().contains("first"));
    }
    drop(locked);
    assert_eq!(run.natives(), natives(&["child"]));
    assert_eq!(files.len(), 1);
    assert_eq!(report.files_skimmed, 1);
    assert_eq!(selected(&report), ["child"]);
}

#[test]
fn a_held_transcript_the_pass_did_not_pick_is_not_taken_up_from_its_cursor() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join(".codex");
    let runtime = RuntimeRow {
        id: ids::runtime_id("codex", "~/.codex"),
        kind: "codex".into(),
        data_root: "~/.codex".into(),
        enabled: true,
        account: None,
        config: None,
        skills: None,
        versions_seen: None,
        discovered_at: 0,
        label: None,
        provenance: Default::default(),
    };
    let rollout = |thread: &str, text: &str| {
        let relative = format!("sessions/2026/11/01/rollout-2026-11-01T12-00-00-{thread}.jsonl");
        let path = root.join(&relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            [rollout_header(thread, None), rollout_message(1, text)].concat(),
        )
        .unwrap();
        relative
    };
    rollout("keep", "keep own");
    let held = rollout("held", "held own");
    let adapter = NamedRollouts {
        source_ids: true,
        headers_named: true,
    };
    let read = |run: &mut Run, opts: &IngestOptions| {
        let (report, files) = meta_ingest_into(
            &adapter,
            &runtime,
            &root,
            &mut run.store,
            opts,
            &run.instrument,
            Some(&mut run.ledger),
        )?;
        stream_backfill_into(
            &adapter,
            &runtime,
            &root,
            &mut run.store,
            &files,
            opts,
            &run.instrument,
            Some(&mut run.ledger),
        )?;
        run.ledger.flush()?;
        Ok::<_, PipelineError>((report, files))
    };

    // A whole read takes both rollouts in, each to its end: the store now
    // holds a cursor for `held`.
    let mut run = Run::new();
    let (_, files) = read(&mut run, &plain()).unwrap();
    assert_eq!(files.len(), 2);
    let source = files
        .iter()
        .find(|file| file.native_session_id == "held")
        .unwrap()
        .relative_path
        .clone();
    let id = ids::session_id(&runtime.id, "held");
    let state = |run: &Run| {
        let cursor = queries::cursor_state(run.store.conn(), &runtime.id, &source)
            .unwrap()
            .unwrap();
        (
            identity(run, &id),
            cursor.checkpoint,
            cursor.active_generation,
            cursor.highest_generation,
            cursor.session_id,
        )
    };
    let before = state(&run);
    assert_eq!(before.0.1.stream_state, StreamState::Indexed);

    // The source now takes in `keep` alone. `held` grows meanwhile and is
    // closed: a pass that took it back up from its cursor would fail.
    let mut grown = std::fs::read(root.join(&held)).unwrap();
    grown.extend_from_slice(&rollout_message(2, "held grows"));
    std::fs::write(root.join(&held), grown).unwrap();
    let selections: Selections = [(runtime.id.clone(), Arc::new(taking_in(&[], &["keep"])))]
        .into_iter()
        .collect();
    let opts = IngestOptions {
        audit_files_per_run: 0,
        selections: Some(Arc::new(selections)),
        ..IngestOptions::default()
    };
    let locked = Locked::new(&root, &[&held]);
    let result = read(&mut run, &opts);
    drop(locked);
    let (report, files) = result.unwrap();

    // Its rows, its cursor and its readiness are untouched, and no field of
    // the report names it.
    assert_eq!(state(&run), before);
    assert_eq!(
        files
            .iter()
            .map(|file| file.native_session_id.as_str())
            .collect::<Vec<_>>(),
        ["keep"]
    );
    assert_eq!(run.natives(), natives(&["held", "keep"]));
    assert!(report.excluded_sessions.is_empty());
    assert_eq!(selected(&report), ["keep"]);
    assert_eq!((report.files_mismatched, report.sessions_not_found), (0, 0));
    assert_eq!(report.files_skimmed, 1);
    assert!(!run.ledger_text().contains("held grows"));
}

/// The Codex runtime the rollout cases below read.
fn codex_runtime() -> RuntimeRow {
    RuntimeRow {
        id: ids::runtime_id("codex", "~/.codex"),
        kind: "codex".into(),
        data_root: "~/.codex".into(),
        enabled: true,
        account: None,
        config: None,
        skills: None,
        versions_seen: None,
        discovered_at: 0,
        label: None,
        provenance: Default::default(),
    }
}

/// A session's message texts, in order.
fn texts_of(run: &Run, session_id: &str) -> Vec<String> {
    run.store
        .conn()
        .prepare("SELECT content FROM message WHERE session_id = ?1 ORDER BY ordinal")
        .unwrap()
        .query_map([session_id], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn a_refused_rollout_lends_its_location_to_no_other_source() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join(".codex");
    let runtime = codex_runtime();
    let rollout = |name: &str, thread: &str, text: &str| {
        let relative = format!("sessions/2026/11/01/rollout-2026-11-01T12-00-00-{name}.jsonl");
        let path = root.join(&relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            [rollout_header(thread, None), rollout_message(1, text)].concat(),
        )
        .unwrap();
        relative
    };
    let keep = rollout("keep", "keep", "keep own");
    let other = rollout("other", "other", "other own");
    // Two rollouts whose content is not the thread their name gives, each
    // read right after a chosen session's own rollout: one holds `keep`'s
    // thread, the other a thread nobody chose.
    rollout("kstray", "keep", "first stray body");
    rollout("stray", "third", "second stray body");
    let adapter = NamedRollouts {
        source_ids: true,
        headers_named: true,
    };
    let selections: Selections = [(
        runtime.id.clone(),
        Arc::new(taking_in(&[], &["keep", "other", "kstray", "stray"])),
    )]
    .into_iter()
    .collect();
    let opts = IngestOptions {
        audit_files_per_run: 0,
        selections: Some(Arc::new(selections)),
        ..IngestOptions::default()
    };
    let mut run = Run::new();
    let (report, files) = meta_ingest_into(
        &adapter,
        &runtime,
        &root,
        &mut run.store,
        &opts,
        &run.instrument,
        Some(&mut run.ledger),
    )
    .unwrap();
    stream_backfill_into(
        &adapter,
        &runtime,
        &root,
        &mut run.store,
        &files,
        &opts,
        &run.instrument,
        Some(&mut run.ledger),
    )
    .unwrap();
    run.ledger.flush().unwrap();

    // Each chosen session is read from its own rollout, and holds its own
    // words alone.
    assert_eq!(
        texts_of(&run, &ids::session_id(&runtime.id, "keep")),
        ["keep own"]
    );
    assert_eq!(
        texts_of(&run, &ids::session_id(&runtime.id, "other")),
        ["other own"]
    );
    for file in &files {
        let input = format!("{:?}", file.input);
        assert!(
            input.contains(&format!("-{}.jsonl", file.native_session_id)),
            "{} reads {input}",
            file.native_session_id
        );
    }
    // Both strays are refused, and nothing of them is kept.
    assert_eq!(report.files_mismatched, 2);
    assert_eq!(
        paths(&files),
        BTreeSet::from([keep.as_str(), other.as_str()])
    );
    let text = run.ledger_text();
    assert!(!text.contains("first stray body") && !text.contains("second stray body"));
    assert!(!text.contains("-kstray.jsonl") && !text.contains("-stray.jsonl"));
    assert_eq!(selected(&report), ["keep", "other"]);
    assert_eq!(run.natives(), natives(&["keep", "other"]));

    // Nor is a refused rollout the base of another. A chosen rollout, `cont`,
    // continues the one its header names `kstray`. Codex's header check
    // already keeps the stray out (its name and its record name different
    // threads); an agent whose header is not held to its name would read the
    // stray's first record as that base, and its words into `cont`.
    let cut =
        (rollout_header("keep", None).len() + rollout_message(1, "first stray body").len()) as u64;
    let cont_path = "sessions/2026/11/01/rollout-2026-11-01T12-00-00-cont.jsonl";
    std::fs::write(
        root.join(cont_path),
        [
            rollout_header("cont", Some(("kstray", 2, cut))),
            rollout_message(3, "cont own"),
        ]
        .concat(),
    )
    .unwrap();
    let unchecked = NamedRollouts {
        source_ids: true,
        headers_named: false,
    };
    let selections: Selections = [(
        runtime.id.clone(),
        Arc::new(taking_in(
            &[],
            &["keep", "other", "kstray", "stray", "cont"],
        )),
    )]
    .into_iter()
    .collect();
    let opts = IngestOptions {
        selections: Some(Arc::new(selections)),
        ..opts
    };
    let mut run = Run::new();
    let (report, files) = meta_ingest_into(
        &unchecked,
        &runtime,
        &root,
        &mut run.store,
        &opts,
        &run.instrument,
        Some(&mut run.ledger),
    )
    .unwrap();
    stream_backfill_into(
        &unchecked,
        &runtime,
        &root,
        &mut run.store,
        &files,
        &opts,
        &run.instrument,
        Some(&mut run.ledger),
    )
    .unwrap();
    run.ledger.flush().unwrap();
    assert_eq!(report.files_mismatched, 2);
    // `cont`'s history stays incomplete, as with a base that is missing.
    assert!(texts_of(&run, &ids::session_id(&runtime.id, "cont")).is_empty());
    assert!(!run.ledger_text().contains("first stray body"));
}

#[test]
fn a_held_rollout_rewritten_for_another_thread_is_not_taken_back_up_from_its_cursor() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join(".codex");
    let runtime = codex_runtime();
    let relative = "sessions/2026/11/01/rollout-2026-11-01T12-00-00-good.jsonl";
    let write = |bytes: Vec<u8>| {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    };
    let adapter = NamedRollouts {
        source_ids: true,
        headers_named: true,
    };
    let read = |run: &mut Run, opts: &IngestOptions| {
        let (report, files) = meta_ingest_into(
            &adapter,
            &runtime,
            &root,
            &mut run.store,
            opts,
            &run.instrument,
            Some(&mut run.ledger),
        )?;
        stream_backfill_into(
            &adapter,
            &runtime,
            &root,
            &mut run.store,
            &files,
            opts,
            &run.instrument,
            Some(&mut run.ledger),
        )?;
        run.ledger.flush()?;
        Ok::<_, PipelineError>((report, files))
    };

    // A whole read takes `good` in to its end: the store holds its cursor.
    write([rollout_header("good", None), rollout_message(1, "shared")].concat());
    let mut run = Run::new();
    let (_, files) = read(&mut run, &plain()).unwrap();
    assert_eq!(paths(&files), BTreeSet::from([relative]));
    let id = ids::session_id(&runtime.id, "good");
    let state = |run: &Run| {
        let cursor = queries::cursor_state(run.store.conn(), &runtime.id, relative)
            .unwrap()
            .unwrap();
        (
            identity(run, &id),
            cursor.checkpoint,
            cursor.active_generation,
            cursor.highest_generation,
            cursor.session_id,
        )
    };
    let before = state(&run);
    assert_eq!(before.0.1.stream_state, StreamState::Indexed);

    // The same bytes but the thread id, then one record more: the rollout
    // named for `good` now holds another thread.
    write(
        [
            rollout_header("evil", None),
            rollout_message(1, "shared"),
            rollout_message(2, "secret words"),
        ]
        .concat(),
    );
    let selections: Selections = [(runtime.id.clone(), Arc::new(taking_in(&[], &["good"])))]
        .into_iter()
        .collect();
    let opts = IngestOptions {
        audit_files_per_run: 0,
        selections: Some(Arc::new(selections)),
        ..IngestOptions::default()
    };
    let (report, files) = read(&mut run, &opts).unwrap();

    // The rollout is refused and counted, and it does not come back from
    // `good`'s cursor: nothing is rostered, and `good` is as it was.
    assert!(paths(&files).is_empty(), "rostered: {:?}", paths(&files));
    assert_eq!(report.files_mismatched, 1);
    assert_eq!(state(&run), before);
    assert_eq!(texts_of(&run, &id), ["shared"]);
    assert!(report.selected.is_empty());
    assert_eq!(run.natives(), natives(&["good"]));
    assert!(texts_of(&run, &ids::session_id(&runtime.id, "evil")).is_empty());
    assert!(!run.ledger_text().contains("secret words"));
}
