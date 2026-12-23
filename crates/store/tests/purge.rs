//! A purge leaves a projection that never held the purged trees: every
//! session-keyed table, every source cursor of the tree, its usage buckets
//! and its project are gone, the trees are marked for search and announced as
//! swept, and every other session reads as it did.

use std::collections::{BTreeMap, BTreeSet};

use rosetta_core::IngestOp;
use rosetta_core::rows::{
    MessageKind, MessageRow, ProjectRow, RuntimeRow, SessionRole, SessionRow, SessionUsageRow,
    StreamState, TaskRow, TaskStatus, TokenSnapshot,
};
use rosetta_store::{Batch, CheckpointUpdate, Mutation, SourceMode, SourceWrite, Store, queries};
use rusqlite::types::Value;

const AT: i64 = 1_788_267_600_000;
const MODEL: &str = "claude-haiku-4-5";

fn runtime() -> IngestOp {
    IngestOp::Runtime(RuntimeRow {
        id: "rt".into(),
        kind: "fixture".into(),
        data_root: "/fixture".into(),
        enabled: true,
        account: None,
        config: None,
        skills: None,
        versions_seen: None,
        discovered_at: AT,
        label: None,
        provenance: Default::default(),
    })
}

fn project(id: &str) -> IngestOp {
    IngestOp::Project(ProjectRow {
        id: id.into(),
        name: id.into(),
        root_paths: vec![format!("/w/{id}")],
        git_repo: None,
    })
}

fn session(id: &str, parent: Option<&str>, root: &str, project: &str) -> IngestOp {
    IngestOp::SessionMeta(SessionRow {
        id: id.into(),
        native_session_id: format!("native-{id}"),
        runtime_id: "rt".into(),
        project_id: Some(project.into()),
        cwd: Some(format!("/w/{project}")),
        parent_session_id: parent.map(str::to_owned),
        delegation: None,
        root_session_id: root.into(),
        role: if parent.is_some() {
            SessionRole::Subagent
        } else {
            SessionRole::Main
        },
        title: None,
        summary: None,
        started_at: AT,
        updated_at: AT,
        activity: None,
        stream_state: StreamState::Indexed,
    })
}

fn message(session: &str, n: i64, cursor: i64) -> IngestOp {
    let mut ops = IngestOp::project_message(MessageRow {
        timeline_id: format!("{session}-m{n}"),
        session_id: session.into(),
        ordinal: n,
        kind: MessageKind::User,
        subtype: None,
        uuid: None,
        parent_uuid: None,
        ts: Some(AT + n),
        model: None,
        effort: None,
        content: Some(format!("words {n} of {session}")),
        tool: None,
        attachments: Vec::new(),
        citations: Vec::new(),
        group: None,
        response: None,
        block_index: None,
        branch_tool_id: None,
        usage: None,
        agent_version: None,
        src_cursor: Some(cursor),
        src_offset: Some(n * 100),
    });
    assert_eq!(ops.len(), 1);
    ops.pop().unwrap()
}

fn usage(session: &str, key: &str, input: i64) -> IngestOp {
    IngestOp::SessionUsage(SessionUsageRow {
        session_id: session.into(),
        key: key.into(),
        ts: AT,
        model: Some(MODEL.into()),
        tokens: TokenSnapshot {
            input: Some(input),
            output: Some(input / 2),
            ..Default::default()
        },
        identity: None,
    })
}

fn task(session: &str) -> IngestOp {
    IngestOp::Task(TaskRow {
        id: format!("{session}-task"),
        session_id: session.into(),
        status: TaskStatus::Pending,
        content: format!("a task of {session}"),
        created_at: Some(AT),
        updated_at: Some(AT),
        started_at: None,
        terminal_at: None,
    })
}

fn apply(store: &mut Store, ops: Vec<IngestOp>) {
    store
        .apply(&Batch {
            ops,
            ..Batch::default()
        })
        .unwrap();
}

/// One source of `session` at `path`, activated with two messages, a usage
/// sample and a task, then `extra` ops in the same generation.
fn source(store: &mut Store, session: &str, path: &str, extra: Vec<IngestOp>) {
    store
        .apply(&Batch {
            checkpoints: vec![CheckpointUpdate {
                runtime_id: "rt".into(),
                stream: "transcript".into(),
                path: path.into(),
                session_id: Some(session.into()),
                expected: None,
                next: format!("ck-{path}"),
                updated_at: Some(1),
            }],
            ..Batch::default()
        })
        .unwrap();
    let cursor = queries::cursor_state(store.conn(), "rt", path)
        .unwrap()
        .unwrap()
        .id;
    let mut ops = vec![
        message(session, 0, cursor),
        message(session, 1, cursor),
        usage(session, &format!("{path}-sample"), 40),
        task(session),
    ];
    ops.extend(extra);
    store
        .apply(&Batch {
            ops,
            source: Some(SourceWrite {
                cursor_id: cursor,
                session_id: session.into(),
                generation: 1,
                first_sequence: 0,
                mode: SourceMode::Activate,
            }),
            ..Batch::default()
        })
        .unwrap();
}

/// The sibling `y` alone: what a projection that never held `x` holds.
fn without_x(y_extra: Vec<IngestOp>) -> Store {
    let mut store = Store::open_in_memory().unwrap();
    apply(
        &mut store,
        vec![runtime(), project("py"), session("y", None, "y", "py")],
    );
    source(&mut store, "y", "y.jsonl", Vec::new());
    apply(&mut store, y_extra);
    store
}

/// `x` (a root and its child, in project `px`) beside `y` (project `py`).
/// `x_extra` rides the source of `x`; `y_extra` is a direct batch after.
fn with_x(x_extra: Vec<IngestOp>, y_extra: Vec<IngestOp>) -> Store {
    let mut store = Store::open_in_memory().unwrap();
    apply(
        &mut store,
        vec![
            runtime(),
            project("px"),
            project("py"),
            session("x", None, "x", "px"),
            session("x-child", Some("x"), "x", "px"),
            session("y", None, "y", "py"),
        ],
    );
    source(&mut store, "x", "x.jsonl", x_extra);
    source(&mut store, "x-child", "x-child.jsonl", Vec::new());
    source(&mut store, "y", "y.jsonl", Vec::new());
    // A sample of `x` with no source: a purge takes it by its session.
    apply(&mut store, vec![usage("x", "direct", 7)]);
    apply(&mut store, y_extra);
    store
}

/// Every canonical table, surrogate ids mapped to stable names (a cursor to
/// `runtime|path`, a message id to its timeline id). Left out: the
/// projection's own state, the search marks (read apart), and drift, which
/// none of these sources reports.
fn dump(store: &Store) -> BTreeMap<String, Vec<String>> {
    let conn = store.conn();
    let names = |sql: &str| -> BTreeMap<i64, String> {
        conn.prepare(sql)
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let cursors = names("SELECT id, runtime_id || '|' || path FROM ingest_cursor");
    let messages = names("SELECT id, timeline_id FROM message");
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
             AND name NOT IN ('projection_state', 'search_dirty', 'source_audit',
                              'drift_agg', 'drift_seen')
             ORDER BY name",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut out = BTreeMap::new();
    for table in tables {
        let columns: Vec<String> = conn
            .prepare(&format!("PRAGMA table_info(\"{table}\")"))
            .unwrap()
            .query_map([], |row| row.get(1))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let mut statement = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
        let mut rows: Vec<String> = statement
            .query_map([], |row| {
                let mut fields = Vec::new();
                for (at, column) in columns.iter().enumerate() {
                    let value: Value = row.get(at)?;
                    let text = match (&value, column.as_str()) {
                        (_, "id") if table == "message" || table == "ingest_cursor" => continue,
                        (Value::Integer(id), name) if name.ends_with("cursor") => cursors
                            .get(id)
                            .cloned()
                            .unwrap_or_else(|| format!("<dangling cursor {id}>")),
                        (Value::Integer(id), "message_id") => messages
                            .get(id)
                            .cloned()
                            .unwrap_or_else(|| format!("<dangling message {id}>")),
                        _ => format!("{value:?}"),
                    };
                    fields.push(format!("{column}={text}"));
                }
                Ok(fields.join(" | "))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        rows.sort();
        out.insert(table, rows);
    }
    out
}

fn search_marks(store: &Store) -> BTreeSet<String> {
    store
        .conn()
        .prepare("SELECT key FROM search_dirty WHERE kind = 'session'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn set(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| id.to_string()).collect()
}

/// The difference of two dumps, table by table, for a failure message.
fn difference(
    reference: &BTreeMap<String, Vec<String>>,
    candidate: &BTreeMap<String, Vec<String>>,
) -> String {
    let mut out = String::new();
    for (table, rows) in candidate {
        let expected = reference.get(table).cloned().unwrap_or_default();
        if &expected != rows {
            out.push_str(&format!(
                "{table}:\n  expected {expected:#?}\n  found {rows:#?}\n"
            ));
        }
    }
    out
}

#[test]
fn a_purged_tree_leaves_the_projection_that_never_held_it() {
    let mut store = with_x(Vec::new(), Vec::new());
    let held: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM session WHERE root_session_id = 'x'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(held, 2, "the tree is there to purge");
    store.observe_effects();
    store.observe_meta_effects();
    let before_search = search_marks(&store);

    let purged = store.purge_sessions(&["x".to_string()]).unwrap();
    assert_eq!(purged.sessions, set(&["x", "x-child"]));
    assert!(purged.swept.is_empty(), "{purged:?}");
    assert_eq!(purged.projects, set(&["px"]));
    assert_eq!(purged.cursors, 2);
    assert_eq!(purged.messages, 4);

    let reference = without_x(Vec::new());
    let (expected, found) = (dump(&reference), dump(&store));
    assert!(expected == found, "{}", difference(&expected, &found));

    // The search worker is told to drop both sessions' documents.
    let marks = search_marks(&store);
    assert!(marks.is_superset(&set(&["x", "x-child"])), "{marks:?}");
    assert_eq!(
        marks
            .difference(&before_search)
            .cloned()
            .collect::<BTreeSet<_>>(),
        set(&["x", "x-child"])
            .difference(&before_search)
            .cloned()
            .collect(),
    );

    // Readers of the tree resync; the lists drop both rows and the project.
    let effects = store.drain_effects();
    let swept: BTreeSet<String> = effects
        .mutations
        .iter()
        .filter_map(|mutation| match mutation {
            Mutation::SessionSwept { session_id } => Some(session_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(swept, set(&["x", "x-child"]));
    assert!(
        effects
            .touched_sessions
            .is_superset(&set(&["x", "x-child"]))
    );
    assert!(effects.touched_projects.contains("px"));
    let meta = store.drain_meta_effects();
    assert_eq!(meta.sessions, set(&["x", "x-child"]));
    assert_eq!(meta.projects, set(&["px"]));

    // Asked again, it removes nothing more.
    let again = store.purge_sessions(&["x".to_string()]).unwrap();
    assert!(again.sessions.is_empty(), "{again:?}");
    assert!(store.drain_effects().mutations.is_empty());
    assert!(dump(&store) == expected);
}

#[test]
fn a_child_names_its_whole_tree_and_an_unknown_id_names_nothing() {
    let mut store = with_x(Vec::new(), Vec::new());
    let nothing = store.purge_sessions(&["nobody".to_string()]).unwrap();
    assert_eq!(
        nothing,
        rosetta_store::Purged {
            nanos: nothing.nanos,
            ..Default::default()
        }
    );
    let purged = store
        .purge_sessions(&["x-child".to_string(), "nobody".to_string()])
        .unwrap();
    assert_eq!(purged.sessions, set(&["x", "x-child"]));
    let (expected, found) = (dump(&without_x(Vec::new())), dump(&store));
    assert!(expected == found, "{}", difference(&expected, &found));
}

#[test]
fn a_row_a_purged_source_gave_another_session_goes_with_it_and_its_usage_is_folded_again() {
    // The source of `x` also carries a usage sample of `y`: in a projection
    // that never read `x`, `y` never had it.
    let mut store = with_x(vec![usage("y", "from-x", 1_000)], Vec::new());
    let tokens_of_y = |store: &Store| -> i64 {
        store
            .conn()
            .query_row(
                "SELECT COALESCE(SUM(in_tokens), 0) FROM usage_bucket WHERE session_id = 'y'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert_eq!(
        tokens_of_y(&store),
        1_040,
        "the sample of x's source counts for y"
    );
    store.observe_meta_effects();
    let purged = store.purge_sessions(&["x".to_string()]).unwrap();
    assert_eq!(purged.swept, set(&["y"]));
    assert_eq!(tokens_of_y(&store), 40);
    assert_eq!(store.drain_meta_effects().usage, set(&["y"]));
    assert!(search_marks(&store).contains("y"));
    let (expected, found) = (dump(&without_x(Vec::new())), dump(&store));
    assert!(expected == found, "{}", difference(&expected, &found));
}

#[test]
fn a_cold_build_is_never_purged() {
    let mut store = Store::open_in_memory_for_rebuild().unwrap();
    let refused = store.purge_sessions(&["x".to_string()]).unwrap_err();
    assert!(refused.to_string().contains("live projection"), "{refused}");
}
