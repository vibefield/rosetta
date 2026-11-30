//! A re-skim leaves out of its metadata batch the upserts that would change
//! nothing (`Store::retain_changing_metadata`). That judgement restates the
//! upserts' merge rules, so it is held here to the SQL itself: for every
//! standing row and candidate below, an op left out leaves each session and
//! project row byte for byte as it stood. The title and project merges are
//! worked exactly, so there an op that is kept must also change its row; a
//! session row is left out only when every column is equal, which may keep
//! an upsert that would merge to nothing.

use rosetta_core::IngestOp;
use rosetta_core::rows::{
    ProjectRow, RuntimeRow, SessionDelegation, SessionRole, SessionRow, SessionTitleRow,
    StreamState, TitleKind,
};
use rosetta_store::{Batch, Store};

fn runtime() -> IngestOp {
    IngestOp::Runtime(RuntimeRow {
        id: "rt1".into(),
        kind: "claude-code".into(),
        data_root: "~/.claude".into(),
        enabled: true,
        account: None,
        config: None,
        skills: None,
        versions_seen: None,
        discovered_at: 1_000,
        label: None,
        provenance: Default::default(),
    })
}

fn project(id: &str, name: &str, roots: &[&str], git_repo: Option<&str>) -> ProjectRow {
    ProjectRow {
        id: id.into(),
        name: name.into(),
        root_paths: roots.iter().map(|root| (*root).to_owned()).collect(),
        git_repo: git_repo.map(str::to_owned),
    }
}

fn session(id: &str) -> SessionRow {
    SessionRow {
        id: id.into(),
        native_session_id: format!("native-{id}"),
        runtime_id: "rt1".into(),
        project_id: Some("p1".into()),
        cwd: Some("/w/one".into()),
        parent_session_id: None,
        delegation: None,
        root_session_id: id.into(),
        role: SessionRole::Main,
        title: None,
        summary: Some("a summary".into()),
        started_at: 100,
        updated_at: 200,
        activity: None,
        stream_state: StreamState::Streaming,
    }
}

fn delegation(team: &str) -> SessionDelegation {
    SessionDelegation {
        parent_tool_native_id: Some("toolu_1".into()),
        workflow_run_id: None,
        team: Some(team.into()),
        color: None,
        configured_model: None,
    }
}

/// Every session and project row, as text, in id order.
fn rows(store: &Store) -> Vec<String> {
    let mut rows = Vec::new();
    for sql in [
        "SELECT * FROM session ORDER BY id",
        "SELECT * FROM project ORDER BY id",
    ] {
        let mut statement = store.conn().prepare(sql).unwrap();
        let columns = statement.column_count();
        let mut query = statement.query([]).unwrap();
        while let Some(row) = query.next().unwrap() {
            let values: Vec<rusqlite::types::Value> =
                (0..columns).map(|index| row.get(index).unwrap()).collect();
            rows.push(format!("{values:?}"));
        }
    }
    rows
}

/// Stand `setup` (then `sql`) in a fresh projection, ask whether `candidate`
/// is left out, apply it anyway, and say whether any row changed.
fn judge(setup: &[IngestOp], sql: &str, candidate: &IngestOp) -> (bool, bool) {
    let mut store = Store::open_in_memory().unwrap();
    let mut ops = vec![runtime()];
    ops.extend(setup.iter().cloned());
    store
        .apply(&Batch {
            ops,
            ..Batch::default()
        })
        .unwrap();
    if !sql.is_empty() {
        store.conn().execute_batch(sql).unwrap();
    }
    let before = rows(&store);
    let mut ops = vec![candidate.clone()];
    let left_out = store.retain_changing_metadata("rt1", &mut ops).unwrap() == 1;
    assert_eq!(ops.is_empty(), left_out);
    store
        .apply(&Batch {
            ops: vec![candidate.clone()],
            ..Batch::default()
        })
        .unwrap();
    (left_out, rows(&store) != before)
}

#[test]
fn a_session_upsert_is_left_out_only_when_it_changes_nothing() {
    let mut standing = session("s1");
    standing.parent_session_id = Some("s0".into());
    standing.root_session_id = "s0".into();
    standing.role = SessionRole::Subagent;
    standing.delegation = Some(delegation("blue"));
    standing.title = Some("Middle".into());
    let setup = [
        IngestOp::Project(project("p1", "one", &["/w/one"], None)),
        IngestOp::Project(project("p2", "two", &["/w/two"], None)),
        IngestOp::SessionMeta(session("s0")),
        IngestOp::SessionMeta(standing.clone()),
    ];
    type Edit = fn(&mut SessionRow);
    let variants: [(&str, Edit); 22] = [
        ("identical", |_| {}),
        ("no project", |row| row.project_id = None),
        ("another project", |row| row.project_id = Some("p2".into())),
        ("no cwd", |row| row.cwd = None),
        ("another cwd", |row| row.cwd = Some("/w/two".into())),
        ("no parent", |row| row.parent_session_id = None),
        ("own root", |row| row.root_session_id = "s1".into()),
        ("main role", |row| row.role = SessionRole::Main),
        ("team role", |row| row.role = SessionRole::Team),
        ("no delegation", |row| row.delegation = None),
        ("another team", |row| {
            row.delegation = Some(delegation("red"))
        }),
        ("no summary", |row| row.summary = None),
        ("another summary", |row| row.summary = Some("b".into())),
        ("started earlier", |row| row.started_at = 99),
        ("started later", |row| row.started_at = 101),
        ("updated earlier", |row| row.updated_at = 199),
        ("updated later", |row| row.updated_at = 201),
        ("indexed", |row| row.stream_state = StreamState::Indexed),
        ("no title", |row| row.title = None),
        ("a title that wins", |row| {
            row.title = Some("Aardvark".into())
        }),
        ("a title that loses", |row| row.title = Some("Zebra".into())),
        ("new session", |row| {
            row.id = "s2".into();
            row.native_session_id = "native-s2".into();
        }),
    ];
    for (label, edit) in variants {
        let mut candidate = standing.clone();
        edit(&mut candidate);
        let (left_out, changed) = judge(&setup, "", &IngestOp::SessionMeta(candidate));
        assert!(
            !(left_out && changed),
            "{label}: left out, yet the upsert changed a row"
        );
        if matches!(label, "identical" | "no title" | "a title that loses") {
            assert!(left_out, "{label}: an upsert that changes nothing is kept");
        }
        if matches!(label, "new session" | "a title that wins" | "updated later") {
            assert!(!left_out, "{label}: kept");
        }
    }

    // A title the stream had selected, re-offered by the skim: the upsert
    // clears its source cursor, so it is kept.
    let (left_out, changed) = judge(
        &setup,
        "UPDATE session SET title_src_cursor = 7 WHERE id = 's1'",
        &IngestOp::SessionMeta(standing.clone()),
    );
    assert!(changed && !left_out);
}

#[test]
fn a_title_candidate_is_left_out_exactly_when_it_would_lose() {
    let titled = |kind: TitleKind| {
        IngestOp::SessionTitle(SessionTitleRow {
            session_id: "s1".into(),
            title: "m".into(),
            kind,
            at: 100,
        })
    };
    let base = [
        IngestOp::Project(project("p1", "one", &["/w/one"], None)),
        IngestOp::SessionMeta(session("s1")),
    ];
    let standings: Vec<(&str, Vec<IngestOp>, &str)> = vec![
        ("untitled", base.to_vec(), ""),
        (
            "generated",
            [base.to_vec(), vec![titled(TitleKind::Generated)]].concat(),
            "",
        ),
        (
            "generated by the stream",
            [base.to_vec(), vec![titled(TitleKind::Generated)]].concat(),
            "UPDATE session SET title_src_cursor = 7",
        ),
        (
            "explicit",
            [base.to_vec(), vec![titled(TitleKind::Explicit)]].concat(),
            "",
        ),
        (
            "undated",
            [base.to_vec(), vec![titled(TitleKind::Generated)]].concat(),
            "UPDATE session SET title_at = NULL",
        ),
    ];
    let mut kept = 0;
    let mut left = 0;
    for (label, setup, sql) in &standings {
        for kind in [
            TitleKind::Fallback,
            TitleKind::Generated,
            TitleKind::Explicit,
        ] {
            for at in [99, 100, 101] {
                for title in ["a", "m", "z"] {
                    let candidate = IngestOp::SessionTitle(SessionTitleRow {
                        session_id: "s1".into(),
                        title: title.into(),
                        kind,
                        at,
                    });
                    let (left_out, changed) = judge(setup, sql, &candidate);
                    assert_eq!(
                        left_out, !changed,
                        "{label}: {kind:?} {title:?} at {at}: left out {left_out}, changed {changed}"
                    );
                    if left_out { left += 1 } else { kept += 1 }
                }
            }
        }
    }
    assert!(kept > 0 && left > 0, "kept {kept}, left out {left}");
}

#[test]
fn a_project_upsert_is_left_out_exactly_when_it_changes_nothing() {
    let mut kept = 0;
    let mut left = 0;
    for git_standing in [None, Some("g")] {
        let setup = [IngestOp::Project(project(
            "p1",
            "m",
            &["/a", "/b"],
            git_standing,
        ))];
        for name in ["a", "m", "z"] {
            for roots in [&["/a"][..], &["/b", "/a"], &["/c"], &[]] {
                for git_repo in [None, Some("a"), Some("g"), Some("z")] {
                    let candidate = IngestOp::Project(project("p1", name, roots, git_repo));
                    let (left_out, changed) = judge(&setup, "", &candidate);
                    assert_eq!(
                        left_out, !changed,
                        "{git_standing:?}: {name:?} {roots:?} {git_repo:?}: left out {left_out}, changed {changed}"
                    );
                    if left_out { left += 1 } else { kept += 1 }
                }
            }
        }
    }
    assert!(kept > 0 && left > 0, "kept {kept}, left out {left}");

    // A project named twice in one batch keeps both: the second meets the
    // row the first may have moved.
    let mut store = Store::open_in_memory().unwrap();
    store
        .apply(&Batch {
            ops: vec![
                runtime(),
                IngestOp::Project(project("p1", "m", &["/a"], None)),
            ],
            ..Batch::default()
        })
        .unwrap();
    let same = IngestOp::Project(project("p1", "m", &["/a"], None));
    let mut ops = vec![same.clone(), same];
    assert_eq!(store.retain_changing_metadata("rt1", &mut ops).unwrap(), 0);
}

/// A store whose batches are replayed elsewhere keeps every op: a cold
/// planner judges nothing.
#[test]
fn a_planning_store_keeps_the_batch_whole() {
    let mut store = Store::open_in_memory_for_cold_planning().unwrap();
    let ops = vec![
        runtime(),
        IngestOp::Project(project("p1", "one", &["/w/one"], None)),
        IngestOp::SessionMeta(session("s1")),
    ];
    store
        .apply(&Batch {
            ops: ops.clone(),
            ..Batch::default()
        })
        .unwrap();
    let mut again = ops.clone();
    assert_eq!(
        store.retain_changing_metadata("rt1", &mut again).unwrap(),
        0
    );
    assert_eq!(again.len(), ops.len());
}
