//! OpenCode keeps its 1.x sessions in `session`/`message`/`part` and its 2.x
//! sessions in `session_v2`/`session_message`, in one database file: beside
//! the 1.x tables, or instead of them where a 2.x lineage renamed `session`.
//! The meta pass and the stream pass both read a database with the plan its
//! own tables pick (`AgentAdapter::snapshot_plan_for_tables`), through the
//! real adapter, end to end: a renamed lineage is read whole, a mixed one
//! reads its 2.x sessions and the rows written after the upgrade, and a 1.x
//! database reads exactly as through the 1.x plan, revision for revision.

use std::any::Any;
use std::collections::BTreeMap;
use std::path::PathBuf;

use rosetta_adapter_opencode::OpenCodeAdapter;
use rosetta_adapter_support::{
    AgentAdapter, FileStat, GroundTruthDoc, LineOutcome, NormalizeCtx, SkimResult, SnapshotPlan,
    StreamDriver,
};
use rosetta_core::ids;
use rosetta_core::rows::RuntimeRow;
use rosetta_pipeline::{
    IngestOptions, Instrument, MetaReport, Metric, PipeCheckpoint, SessionFile, StreamReport,
    discover, expand_data_root, meta_ingest_into, stream_backfill_into,
};
use rosetta_store::{Store, queries};
use serde_json::Value;
use tempfile::TempDir;

/// The 1.x tables the plans read, as the 1.18.22 schema dump declares them
/// (a copy of the adapter's own test schema; columns no plan selects are
/// omitted).
const V1_SCHEMA: &str = "
    CREATE TABLE session (
        id TEXT PRIMARY KEY, project_id TEXT NOT NULL, parent_id TEXT,
        slug TEXT NOT NULL, directory TEXT NOT NULL, title TEXT NOT NULL,
        version TEXT NOT NULL, time_created INTEGER NOT NULL,
        time_updated INTEGER NOT NULL
    );
    CREATE TABLE message (
        id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
        time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL,
        data TEXT NOT NULL
    );
    CREATE TABLE part (
        id TEXT PRIMARY KEY, message_id TEXT NOT NULL, session_id TEXT NOT NULL,
        time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL,
        data TEXT NOT NULL
    );";

/// The 1.x event log (`event` without `created`).
const V1_EVENT_SCHEMA: &str = "
    CREATE TABLE event (
        id TEXT PRIMARY KEY, aggregate_id TEXT NOT NULL, seq INTEGER NOT NULL,
        type TEXT NOT NULL, data TEXT NOT NULL
    );";

/// The 2.x tables; the split migration adds `event.created`.
const V2_SCHEMA: &str = "
    CREATE TABLE session_v2 (
        id TEXT PRIMARY KEY, project_id TEXT NOT NULL, parent_id TEXT,
        fork_session_id TEXT, fork_boundary TEXT, slug TEXT NOT NULL,
        directory TEXT NOT NULL, title TEXT, version TEXT NOT NULL,
        time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL
    );
    CREATE TABLE session_message (
        id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL,
        seq INTEGER NOT NULL, time_created INTEGER NOT NULL,
        time_updated INTEGER NOT NULL, data TEXT NOT NULL
    );
    CREATE TABLE event (
        id TEXT PRIMARY KEY, aggregate_id TEXT NOT NULL, seq INTEGER NOT NULL,
        created INTEGER NOT NULL DEFAULT 0, type TEXT NOT NULL, data TEXT NOT NULL
    );";

/// A 1.x user message with one text part.
fn v1_prompt(session: &str, message: &str, at: i64, text: &str) -> String {
    let data = serde_json::json!({
        "role": "user",
        "agent": "build",
        "model": {"providerID": "mock", "modelID": "mock-model"},
        "time": {"created": at}
    });
    let part = serde_json::json!({"type": "text", "text": text});
    format!(
        "INSERT INTO message VALUES ('{message}', '{session}', {at}, {at}, '{data}');
         INSERT INTO part VALUES ('{message}-p', '{message}', '{session}', {at}, {at}, '{part}');"
    )
}

/// A 2.x user `session_message` row.
fn v2_prompt(session: &str, message: &str, seq: i64, at: i64, text: &str) -> String {
    let data = serde_json::json!({"text": text, "time": {"created": at}});
    format!(
        "INSERT INTO session_message VALUES ('{message}', '{session}', 'user', {seq}, {at}, {at}, '{data}');"
    )
}

/// A temp home whose OpenCode data root holds one `opencode.db`.
struct Home {
    _home: TempDir,
    root: PathBuf,
    db: PathBuf,
    runtime: RuntimeRow,
}

fn home_with(schema_and_rows: &str) -> Home {
    let home = TempDir::new().unwrap();
    let root = expand_data_root(&OpenCodeAdapter.layout().data_root, home.path());
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(schema_and_rows).unwrap();
    drop(conn);
    // Written a while ago, not in the last second.
    let written = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    let file = std::fs::File::options().write(true).open(&db).unwrap();
    file.set_modified(written).unwrap();
    let discoveries = discover(
        &[&OpenCodeAdapter],
        home.path(),
        &IngestOptions::default(),
        &Instrument::new(),
    )
    .unwrap();
    assert!(
        discoveries[0].installed,
        "the database makes OpenCode installed"
    );
    let mut runtime = discoveries[0].runtime.clone();
    runtime.enabled = true;
    Home {
        _home: home,
        root,
        db,
        runtime,
    }
}

fn meta(
    adapter: &dyn AgentAdapter,
    home: &Home,
    store: &mut Store,
    opts: &IngestOptions,
    instrument: &Instrument,
) -> (MetaReport, Vec<SessionFile>) {
    meta_ingest_into(
        adapter,
        &home.runtime,
        &home.root,
        store,
        opts,
        instrument,
        None,
    )
    .unwrap_or_else(|error| panic!("the metadata pass failed: {error}"))
}

fn stream(
    adapter: &dyn AgentAdapter,
    home: &Home,
    store: &mut Store,
    files: &[SessionFile],
    opts: &IngestOptions,
    instrument: &Instrument,
) -> StreamReport {
    stream_backfill_into(
        adapter,
        &home.runtime,
        &home.root,
        store,
        files,
        opts,
        instrument,
        None,
    )
    .unwrap_or_else(|error| panic!("the stream pass failed: {error}"))
}

fn session_id(home: &Home, native: &str) -> String {
    ids::session_id(&home.runtime.id, native)
}

fn natives(files: &[SessionFile]) -> Vec<&str> {
    let mut natives: Vec<&str> = files
        .iter()
        .map(|file| file.native_session_id.as_str())
        .collect();
    natives.sort_unstable();
    natives
}

/// The sessions a search for one word lands in.
fn hits(store: &Store, word: &str) -> Vec<String> {
    queries::search(store.conn(), word, 10)
        .unwrap()
        .into_iter()
        .map(|hit| hit.session_id)
        .collect()
}

fn checkpoint(store: &Store, home: &Home, file: &SessionFile) -> (String, PipeCheckpoint) {
    let cursor = queries::cursor_state(store.conn(), &home.runtime.id, &file.relative_path)
        .unwrap()
        .unwrap_or_else(|| panic!("{} has a cursor", file.relative_path));
    let decoded = PipeCheckpoint::decode(&cursor.checkpoint)
        .unwrap_or_else(|| panic!("{} has a pipeline checkpoint", file.relative_path));
    (cursor.checkpoint, decoded)
}

#[test]
fn a_renamed_2x_lineage_is_admitted_and_its_messages_projected() {
    let home = home_with(&format!(
        "{V2_SCHEMA}
         INSERT INTO session_v2 VALUES ('root', 'p', NULL, NULL, NULL, 's', '/w/app', 'Renamed', '2.0.14', 1000, 3000);
         INSERT INTO session_v2 VALUES ('child', 'p', 'root', NULL, NULL, 's', '/w/app', 'Sub', '2.0.14', 1100, 3000);
         {}
         {}",
        v2_prompt("root", "m1", 0, 1200, "tlalocan renamed prompt"),
        v2_prompt("child", "m2", 0, 1300, "mictlan child prompt"),
    ));
    let mut store = Store::open_in_memory().unwrap();
    let opts = IngestOptions::default();
    let instrument = Instrument::new();

    let (report, files) = meta(&OpenCodeAdapter, &home, &mut store, &opts, &instrument);
    assert_eq!(report.sessions, 2);
    assert_eq!(natives(&files), ["child", "root"]);
    assert!(
        files
            .iter()
            .all(|file| file.relative_path.starts_with("opencode.db#"))
    );
    let child = queries::session(store.conn(), &session_id(&home, "child"))
        .unwrap()
        .expect("the 2.x child is listed");
    assert_eq!(child.native_session_id, "child");

    let streamed = stream(
        &OpenCodeAdapter,
        &home,
        &mut store,
        &files,
        &opts,
        &instrument,
    );
    assert_eq!(streamed.hard_errors, 0);
    assert_eq!(hits(&store, "tlalocan"), [session_id(&home, "root")]);
    assert_eq!(hits(&store, "mictlan"), [session_id(&home, "child")]);
    assert_eq!(
        queries::timeline_page(store.conn(), &session_id(&home, "root"), None, 50)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_mixed_database_reads_its_2x_sessions_and_the_rows_after_the_upgrade() {
    let home = home_with(&format!(
        "{V1_SCHEMA}
         {V2_SCHEMA}
         -- Imported: in both session tables. Its 1.x prompt, the import's
         -- mirror of it, and one prompt written after the upgrade.
         INSERT INTO session VALUES ('imported', 'p', NULL, 's', '/w/app', 'Old', '1.18.23', 1000, 2000);
         INSERT INTO session_v2 VALUES ('imported', 'p', NULL, NULL, NULL, 's', '/w/app', 'Old', '1.18.23', 1000, 5000);
         {}
         {}
         {}
         -- Not imported yet: 1.x only.
         INSERT INTO session VALUES ('legacy', 'p', NULL, 's', '/w/app', 'Legacy', '1.18.23', 1500, 2000);
         {}
         -- Born under 2.x.
         INSERT INTO session_v2 VALUES ('fresh', 'p', NULL, NULL, NULL, 's', '/w/app', 'Fresh', '2.0.14', 4000, 4500);
         {}",
        v1_prompt("imported", "m1", 1100, "chalchiuh before upgrade"),
        v2_prompt("imported", "m1", 0, 1100, "chalchiuh before upgrade"),
        v2_prompt("imported", "m2", 1, 4200, "xiuhcoatl after upgrade"),
        v1_prompt("legacy", "m3", 1600, "ehecatl legacy prompt"),
        v2_prompt("fresh", "m4", 0, 4100, "tezcatl born under two"),
    ));
    let mut store = Store::open_in_memory().unwrap();
    let opts = IngestOptions::default();
    let instrument = Instrument::new();

    let (report, files) = meta(&OpenCodeAdapter, &home, &mut store, &opts, &instrument);
    assert_eq!(natives(&files), ["fresh", "imported", "legacy"]);
    assert_eq!(report.sessions, 3);
    assert!(
        queries::session(store.conn(), &session_id(&home, "fresh"))
            .unwrap()
            .is_some(),
        "a session born under 2.x is listed"
    );

    let streamed = stream(
        &OpenCodeAdapter,
        &home,
        &mut store,
        &files,
        &opts,
        &instrument,
    );
    assert_eq!(streamed.hard_errors, 0);
    assert_eq!(
        hits(&store, "xiuhcoatl"),
        [session_id(&home, "imported")],
        "the row written after the upgrade is projected"
    );
    assert_eq!(hits(&store, "tezcatl"), [session_id(&home, "fresh")]);
    assert_eq!(
        hits(&store, "chalchiuh"),
        [session_id(&home, "imported")],
        "the import's mirror of a 1.x row is not read twice"
    );
    assert_eq!(hits(&store, "ehecatl"), [session_id(&home, "legacy")]);
}

/// OpenCode as it was before its plan followed the tables: every method
/// OpenCode overrides is delegated except `snapshot_plan_for_tables`, so the
/// trait's default answers `snapshot_plan`, the 1.x plan, whatever the tables.
struct ContractPlanOnly;

impl AgentAdapter for ContractPlanOnly {
    fn kind(&self) -> &'static str {
        OpenCodeAdapter.kind()
    }

    fn layout(&self) -> &GroundTruthDoc {
        OpenCodeAdapter.layout()
    }

    fn stream_driver(&self, stream_id: &str) -> Option<StreamDriver> {
        OpenCodeAdapter.stream_driver(stream_id)
    }

    fn normalizer_version(&self) -> u32 {
        OpenCodeAdapter.normalizer_version()
    }

    fn snapshot_plan(&self, stream_id: &str) -> Option<SnapshotPlan> {
        OpenCodeAdapter.snapshot_plan(stream_id)
    }

    fn init_state(&self) -> Option<Box<dyn Any + Send>> {
        OpenCodeAdapter.init_state()
    }

    fn checkpoint_state(&self, state: Option<&(dyn Any + Send)>) -> Result<Option<Value>, String> {
        OpenCodeAdapter.checkpoint_state(state)
    }

    fn restore_state(
        &self,
        checkpoint: Option<&Value>,
    ) -> Result<Option<Box<dyn Any + Send>>, String> {
        OpenCodeAdapter.restore_state(checkpoint)
    }

    fn skim(&self, stream_id: &str, stat: &FileStat, head: &[u8], tail: &[u8]) -> SkimResult {
        OpenCodeAdapter.skim(stream_id, stat, head, tail)
    }

    fn ingest_line(&self, ctx: &mut NormalizeCtx, stream_id: &str, line: &[u8]) -> LineOutcome {
        OpenCodeAdapter.ingest_line(ctx, stream_id, line)
    }
}

#[test]
fn a_1x_database_reads_as_the_1x_plan_reads_it() {
    let home = home_with(&format!(
        "{V1_SCHEMA}
         {V1_EVENT_SCHEMA}
         INSERT INTO session VALUES ('root', 'p', NULL, 's', '/w/app', 'Root', '1.18.22', 1000, 4000);
         INSERT INTO session VALUES ('child', 'p', 'root', 's', '/w/app', 'Child', '1.18.22', 1100, 4000);
         {}
         {}
         {}
         INSERT INTO event VALUES ('e1', 'root', 1, 'message.part.updated.1', '{{\"part\":{{\"id\":\"m1-p\"}}}}');",
        v1_prompt("root", "m1", 1200, "quetzal first prompt"),
        v1_prompt("root", "m2", 1300, "quetzal second prompt"),
        v1_prompt("child", "m3", 1400, "ocelotl child prompt"),
    ));
    let opts = IngestOptions::default();
    let mut read = BTreeMap::new();
    for (label, adapter) in [
        ("tables", &OpenCodeAdapter as &dyn AgentAdapter),
        ("contract", &ContractPlanOnly as &dyn AgentAdapter),
    ] {
        let mut store = Store::open_in_memory().unwrap();
        let instrument = Instrument::new();
        let (_, files) = meta(adapter, &home, &mut store, &opts, &instrument);
        let streamed = stream(adapter, &home, &mut store, &files, &opts, &instrument);
        assert_eq!(streamed.hard_errors, 0, "{label}");
        let mut per_source = BTreeMap::new();
        for file in &files {
            let (_, checkpoint) = checkpoint(&store, &home, file);
            let revision = checkpoint
                .snapshot_revision
                .unwrap_or_else(|| panic!("{label}: {} has a revision", file.relative_path));
            let rows = queries::timeline_page(store.conn(), &file.session_id, None, 100).unwrap();
            assert!(!rows.is_empty(), "{label}: {} projects", file.relative_path);
            per_source.insert(file.relative_path.clone(), (revision, rows));
        }
        read.insert(label, per_source);
    }
    assert_eq!(
        read["tables"].keys().collect::<Vec<_>>(),
        ["opencode.db#child", "opencode.db#root"]
    );
    for (source, (revision, rows)) in &read["contract"] {
        let (tables_revision, tables_rows) = &read["tables"][source];
        assert_eq!(tables_revision, revision, "{source}: the revision moved");
        assert_eq!(tables_rows, rows, "{source}: the projected rows moved");
    }
    assert_eq!(read["tables"].len(), read["contract"].len());
}

#[test]
fn a_second_pass_over_an_unchanged_2x_database_opens_nothing() {
    let home = home_with(&format!(
        "{V2_SCHEMA}
         INSERT INTO session_v2 VALUES ('only', 'p', NULL, NULL, NULL, 's', '/w/app', 'Only', '2.0.14', 1000, 3000);
         {}",
        v2_prompt("only", "m1", 0, 1200, "cipactli quiet prompt"),
    ));
    let mut store = Store::open_in_memory().unwrap();
    // The hint, catch-up and cold lanes carry no audit budget: they trust a
    // stamp their own checkpoint already ingested.
    let opts = IngestOptions {
        audit_files_per_run: 0,
        ..IngestOptions::default()
    };
    let instrument = Instrument::new();
    let (_, files) = meta(&OpenCodeAdapter, &home, &mut store, &opts, &instrument);
    let first = stream(
        &OpenCodeAdapter,
        &home,
        &mut store,
        &files,
        &opts,
        &instrument,
    );
    assert_eq!(first.hard_errors, 0);
    assert_eq!(hits(&store, "cipactli"), [session_id(&home, "only")]);
    let stamp = rosetta_capture::db_stamp(&home.db).unwrap().unwrap();
    let before: Vec<String> = files
        .iter()
        .map(|file| {
            let (blob, decoded) = checkpoint(&store, &home, file);
            assert_eq!(decoded.snapshot_stamp.as_deref(), Some(stamp.as_str()));
            blob
        })
        .collect();

    let baseline = instrument.snapshot();
    let quiet = stream(
        &OpenCodeAdapter,
        &home,
        &mut store,
        &files,
        &opts,
        &instrument,
    );
    let spent = instrument.snapshot().delta_since(&baseline);
    assert_eq!(
        spent.get(Metric::ReadNanos),
        0,
        "the stat gate answers before any copy or table read"
    );
    assert_eq!(spent.get(Metric::BytesRead), 0);
    assert_eq!(quiet.batches, 0, "an unchanged stamp writes nothing");
    let after: Vec<String> = files
        .iter()
        .map(|file| checkpoint(&store, &home, file).0)
        .collect();
    assert_eq!(after, before);

    // Content moves: the next pass copies, picks the 2.x plan from the
    // copy's tables, and lands the new row.
    std::thread::sleep(std::time::Duration::from_millis(20));
    let conn = rusqlite::Connection::open(&home.db).unwrap();
    conn.execute_batch(&v2_prompt("only", "m2", 1, 1500, "cipactli later reply"))
        .unwrap();
    drop(conn);
    let moved = stream(
        &OpenCodeAdapter,
        &home,
        &mut store,
        &files,
        &opts,
        &instrument,
    );
    assert_eq!(moved.hard_errors, 0);
    assert_eq!(moved.generations_restarted, 1);
    assert_eq!(
        queries::timeline_page(store.conn(), &session_id(&home, "only"), None, 50)
            .unwrap()
            .len(),
        2
    );
}
