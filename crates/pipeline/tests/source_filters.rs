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

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use rosetta_adapter_support::{
    AgentAdapter, FileStat, FolderIndex, GroundTruthDoc, LineOutcome, NamedPath, NormalizeCtx,
    ProjectTakeIn, SkimResult, SnapshotPlan, SnapshotQuery, StreamDriver,
};
use rosetta_capture::{Ledger, LedgerEntry, scan_ledger};
use rosetta_core::rows::{MessageKind, MessageRow, ProjectRow, RuntimeRow};
use rosetta_core::{IngestOp, ids};
use rosetta_pipeline::{
    CwdExclusions, EffectiveSelection, FilterSet, IngestOptions, Instrument, LedgerMetadata,
    MetaReport, Metric, PipelineError, Selections, SessionFile, SourceFilters, meta_ingest_into,
    stream_backfill_into,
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

    /// A shared database holding two sessions of its own.
    fn database(&self) -> String {
        let db = rusqlite::Connection::open(self.root.join("agent.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, cwd TEXT);
             CREATE TABLE messages (id INTEGER PRIMARY KEY, session TEXT, body TEXT);
             INSERT INTO sessions VALUES ('db-one', '/w/db'), ('db-two', '/w/db');
             INSERT INTO messages VALUES (1, 'db-one', 'database one'), (2, 'db-two', 'database two');",
        )
        .unwrap();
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
        meta_ingest_into(
            adapter,
            &world.runtime,
            &world.root,
            &mut self.store,
            opts,
            &self.instrument,
            Some(&mut self.ledger),
        )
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
        ["named: folders are not named by this agent; a take-in by project applies only \
          while its whole folder is read; sessions only"]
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
            std::fs::write(world.root.join("folders.json"), vec![b' '; 4 * 1024 * 1024 + 1])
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
    assert!(report.excluded_sessions.contains(&world.id("hidden")));
    assert!(!report.project_clause_skipped);
    assert!(!run.ledger_text().contains("left out"));
}

/// Kept for the cases that compare two projections.
#[allow(dead_code)]
fn rows_by_native(run: &Run) -> BTreeMap<String, rosetta_core::rows::SessionRow> {
    queries::all_sessions(run.store.conn())
        .unwrap()
        .into_iter()
        .map(|row| (row.native_session_id.clone(), row))
        .collect()
}
