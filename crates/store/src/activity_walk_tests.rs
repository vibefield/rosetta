//! The family walk under a stale statistic. rosetta gathers statistics only
//! when an import is finalized or rebuilt (`bulk::build_indexes`), so an
//! index whose import held no child session keeps `sqlite_stat1` saying that
//! `session_parent` holds one key ("N N") until its next rebuild, however
//! many children arrive after it. Planned from that statistic, a walk's
//! recursive step scans every session, once for each member it visits. Every
//! statement that walks a family, or reads one session's children, seeks
//! them on the index whatever the statistic says, so its cost does not grow
//! with the number of sessions the projection holds.

use rosetta_core::IngestOp;
use rosetta_core::rows::{
    MessageKind, MessageRow, RuntimeRow, SessionRole, SessionRow, StreamState,
};
use rosetta_core::timeline::{GroupDerivation, GroupKind, TimelineGroup};
use rusqlite::{Connection, StatementStatus};

use super::*;
use crate::turns::turn_spans_visible;
use crate::{Batch, Store};

const RUNTIME: &str = "rt";

/// Every statement that walks a session's family down its parent links.
fn walks() -> [(&'static str, &'static str); 4] {
    [
        ("activity", FAMILY_ACTIVITY),
        ("admitted activity", ADMITTED_FAMILY_ACTIVITY),
        ("turn rows", crate::turns::FAMILY_ROWS),
        ("admitted turn rows", crate::turns::ADMITTED_FAMILY_ROWS),
    ]
}

/// Every statement that reads one session's children by their parent.
fn child_reads() -> [(&'static str, &'static str); 3] {
    [
        ("workflow profiles", crate::queries::workflows::PROFILES),
        (
            "admitted workflow profiles",
            crate::queries::workflows::PROFILES_ADMITTED,
        ),
        ("workflow meta", crate::timeline_meta::WORKFLOW_META),
    ]
}

fn runtime() -> IngestOp {
    IngestOp::Runtime(RuntimeRow {
        id: RUNTIME.into(),
        kind: "claude-code".into(),
        data_root: "~/.claude".into(),
        enabled: true,
        account: None,
        config: None,
        skills: None,
        versions_seen: None,
        discovered_at: 1,
        label: None,
        provenance: Default::default(),
    })
}

fn session_row(id: &str, parent: Option<&str>, root: &str) -> IngestOp {
    IngestOp::SessionMeta(SessionRow {
        id: id.into(),
        native_session_id: id.into(),
        runtime_id: RUNTIME.into(),
        project_id: None,
        cwd: None,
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
        started_at: 1,
        updated_at: 1,
        activity: None,
        stream_state: StreamState::Indexed,
    })
}

fn message_row(session: &str, at: i64) -> MessageRow {
    MessageRow {
        timeline_id: format!("{session}-0"),
        session_id: session.into(),
        ordinal: 0,
        kind: MessageKind::Agent,
        subtype: None,
        uuid: None,
        parent_uuid: None,
        ts: Some(at),
        model: Some("model".into()),
        effort: None,
        content: Some(format!("{session} answered")),
        tool: None,
        attachments: Vec::new(),
        citations: Vec::new(),
        group: Some(TimelineGroup {
            id: format!("{session}-turn"),
            kind: GroupKind::HumanTurn,
            derivation: GroupDerivation::Native,
        }),
        response: None,
        block_index: None,
        branch_tool_id: None,
        usage: None,
        agent_version: None,
        src_cursor: None,
        src_offset: None,
    }
}

fn statistic(conn: &Connection) -> String {
    conn.query_row(
        "SELECT stat FROM sqlite_stat1 WHERE idx = 'session_parent'",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

/// The sessions [`stale`] holds for `sessions` top-level ones.
fn held(sessions: usize) -> usize {
    sessions + 3 + sessions / 10
}

/// `sessions` top-level sessions, the first with three below it (two
/// children and a grandchild) and one in ten of the others with a child of
/// its own, each with one message; and the statistics an import of the
/// top-level sessions alone leaves: `session_parent` holds one key over
/// `sessions` rows.
fn stale(sessions: usize) -> Store {
    let mut store = Store::open_in_memory().unwrap();
    let mut ops = vec![runtime()];
    let mut rows = Vec::new();
    for index in 0..sessions {
        let id = format!("s{index:05}");
        ops.push(session_row(&id, None, &id));
        rows.push(message_row(&id, 1_000 + index as i64));
    }
    for (id, parent) in [("c1", "s00000"), ("c2", "s00000"), ("g1", "c1")] {
        ops.push(session_row(id, Some(parent), "s00000"));
        rows.push(message_row(id, 500));
    }
    for index in (5..sessions).step_by(10) {
        let (id, parent) = (format!("k{index:05}"), format!("s{index:05}"));
        ops.push(session_row(&id, Some(&parent), &parent));
        rows.push(message_row(&id, 600));
    }
    ops.extend(rows.into_iter().flat_map(IngestOp::project_message));
    store
        .apply(&Batch {
            ops,
            ..Batch::default()
        })
        .unwrap();
    let conn = store.conn();
    conn.execute_batch("ANALYZE;").unwrap();
    conn.execute(
        "UPDATE sqlite_stat1 SET stat = ?1 WHERE idx = 'session_parent'",
        [format!("{sessions} {sessions}")],
    )
    .unwrap();
    // The planner reads the statistics again only when told to.
    conn.execute_batch("ANALYZE sqlite_schema;").unwrap();
    assert_eq!(statistic(conn), format!("{sessions} {sessions}"));
    store
}

/// The plan SQLite makes for `sql`, one detail line per step.
fn plan(conn: &Connection, sql: &str) -> Vec<String> {
    let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let nulls = vec![rusqlite::types::Null; statement.parameter_count()];
    statement
        .query_map(rusqlite::params_from_iter(nulls), |row| row.get(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// What the cached statement `sql` cost SQLite since it was last asked:
/// virtual machine steps, which count work and not time.
fn steps(conn: &Connection, sql: &str) -> i64 {
    i64::from(
        conn.prepare_cached(sql)
            .unwrap()
            .reset_status(StatementStatus::VmStep),
    )
}

#[test]
fn every_family_walk_seeks_its_index_whatever_the_statistic_says() {
    let store = stale(2_000);
    let conn = store.conn();
    for (name, sql) in walks().into_iter().chain(child_reads()) {
        let plan = plan(conn, sql);
        assert!(
            plan.iter()
                .any(|step| step.starts_with("SEARCH child USING INDEX session_parent")),
            "{name} seeks the children by their parent: {plan:#?}"
        );
        assert!(
            !plan
                .iter()
                .any(|step| step.starts_with("SCAN child") || step.starts_with("SCAN session")),
            "{name} scans no session: {plan:#?}"
        );
    }
    // A walk's members then seek their own rows: the message table is never
    // the loop that drives it.
    for (name, sql) in walks() {
        let plan = plan(conn, sql);
        assert!(
            !plan.iter().any(|step| step.starts_with("SCAN m")),
            "{name} scans no message: {plan:#?}"
        );
    }
}

#[test]
fn a_family_walk_costs_the_same_over_any_number_of_sessions() {
    let costs = |sessions: usize| -> Vec<(&'static str, i64)> {
        let store = stale(sessions);
        let conn = store.conn();
        let family = Some(SessionActivity {
            first_at: 500,
            last_at: 1_000,
        });
        let mut costs = Vec::new();
        for (hide_pending, activity, turns) in [
            (false, FAMILY_ACTIVITY, crate::turns::FAMILY_ROWS),
            (
                true,
                ADMITTED_FAMILY_ACTIVITY,
                crate::turns::ADMITTED_FAMILY_ROWS,
            ),
        ] {
            steps(conn, activity);
            assert_eq!(
                session_activity(conn, "s00000", hide_pending).unwrap(),
                family
            );
            costs.push((activity, steps(conn, activity)));
            steps(conn, turns);
            let spans =
                turn_spans_visible(conn, "s00000", 0, 10_000, 60_000, hide_pending).unwrap();
            assert_eq!(spans.len(), 4, "one turn for each member: {spans:?}");
            costs.push((turns, steps(conn, turns)));
        }
        costs
    };
    let small = costs(100);
    let large = costs(2_000);
    for ((sql, few), (_, many)) in small.into_iter().zip(large) {
        assert!(few > 0, "the walk ran: {sql}");
        // Twenty times the sessions; the walk visits the same four.
        assert!(
            many < 2 * few,
            "{few} steps over 100 sessions became {many} over 2,000: {sql}"
        );
    }
}

/// The proof that the hint can never name a missing index, pinned: the base
/// DDL every open runs creates it, no cold load drops it, and a file whose
/// index was dropped by hand has it again at its next open, before any read.
#[test]
fn every_projection_open_holds_the_family_index() {
    let held = |conn: &Connection| -> bool {
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'index' AND name = 'session_parent'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    };
    assert!(crate::schema::DDL.contains("CREATE INDEX IF NOT EXISTS session_parent"));
    assert!(!crate::schema::BULK_DROP_INDEXES.contains("session_parent"));
    assert!(held(Store::open_in_memory().unwrap().conn()));
    assert!(held(Store::open_in_memory_for_rebuild().unwrap().conn()));
    assert!(held(
        Store::open_in_memory_for_cold_planning().unwrap().conn()
    ));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("projection.sqlite");
    assert!(held(Store::open(&path).unwrap().conn()));
    let drop_by_hand = || {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("DROP INDEX session_parent;").unwrap();
        assert!(!held(&conn));
    };
    drop_by_hand();
    assert!(held(Store::open(&path).unwrap().conn()));
    drop_by_hand();
    assert!(held(Store::open_progressive(&path).unwrap().conn()));
}

/// The walk up a session's parents reads each parent by its key, so its
/// cost does not grow with the number of sessions, or of children, the
/// projection holds.
#[test]
fn the_walk_up_reads_each_parent_by_its_key_over_any_number_of_sessions() {
    let plan = plan(stale(2_000).conn(), ANCESTORS);
    assert!(
        plan.iter()
            .any(|step| step.starts_with("SEARCH s USING") && step.ends_with("(id=?)")),
        "each parent is read by its key: {plan:#?}"
    );
    assert!(
        !plan
            .iter()
            .any(|step| step.contains("session_parent") || step.starts_with("SCAN s")),
        "no step reads the children: {plan:#?}"
    );
    let cost = |sessions: usize| -> i64 {
        let store = stale(sessions);
        let conn = store.conn();
        steps(conn, ANCESTORS);
        assert_eq!(ancestors(conn, "g1").unwrap(), ["g1", "c1", "s00000"]);
        assert_eq!(ancestors(conn, "k00015").unwrap(), ["k00015", "s00015"]);
        steps(conn, ANCESTORS)
    };
    let (few, many) = (cost(100), cost(2_000));
    assert!(
        many < 2 * few,
        "{few} steps over 100 sessions became {many} over 2,000"
    );
}

/// What a warm start's skim reads of the projection: every session's
/// readiness for the runtime, in one statement whose cost per session does
/// not grow with the number of sessions.
#[test]
fn a_runtime_reads_its_sessions_readiness_in_one_statement() {
    let cost = |sessions: usize| -> i64 {
        let store = stale(sessions);
        let conn = store.conn();
        conn.execute(
            "UPDATE session SET stream_state = 'streaming' WHERE id = 's00001'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE session SET stream_state = 'pending' WHERE id = 'c2'",
            [],
        )
        .unwrap();
        steps(conn, crate::queries::RUNTIME_STREAM_STATES);
        let states = crate::queries::session_stream_states(conn, RUNTIME).unwrap();
        let cost = steps(conn, crate::queries::RUNTIME_STREAM_STATES);
        assert_eq!(states.len(), held(sessions));
        for (id, state) in &states {
            assert_eq!(
                crate::queries::session_stream_state(conn, id).unwrap(),
                Some(*state),
                "{id}"
            );
        }
        assert_eq!(states["s00001"], StreamState::Streaming);
        assert_eq!(states["c2"], StreamState::Pending);
        assert!(
            crate::queries::session_stream_states(conn, "another")
                .unwrap()
                .is_empty()
        );
        cost
    };
    let few = cost(100);
    let many = cost(2_000);
    // Per session, the larger projection costs no more than the smaller.
    let (small, large) = (held(100) as i64, held(2_000) as i64);
    assert!(
        many * small <= few * large,
        "{few} steps for {small} sessions, {many} for {large}"
    );
}

/// A projection whose index was dropped by hand still answers every walk,
/// with the same rows: each statement falls back to the plan the statistic
/// picks.
#[test]
fn a_projection_without_the_family_index_still_answers_every_walk() {
    let intact = stale(50);
    let bare = stale(50);
    bare.conn()
        .execute_batch("DROP INDEX session_parent;")
        .unwrap();
    for (name, sql) in walks().into_iter().chain(child_reads()) {
        let error = bare.conn().prepare(sql).map(|_| ()).unwrap_err();
        assert!(
            error.to_string().contains("no such index"),
            "{name}: {error}"
        );
        prepare_family(bare.conn(), sql)
            .unwrap_or_else(|error| panic!("{name} falls back: {error}"));
    }
    for hide_pending in [false, true] {
        for id in ["s00000", "c1", "g1", "s00007", "missing"] {
            assert_eq!(
                session_activity(bare.conn(), id, hide_pending).unwrap(),
                session_activity(intact.conn(), id, hide_pending).unwrap(),
                "{id}"
            );
            assert_eq!(
                turn_spans_visible(bare.conn(), id, 0, 10_000, 60_000, hide_pending).unwrap(),
                turn_spans_visible(intact.conn(), id, 0, 10_000, 60_000, hide_pending).unwrap(),
                "{id}"
            );
        }
    }
}
