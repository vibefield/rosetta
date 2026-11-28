//! What a database that does not answer leaves behind, and what a project
//! clause that could not be applied says. The reads here go through the real
//! in-place reader with a bound of a few milliseconds, so a database another
//! connection holds exclusively is "busy past the bound" at once.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rosetta_adapter_support::{
    BoundPlan, FileStat, GroundTruthDoc, LineOutcome, NormalizeCtx, ProjectTakeIn, SkimResult,
    SnapshotPlan, SnapshotQuery,
};
use rosetta_core::rows::{MessageKind, MessageRow, RuntimeRow};
use rosetta_core::{IngestOp, ids};
use rosetta_store::{Store, queries};

use super::*;
use crate::stream::StreamReport;
use crate::{
    CwdExclusions, EffectiveSelection, FilterSet, PipeCheckpoint, Selections, SessionFile,
    SourceFilters,
};

/// A bound a held lock runs out at once: two tries, five milliseconds each.
const SHORT: Bounds = Bounds {
    busy_timeout: Duration::from_millis(5),
    stalls: 1,
    pause: Duration::from_millis(1),
};

thread_local! {
    /// The bound the pick reads with on this thread, where a case sets one.
    pub(super) static PICK_BOUNDS: Cell<Option<Bounds>> = const { Cell::new(None) };
}

const SESSIONS: &str = "SELECT id AS native_session_id, parent AS parent_native_session_id,
       root AS root_native_session_id, cwd, title FROM sessions";

/// An agent that keeps its sessions in one shared database, `agent.db`, and
/// may keep a session's own in `own/<id>.db`. `folders`: whether its bound
/// statements read a folder column.
struct Stored {
    folders: bool,
}

const STORED: Stored = Stored { folders: true };

impl AgentAdapter for Stored {
    fn kind(&self) -> &'static str {
        "stored"
    }

    fn layout(&self) -> &GroundTruthDoc {
        static LAYOUT: OnceLock<GroundTruthDoc> = OnceLock::new();
        LAYOUT.get_or_init(|| {
            GroundTruthDoc::parse(
                r#"{"agent":"stored","data_root":"~/.stored","streams":[
                    {"id":"db","glob":"agent.db*","file_format":"sqlite",
                     "discipline":"database","evidence":"fixture"},
                    {"id":"own","glob":"own/*.db*","file_format":"sqlite",
                     "discipline":"database","evidence":"fixture"}]}"#,
            )
            .unwrap()
        })
    }

    fn stream_driver(&self, stream_id: &str) -> Option<StreamDriver> {
        matches!(stream_id, "db" | "own").then_some(StreamDriver::SqliteSnapshot)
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
            record_queries: vec![SnapshotQuery {
                name: "messages".into(),
                sql: "SELECT id, body FROM messages WHERE session = ?1 ORDER BY id".into(),
            }],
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
            folders_sql: self
                .folders
                .then(|| "SELECT id AS native_session_id, cwd FROM sessions ORDER BY id".into()),
        })
    }

    fn database_owner(&self, stream_id: &str, relative_path: &str) -> Option<String> {
        let name = relative_path.strip_prefix("own/")?.strip_suffix(".db")?;
        (stream_id == "own").then(|| name.to_owned())
    }

    fn project_take_in(&self) -> ProjectTakeIn {
        ProjectTakeIn::Columns
    }

    fn skim(&self, _: &str, _: &FileStat, _: &[u8], _: &[u8]) -> SkimResult {
        SkimResult::default()
    }

    fn ingest_line(&self, ctx: &mut NormalizeCtx, _stream_id: &str, line: &[u8]) -> LineOutcome {
        let Ok(record) = serde_json::from_slice::<Value>(line) else {
            return LineOutcome::parsed(Vec::new());
        };
        let native = format!("row-{}", record["row"]["id"]);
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
            content: record["row"]["body"].as_str().map(str::to_owned),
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

/// One data root, written by the test.
struct World {
    _home: tempfile::TempDir,
    root: PathBuf,
}

impl World {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".stored");
        std::fs::create_dir_all(root.join("own")).unwrap();
        Self { _home: home, root }
    }

    /// The shared database: each session a root in its folder, one message.
    fn shared(&self, rows: &[(&str, &str)]) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open(self.root.join("agent.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, parent TEXT, root TEXT, cwd TEXT,
                                    title TEXT);
             CREATE INDEX sessions_parent ON sessions (parent);
             CREATE TABLE messages (id INTEGER PRIMARY KEY, session TEXT, body TEXT);
             CREATE INDEX messages_session ON messages (session);",
        )
        .unwrap();
        for (id, cwd) in rows {
            conn.execute(
                "INSERT INTO sessions VALUES (?1, NULL, NULL, ?2, ?1)",
                [id, cwd],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages (session, body) VALUES (?1, 'first')",
                [id],
            )
            .unwrap();
        }
        conn
    }

    /// A database of `owner`'s own, listing it alone.
    fn owned(&self, owner: &str) {
        let conn = rusqlite::Connection::open(self.root.join(format!("own/{owner}.db"))).unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (id TEXT PRIMARY KEY, cwd TEXT, title TEXT);
             CREATE TABLE messages (id INTEGER PRIMARY KEY, session TEXT, body TEXT);",
        )
        .unwrap();
        conn.execute("INSERT INTO meta VALUES (?1, '/w/own', ?1)", [owner])
            .unwrap();
    }
}

fn listed(paths: &[&str]) -> Vec<ScannedFile> {
    paths
        .iter()
        .map(|relative| ScannedFile {
            relative_path: (*relative).to_owned(),
            size: 1,
            modified_ms: 0,
            class: None,
        })
        .collect()
}

fn take_in(sessions: &[&str], projects: &[&str]) -> TakeIn {
    TakeIn {
        sessions: sessions.iter().map(|id| (*id).to_owned()).collect(),
        projects: CwdExclusions::new(projects.iter().map(|path| (*path).to_owned())).unwrap(),
        excluded_projects: CwdExclusions::default(),
    }
}

fn strings(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

fn asked(
    adapter: &Stored,
    root: &Path,
    inventory: &[ScannedFile],
    take_in: &TakeIn,
    instrument: &Instrument,
) -> DbSelection {
    expand_bounded(
        adapter,
        root,
        inventory,
        take_in,
        &IngestOptions::default(),
        instrument,
        SHORT,
    )
    .unwrap()
}

#[test]
fn a_project_clause_that_no_database_applied_is_said_never_dropped() {
    let world = World::new();
    drop(world.shared(&[("a", "/w/a"), ("b", "/x/b")]));
    let both = listed(&["agent.db", "own/x.db"]);
    let instrument = Instrument::new();
    let by_project = take_in(&[], &["/w"]);

    // Asked and answered: the clause is applied.
    let found = asked(&STORED, &world.root, &both, &by_project, &instrument);
    assert!(!found.project_unsupported);
    assert_eq!(found.sessions, strings(&["a"]));

    // Its statements read no folder column.
    let no_folders = Stored { folders: false };
    let found = asked(&no_folders, &world.root, &both, &by_project, &instrument);
    assert!(found.project_unsupported);
    assert!(found.sessions.is_empty());

    // No shared database is there to ask.
    let found = asked(
        &STORED,
        &world.root,
        &listed(&["own/x.db"]),
        &by_project,
        &instrument,
    );
    assert!(found.project_unsupported);

    // The walk listed it and it is gone.
    std::fs::rename(world.root.join("agent.db"), world.root.join("moved.db")).unwrap();
    let found = asked(&STORED, &world.root, &both, &by_project, &instrument);
    assert!(found.project_unsupported);
    assert!(found.sessions.is_empty());

    // With no project taken in there is no clause to apply.
    let found = asked(
        &STORED,
        &world.root,
        &both,
        &take_in(&["a"], &[]),
        &instrument,
    );
    assert!(!found.project_unsupported);
}

#[test]
fn a_shared_database_busy_past_the_bound_opens_nothing_and_says_the_clause_was_not_applied() {
    let world = World::new();
    let holder = world.shared(&[("a", "/w/a")]);
    world.owned("x");
    let inventory = listed(&["agent.db", "own/x.db"]);
    let take = take_in(&["x"], &["/w"]);
    let instrument = Instrument::new();
    let reads = || instrument.snapshot().get(Metric::SqliteInPlaceReads);

    holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let found = asked(&STORED, &world.root, &inventory, &take, &instrument);
    // Nothing was found by folder, and the answer says so.
    assert!(found.project_unsupported);
    assert!(found.sessions.is_empty() && found.confirmed.is_empty());
    assert!(found.not_found.is_empty(), "nobody was asked");
    // It opened nothing, so the pass reads nothing of it in this pass, nor
    // of the named session's own database: the shared one may hold it under
    // a root that is not taken in, and it could not say. Its path is still
    // one the names admit, so that a later change of it asks it again.
    assert!(!found.kept.contains_key("agent.db"));
    assert!(keeps_database(&STORED, "agent.db", &found));
    assert!(keeps_database(&STORED, "agent.db-wal", &found));
    assert!(!keeps_database(&STORED, "own/x.db", &found));
    assert_eq!(reads(), 1, "the one read that stayed busy");

    // The pass's own read of it does not ask it again, busy or not.
    let reading = Reading {
        adapter: &STORED,
        root: &world.root,
        instrument: &instrument,
        bounds: SHORT,
    };
    assert!(matches!(
        reading.taken_in_rows("db", "agent.db", &found).unwrap(),
        TakenIn::Unread
    ));
    assert_eq!(reads(), 1);

    // Once it answers, the folder is applied and the named session's own
    // database is read.
    holder.execute_batch("ROLLBACK").unwrap();
    let found = asked(&STORED, &world.root, &inventory, &take, &instrument);
    assert!(!found.project_unsupported);
    assert_eq!(found.sessions, strings(&["a", "x"]));
    assert_eq!(found.confirmed, strings(&["a", "x"]));
    assert!(keeps_database(&STORED, "agent.db", &found));
    assert!(keeps_database(&STORED, "own/x.db", &found));

    // The pass's own read of a database that answered, then held past the
    // bound, answers busy, never an empty list.
    holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
    assert!(matches!(
        reading.taken_in_rows("db", "agent.db", &found).unwrap(),
        TakenIn::Busy
    ));
    holder.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn the_pass_reads_of_a_shared_database_what_it_opened_for_the_pick() {
    let world = World::new();
    let conn = world.shared(&[("r", "/w/app")]);
    conn.execute_batch(
        "INSERT INTO sessions VALUES ('k', 'r', 'r', '/w/app', 'k');
         INSERT INTO sessions VALUES ('c', 'r', 'r', '/w/app/secret', 'c');",
    )
    .unwrap();
    let inventory = listed(&["agent.db"]);
    let instrument = Instrument::new();
    let take = TakeIn {
        sessions: strings(&["r"]),
        projects: CwdExclusions::default(),
        excluded_projects: CwdExclusions::new(["/w/app/secret".to_owned()]).unwrap(),
    };
    let found = asked(&STORED, &world.root, &inventory, &take, &instrument);
    assert_eq!(found.sessions, strings(&["k", "r"]));

    // Between the pick and the pass's own read, the left-out child moves out
    // of the left-out folder, the kept one into it, and a new child comes.
    conn.execute_batch(
        "UPDATE sessions SET cwd = '/w/app' WHERE id = 'c';
         UPDATE sessions SET cwd = '/w/app/secret' WHERE id = 'k';
         INSERT INTO sessions VALUES ('n', 'r', 'r', '/w/app', 'n');",
    )
    .unwrap();
    let reading = Reading {
        adapter: &STORED,
        root: &world.root,
        instrument: &instrument,
        bounds: SHORT,
    };
    let TakenIn::Rows(rows) = reading.taken_in_rows("db", "agent.db", &found).unwrap() else {
        panic!("the database answers");
    };
    // It reads exactly what it opened for the pick, so the door's answer
    // and what the pass rosters are one.
    let read: BTreeSet<String> = rows
        .iter()
        .filter_map(|row| native_of(&STORED, "db", row).unwrap())
        .collect();
    assert_eq!(read, found.sessions);
}

#[test]
fn a_file_a_database_glob_matches_that_is_no_database_is_not_asked_kept_or_counted() {
    let world = World::new();
    drop(world.shared(&[("a", "/w/a")]));
    // A lock file the shared database's glob matches, and a database of the
    // chosen session's own that is still empty.
    std::fs::write(world.root.join("agent.db.fts_rebuild.lock"), b"locked").unwrap();
    std::fs::write(world.root.join("own/a.db"), b"").unwrap();
    let inventory = listed(&["agent.db", "agent.db.fts_rebuild.lock", "own/a.db"]);
    let instrument = Instrument::new();

    // Neither is opened or kept, and the lock file is no shared database
    // that failed to answer for its folders: the clause is applied.
    let found = asked(
        &STORED,
        &world.root,
        &inventory,
        &take_in(&["a"], &["/w"]),
        &instrument,
    );
    assert_eq!(found.sessions, strings(&["a"]));
    assert!(found.not_found.is_empty());
    assert!(!found.project_unsupported);
    assert!(keeps_database(&STORED, "agent.db", &found));
    // The lock file is not kept, so nothing of it is read. Its path, under
    // the shared database's glob, is one the names admit, and the inventory
    // leaves it alone by its header, as a pass that reads everything does.
    assert!(!found.kept.contains_key("agent.db.fts_rebuild.lock"));
    assert!(keeps_database(&STORED, "agent.db.fts_rebuild.lock", &found));
    // The empty database of the chosen session's own is not kept either, so
    // nothing of it is read. Its path is one the names admit, as its session
    // is one the pass opens: the inventory leaves it alone by its header,
    // and once the agent writes it, a change of it asks the databases again.
    assert!(!found.kept.contains_key("own/a.db"));
    assert!(keeps_database(&STORED, "own/a.db", &found));
    assert_eq!(
        instrument.snapshot().get(Metric::SqliteInPlaceReads),
        1,
        "the shared database alone"
    );

    // Alone, the lock file is no shared database to ask: the clause was not
    // applied, and the answer says so.
    let found = asked(
        &STORED,
        &world.root,
        &listed(&["agent.db.fts_rebuild.lock"]),
        &take_in(&[], &["/w"]),
        &instrument,
    );
    assert!(found.project_unsupported);
    assert!(found.sessions.is_empty());
    assert!(!found.kept.contains_key("agent.db.fts_rebuild.lock"));
}

fn runtime() -> RuntimeRow {
    RuntimeRow {
        id: ids::runtime_id("stored", "~/.stored"),
        kind: "stored".into(),
        data_root: "~/.stored".into(),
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

/// What the store holds of one member: its active generation, its content
/// revision, and its messages.
fn held(store: &Store, runtime: &RuntimeRow, native: &str) -> (u64, Option<String>, Vec<String>) {
    let cursor = queries::cursor_state(store.conn(), &runtime.id, &format!("agent.db#{native}"))
        .unwrap()
        .expect("the member has a cursor");
    let revision = PipeCheckpoint::decode(&cursor.checkpoint)
        .unwrap()
        .snapshot_revision;
    let messages = store
        .conn()
        .prepare("SELECT content FROM message WHERE session_id = ?1 ORDER BY ordinal")
        .unwrap()
        .query_map([ids::session_id(&runtime.id, native)], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    (cursor.active_generation, revision, messages)
}

#[test]
fn a_member_busy_past_the_bound_is_incomplete_and_keeps_its_last_generation() {
    let world = World::new();
    let holder = world.shared(&[("a", "/w/a"), ("b", "/w/b")]);
    let runtime = runtime();
    let selection = EffectiveSelection {
        own: SourceFilters {
            include: Some(FilterSet {
                projects: CwdExclusions::default(),
                sessions: strings(&["a"]),
            }),
            exclude: FilterSet::default(),
        },
        shadowed_by: Vec::new(),
        root_read_whole: false,
    };
    // An audit budget: every pass reads, whatever the database's stamp.
    let opts = IngestOptions {
        selections: Some(Arc::new(
            [(runtime.id.clone(), Arc::new(selection))]
                .into_iter()
                .collect::<Selections>(),
        )),
        ..IngestOptions::default()
    };
    let instrument = Instrument::new();
    let mut store = Store::open_in_memory().unwrap();

    let (_, files) = crate::meta_ingest_into(
        &STORED,
        &runtime,
        &world.root,
        &mut store,
        &opts,
        &instrument,
        None,
    )
    .unwrap();
    crate::stream_backfill_into(
        &STORED,
        &runtime,
        &world.root,
        &mut store,
        &files,
        &opts,
        &instrument,
        None,
    )
    .unwrap();
    let group: Vec<&SessionFile> = files.iter().collect();
    assert_eq!(group.len(), 1, "the chosen session alone");
    let first = held(&store, &runtime, "a");
    assert_eq!(first.2, ["first"]);

    let stream = |store: &mut Store| {
        let mut report = StreamReport::default();
        let mut file_health = BTreeMap::new();
        let mut session_health = BTreeMap::new();
        crate::snapshot::stream_snapshot_group_bounded(
            &STORED,
            &runtime,
            &world.root,
            store,
            "agent.db",
            &group,
            &opts,
            &instrument,
            &mut None,
            &mut report,
            &mut file_health,
            &mut session_health,
            SHORT,
        )
        .unwrap();
        (report.retries_exhausted, file_health["agent.db#a"])
    };

    // Its writer holds the database through the whole read.
    holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
    holder
        .execute(
            "INSERT INTO messages (session, body) VALUES ('a', 'second')",
            [],
        )
        .unwrap();
    assert_eq!(stream(&mut store), (1, false));
    // No generation was made of the read that did not happen: the member
    // keeps what it had, generation, revision and rows.
    assert_eq!(held(&store, &runtime, "a"), first);

    // The writer commits, and the next pass reads what it wrote.
    holder.execute_batch("COMMIT").unwrap();
    assert_eq!(stream(&mut store), (0, true));
    let second = held(&store, &runtime, "a");
    assert_eq!(second.2, ["first", "second"]);
    assert_ne!(second.1, first.1);
    assert_eq!(instrument.snapshot().get(Metric::SqliteCopies), 0);
}

#[test]
fn a_member_busy_past_the_bound_leaves_the_members_after_it_unread() {
    let world = World::new();
    let holder = world.shared(&[("a", "/w/a"), ("b", "/w/b")]);
    let runtime = runtime();
    let selection = EffectiveSelection {
        own: SourceFilters {
            include: Some(FilterSet {
                projects: CwdExclusions::default(),
                sessions: strings(&["a", "b"]),
            }),
            exclude: FilterSet::default(),
        },
        shadowed_by: Vec::new(),
        root_read_whole: false,
    };
    let opts = IngestOptions {
        selections: Some(Arc::new(
            [(runtime.id.clone(), Arc::new(selection))]
                .into_iter()
                .collect::<Selections>(),
        )),
        ..IngestOptions::default()
    };
    let instrument = Instrument::new();
    let mut store = Store::open_in_memory().unwrap();

    let (_, files) = crate::meta_ingest_into(
        &STORED,
        &runtime,
        &world.root,
        &mut store,
        &opts,
        &instrument,
        None,
    )
    .unwrap();
    crate::stream_backfill_into(
        &STORED,
        &runtime,
        &world.root,
        &mut store,
        &files,
        &opts,
        &instrument,
        None,
    )
    .unwrap();
    let group: Vec<&SessionFile> = files.iter().collect();
    assert_eq!(group.len(), 2, "both chosen sessions");
    let first = [held(&store, &runtime, "a"), held(&store, &runtime, "b")];

    let stream = |store: &mut Store| {
        let mut report = StreamReport::default();
        let mut file_health = BTreeMap::new();
        let mut session_health = BTreeMap::new();
        let reads = instrument.snapshot().get(Metric::SqliteInPlaceReads);
        crate::snapshot::stream_snapshot_group_bounded(
            &STORED,
            &runtime,
            &world.root,
            store,
            "agent.db",
            &group,
            &opts,
            &instrument,
            &mut None,
            &mut report,
            &mut file_health,
            &mut session_health,
            SHORT,
        )
        .unwrap();
        (
            report.retries_exhausted,
            instrument.snapshot().get(Metric::SqliteInPlaceReads) - reads,
            [file_health["agent.db#a"], file_health["agent.db#b"]],
        )
    };

    // Its writer holds the database through the whole read: the first
    // member waits out the bound, and the second is not read behind it.
    holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
    holder
        .execute_batch(
            "INSERT INTO messages (session, body) VALUES ('a', 'second');
             INSERT INTO messages (session, body) VALUES ('b', 'second');",
        )
        .unwrap();
    assert_eq!(stream(&mut store), (2, 1, [false, false]));
    // Both keep what they had, generation, revision and rows.
    assert_eq!(
        [held(&store, &runtime, "a"), held(&store, &runtime, "b")],
        first
    );

    // The writer commits, and the next pass reads both.
    holder.execute_batch("COMMIT").unwrap();
    assert_eq!(stream(&mut store), (0, 2, [true, true]));
    for native in ["a", "b"] {
        assert_eq!(held(&store, &runtime, native).2, ["first", "second"]);
    }
    assert_eq!(instrument.snapshot().get(Metric::SqliteCopies), 0);
}

#[test]
fn a_parent_stands_for_a_missing_root_and_the_tree_stops_at_its_depth() {
    let world = World::new();
    let conn = world.shared(&[("p", "/w/p")]);
    // A child whose row names its parent and no root: the parent stands for
    // the root it does not give.
    conn.execute(
        "INSERT INTO sessions VALUES ('c', 'p', NULL, '/w/c', 'c')",
        [],
    )
    .unwrap();
    // A line of generations below `g0`, deeper than the walk follows.
    conn.execute(
        "INSERT INTO sessions VALUES ('g0', NULL, NULL, '/w/g', 'g0')",
        [],
    )
    .unwrap();
    for depth in 1..=MAX_TREE_DEPTH + 5 {
        conn.execute(
            "INSERT INTO sessions VALUES (?1, ?2, 'g0', '/w/g', ?1)",
            [format!("g{depth}"), format!("g{}", depth - 1)],
        )
        .unwrap();
    }
    drop(conn);
    let inventory = listed(&["agent.db"]);
    let instrument = Instrument::new();
    let ask = |sessions: &[&str]| {
        asked(
            &STORED,
            &world.root,
            &inventory,
            &take_in(sessions, &[]),
            &instrument,
        )
    };

    // Named alone, the child opens nothing: its parent is not taken in. The
    // database holds it, so it is not among the ids no database holds.
    let found = ask(&["c"]);
    assert!(found.sessions.is_empty() && found.confirmed.is_empty());
    assert!(found.not_found.is_empty());
    // Named with its parent, or found down the parent column from it, it
    // opens with it.
    assert_eq!(ask(&["p", "c"]).sessions, strings(&["c", "p"]));
    assert_eq!(ask(&["p"]).sessions, strings(&["c", "p"]));

    // The walk follows the deepest generations it allows and stops there.
    let expected: BTreeSet<String> = (0..=MAX_TREE_DEPTH)
        .map(|depth| format!("g{depth}"))
        .collect();
    assert_eq!(ask(&["g0"]).sessions, expected);
}

#[test]
fn a_member_of_a_file_refused_by_its_own_path_is_not_considered() {
    let world = World::new();
    drop(world.shared(&[("a", "/w/a"), ("b", "/w/b")]));
    let runtime = runtime();
    let selection = EffectiveSelection {
        own: SourceFilters {
            include: Some(FilterSet {
                projects: CwdExclusions::default(),
                sessions: strings(&["a"]),
            }),
            exclude: FilterSet::default(),
        },
        shadowed_by: Vec::new(),
        root_read_whole: false,
    };
    let opts = IngestOptions {
        selections: Some(Arc::new(
            [(runtime.id.clone(), Arc::new(selection))]
                .into_iter()
                .collect::<Selections>(),
        )),
        ..IngestOptions::default()
    };
    let mut store = Store::open_in_memory().unwrap();
    let (mut report, files) = crate::meta_ingest_into(
        &STORED,
        &runtime,
        &world.root,
        &mut store,
        &opts,
        &Instrument::new(),
        None,
    )
    .unwrap();
    let rostered: Vec<&str> = files
        .iter()
        .map(|file| file.relative_path.as_str())
        .collect();
    assert_eq!(rostered, ["agent.db#a"]);
    assert!(report.considered(&STORED, "agent.db#a"));

    // A file whose members have no identity of their own is refused by its
    // own path. No member of it is then one the pass considered.
    report
        .admission_sources
        .refused(BTreeSet::from(["agent.db".to_owned()]));
    assert!(!report.considered(&STORED, "agent.db"));
    assert!(!report.considered(&STORED, "agent.db#a"));
}

/// The test agent, holding its shared database's writer until the pass's own
/// read of a database begins (the first plan it is asked for): busy when the
/// pick asks the database, free by the time the pass would read it again.
struct Releasing {
    holder: Mutex<Option<rusqlite::Connection>>,
}

impl AgentAdapter for Releasing {
    fn kind(&self) -> &'static str {
        STORED.kind()
    }

    fn layout(&self) -> &GroundTruthDoc {
        STORED.layout()
    }

    fn stream_driver(&self, stream_id: &str) -> Option<StreamDriver> {
        STORED.stream_driver(stream_id)
    }

    fn normalizer_version(&self) -> u32 {
        STORED.normalizer_version()
    }

    fn snapshot_plan(&self, stream_id: &str) -> Option<SnapshotPlan> {
        drop(self.holder.lock().unwrap().take());
        STORED.snapshot_plan(stream_id)
    }

    fn bound_plan(&self, stream_id: &str, tables: &BTreeSet<String>) -> Option<BoundPlan> {
        STORED.bound_plan(stream_id, tables)
    }

    fn database_owner(&self, stream_id: &str, relative_path: &str) -> Option<String> {
        STORED.database_owner(stream_id, relative_path)
    }

    fn project_take_in(&self) -> ProjectTakeIn {
        STORED.project_take_in()
    }

    fn skim(&self, stream_id: &str, stat: &FileStat, head: &[u8], tail: &[u8]) -> SkimResult {
        STORED.skim(stream_id, stat, head, tail)
    }

    fn ingest_line(&self, ctx: &mut NormalizeCtx, stream_id: &str, line: &[u8]) -> LineOutcome {
        STORED.ingest_line(ctx, stream_id, line)
    }
}

#[test]
fn a_database_busy_when_the_pick_asks_it_is_not_read_in_that_pass() {
    let world = World::new();
    let holder = world.shared(&[("a", "/w/a"), ("b", "/w/b")]);
    holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let adapter = Releasing {
        holder: Mutex::new(Some(holder)),
    };
    let runtime = runtime();
    let selection = EffectiveSelection {
        own: SourceFilters {
            include: Some(FilterSet {
                projects: CwdExclusions::new(["/w".to_owned()]).unwrap(),
                sessions: strings(&["a"]),
            }),
            exclude: FilterSet::default(),
        },
        shadowed_by: Vec::new(),
        root_read_whole: false,
    };
    let opts = IngestOptions {
        selections: Some(Arc::new(
            [(runtime.id.clone(), Arc::new(selection))]
                .into_iter()
                .collect::<Selections>(),
        )),
        ..IngestOptions::default()
    };
    let instrument = Instrument::new();
    let mut store = Store::open_in_memory().unwrap();

    PICK_BOUNDS.with(|bounds| bounds.set(Some(SHORT)));
    let (report, files) = crate::meta_ingest_into(
        &adapter,
        &runtime,
        &world.root,
        &mut store,
        &opts,
        &instrument,
        None,
    )
    .unwrap();
    PICK_BOUNDS.with(|bounds| bounds.set(None));

    // Busy when the pick asked it, it opened nothing in this pass: nothing
    // of it is rostered, though its writer let go before the pass could have
    // read it again, the named session is not found, and the project clause
    // is said not to have been applied.
    assert!(files.is_empty(), "{files:?}");
    assert_eq!(report.sessions_not_found, 1);
    assert!(report.project_clause_skipped);
    assert_eq!(
        instrument.snapshot().get(Metric::SqliteInPlaceReads),
        1,
        "the pick's one read"
    );
    // No member of it is one the pass considered. The database's own path
    // is still one the names admit, so that a later change of it asks it
    // again; that path is never rostered, its members are.
    for path in ["agent.db#a", "agent.db#b"] {
        assert!(!report.considered(&adapter, path), "{path}");
    }
    assert!(report.considered(&adapter, "agent.db"));
}

#[test]
fn a_member_of_a_shared_database_that_did_not_answer_the_pick_is_not_considered() {
    let world = World::new();
    drop(world.shared(&[("a", "/w/a")]));
    // A second shared database of the agent holds the same session, and is
    // busy when the pick asks it.
    std::fs::copy(world.root.join("agent.db"), world.root.join("agent.db2")).unwrap();
    let holder = rusqlite::Connection::open(world.root.join("agent.db2")).unwrap();
    holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let runtime = runtime();
    let selection = EffectiveSelection {
        own: SourceFilters {
            include: Some(FilterSet {
                projects: CwdExclusions::default(),
                sessions: strings(&["a"]),
            }),
            exclude: FilterSet::default(),
        },
        shadowed_by: Vec::new(),
        root_read_whole: false,
    };
    let opts = IngestOptions {
        selections: Some(Arc::new(
            [(runtime.id.clone(), Arc::new(selection))]
                .into_iter()
                .collect::<Selections>(),
        )),
        ..IngestOptions::default()
    };
    let instrument = Instrument::new();
    let mut store = Store::open_in_memory().unwrap();

    PICK_BOUNDS.with(|bounds| bounds.set(Some(SHORT)));
    let (report, files) = crate::meta_ingest_into(
        &STORED,
        &runtime,
        &world.root,
        &mut store,
        &opts,
        &instrument,
        None,
    )
    .unwrap();
    PICK_BOUNDS.with(|bounds| bounds.set(None));
    drop(holder);

    // The database that answered opened `a`: its member is read and
    // considered. The one that did not answer opened nothing, and nothing
    // of it is read in this pass: its member of the same session is not
    // considered, though its path is still one the names admit.
    let rostered: Vec<&str> = files
        .iter()
        .map(|file| file.relative_path.as_str())
        .collect();
    assert_eq!(rostered, ["agent.db#a"]);
    assert!(report.considered(&STORED, "agent.db#a"));
    assert!(!report.considered(&STORED, "agent.db2#a"));
    assert!(report.considered(&STORED, "agent.db2"));
    assert_eq!(
        instrument.snapshot().get(Metric::SqliteInPlaceReads),
        3,
        "the pick's read of each, and the pass's read of the one that answered"
    );
}

#[path = "bound_db_live_tests.rs"]
mod live;
