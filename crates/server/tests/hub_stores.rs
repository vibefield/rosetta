//! The hub across stores: one metadata mirror per store, merged into the one
//! view every list, snapshot and meta diff reads. A session is answered from
//! its OWNER (the first store in record order that holds it listed and
//! published, never the first that would select it), a project's root paths
//! are unioned, a runtime is enabled when any store's is, and one store,
//! `_home`, reached through today's methods is today's hub.

use std::path::PathBuf;
use std::sync::Arc;

use rosetta_core::IngestOp;
use rosetta_core::html_artifacts::{HtmlArtifactPublication, identity};
use rosetta_core::rows::{
    MessageKind, MessageRow, ProjectRow, RuntimeRow, SessionRole, SessionRow, SessionUsageRow,
    StreamState, TokenSnapshot,
};
use rosetta_search::{Fts5SidecarSearch, SearchBackend};
use rosetta_server::hub::RemovedStore;
use rosetta_server::{
    AppState, BoostLedger, ControlError, DaemonHealth, HOME_STORE, Hub, HubConfig, HubItem,
    ProjectionReader, RawCommandReader, StoreControl, StoreHandle, StoreSet, Subscription,
};
use rosetta_store::hot::{MetaMirror, Mutation};
use rosetta_store::{Batch, CheckpointUpdate, SourceMode, SourceWrite, Store, queries};

fn runtime(data_root: &str) -> RuntimeRow {
    RuntimeRow {
        id: "rt1".into(),
        kind: "claude-code".into(),
        data_root: data_root.into(),
        enabled: true,
        account: None,
        config: None,
        skills: None,
        versions_seen: None,
        discovered_at: 1_000,
        label: None,
        provenance: Default::default(),
    }
}

fn project(id: &str, name: &str, paths: &[&str]) -> ProjectRow {
    ProjectRow {
        id: id.into(),
        name: name.into(),
        root_paths: paths.iter().map(|path| path.to_string()).collect(),
        git_repo: None,
    }
}

fn session(id: &str, project: &str, title: &str, state: StreamState) -> SessionRow {
    SessionRow {
        id: id.into(),
        native_session_id: format!("native-{id}"),
        runtime_id: "rt1".into(),
        project_id: Some(project.into()),
        cwd: Some("/w/app".into()),
        parent_session_id: None,
        delegation: None,
        root_session_id: id.into(),
        role: SessionRole::Main,
        title: Some(title.into()),
        summary: None,
        started_at: 10_000,
        updated_at: 10_000,
        activity: None,
        stream_state: state,
    }
}

fn message(session_id: &str, timeline_id: &str) -> MessageRow {
    MessageRow {
        timeline_id: timeline_id.into(),
        session_id: session_id.into(),
        ordinal: 0,
        kind: MessageKind::User,
        subtype: None,
        uuid: None,
        parent_uuid: None,
        ts: Some(3_600_000),
        model: None,
        effort: None,
        content: Some(format!("content of {timeline_id}")),
        tool: None,
        attachments: Vec::new(),
        citations: Vec::new(),
        group: None,
        response: None,
        block_index: None,
        branch_tool_id: None,
        usage: None,
        agent_version: None,
        src_cursor: None,
        src_offset: None,
    }
}

fn publication(session_id: &str, name: &str) -> HtmlArtifactPublication {
    HtmlArtifactPublication {
        id: identity(&["publication", session_id, name]),
        artifact_id: identity(&["artifact", session_id, name]),
        session_id: session_id.into(),
        timeline_id: name.into(),
        title: name.into(),
        filename: format!("{name}.html"),
        path: Some(format!("/w/app/{name}.html")),
        url: None,
        native_id: None,
        version: None,
        published_at: Some(5),
        source_offset: 10,
        description: None,
        dropped_files: Some(0),
        icon: None,
    }
}

/// One store's projection, in memory, observing both effect tiers.
struct Db {
    store: Store,
}

impl Db {
    fn new(ops: Vec<IngestOp>) -> Self {
        let mut store = Store::open_in_memory().unwrap();
        store.observe_effects();
        store.observe_meta_effects();
        store
            .apply(&Batch {
                ops,
                ..Batch::default()
            })
            .unwrap();
        Self { store }
    }

    /// A store with runtime `rt1`, the projects given, and the sessions.
    fn holding(projects: &[ProjectRow], sessions: &[SessionRow]) -> Self {
        let mut ops = vec![IngestOp::Runtime(runtime("~/.agent"))];
        ops.extend(projects.iter().cloned().map(IngestOp::Project));
        ops.extend(sessions.iter().cloned().map(IngestOp::SessionMeta));
        Self::new(ops)
    }

    fn apply(&mut self, ops: Vec<IngestOp>) {
        self.store
            .apply(&Batch {
                ops,
                ..Batch::default()
            })
            .unwrap();
    }

    /// The source cursor of one session's transcript.
    fn cursor(&mut self, session_id: &str) -> i64 {
        let path = format!("p/{session_id}.jsonl");
        if let Some(cursor) = queries::cursor_state(self.store.conn(), "rt1", &path).unwrap() {
            return cursor.id;
        }
        self.store
            .apply(&Batch {
                checkpoints: vec![CheckpointUpdate {
                    runtime_id: "rt1".into(),
                    stream: "transcript".into(),
                    path: path.clone(),
                    session_id: Some(session_id.into()),
                    expected: None,
                    next: "blob-v0".into(),
                    updated_at: Some(1),
                }],
                ..Batch::default()
            })
            .unwrap();
        queries::cursor_state(self.store.conn(), "rt1", &path)
            .unwrap()
            .unwrap()
            .id
    }

    fn write(&mut self, session_id: &str, timeline_id: &str, generation: u64, mode: SourceMode) {
        let cursor = self.cursor(session_id);
        self.store
            .apply(&Batch {
                ops: IngestOp::project_message(message(session_id, timeline_id)),
                checkpoints: vec![],
                source: Some(SourceWrite {
                    cursor_id: cursor,
                    session_id: session_id.into(),
                    generation,
                    first_sequence: 0,
                    mode,
                }),
            })
            .unwrap();
    }

    fn append(&mut self, session_id: &str, timeline_id: &str) {
        self.write(session_id, timeline_id, 0, SourceMode::Append);
    }

    /// Replace the session's transcript with a new generation: the store
    /// sweeps the old one.
    fn rewrite(&mut self, session_id: &str, timeline_id: &str, generation: u64) {
        self.write(session_id, timeline_id, generation, SourceMode::Stage);
        let cursor = self.cursor(session_id);
        self.store
            .apply(&Batch {
                ops: vec![],
                checkpoints: vec![],
                source: Some(SourceWrite {
                    cursor_id: cursor,
                    session_id: session_id.into(),
                    generation,
                    first_sequence: 1,
                    mode: SourceMode::Activate,
                }),
            })
            .unwrap();
    }

    /// The metadata drain-and-absorb, as a store's writer runs it.
    fn pump_meta(&mut self, hub: &Hub, name: &str) -> usize {
        self.store.drain_effects();
        let effects = self.store.drain_meta_effects();
        hub.absorb_meta_store(name, self.store.conn(), effects)
            .unwrap()
    }

    /// The row drain-and-absorb, as a live store's writer runs it.
    fn pump(&mut self, hub: &Hub, name: &str, now: i64) -> rosetta_server::AbsorbReport {
        self.store.drain_meta_effects();
        let effects = self.store.drain_effects();
        hub.absorb_store(name, self.store.conn(), effects, now)
            .unwrap()
    }

    fn warm(&mut self, hub: &Hub, name: &str) {
        hub.warm_store(name, self.store.conn()).unwrap();
        self.store.drain_effects();
        self.store.drain_meta_effects();
    }
}

fn hub_over(stores: &mut [(&str, &mut Db)]) -> Hub {
    let hub = Hub::new(HubConfig::default(), 1);
    hub.set_stores(stores.iter().map(|(name, _)| name.to_string()).collect());
    for (name, db) in stores.iter_mut() {
        db.warm(&hub, name);
    }
    hub
}

/// Every item a subscriber holds right now.
fn items(subscription: &Subscription) -> Vec<HubItem> {
    let mut seen = Vec::new();
    while let Some(item) = subscription.try_recv() {
        seen.push(item);
    }
    seen
}

fn mutations(subscription: &Subscription) -> Vec<Mutation> {
    items(subscription)
        .into_iter()
        .filter_map(|item| match item {
            HubItem::Mutation { mutation, .. } => Some(mutation.as_ref().clone()),
            HubItem::Resync => None,
        })
        .collect()
}

fn usage_moved(root: &str) -> Mutation {
    Mutation::UsageMoved {
        root_session_id: Some(root.into()),
    }
}

fn sorted_ids(rows: Vec<SessionRow>) -> Vec<String> {
    let mut ids: Vec<String> = rows.into_iter().map(|row| row.id).collect();
    ids.sort();
    ids
}

#[test]
fn two_stores_list_the_sessions_of_both_in_todays_order() {
    // Rule: the lists merge every store; their order is today's (most recent
    // conversation first), never the stores' order.
    let mut alpha = Db::holding(
        &[project("p1", "app", &["/w/app"])],
        &[session("a1", "p1", "in alpha", StreamState::Streaming)],
    );
    let mut beta = Db::holding(
        &[project("p1", "app", &["/w/app"])],
        &[session("b1", "p1", "in beta", StreamState::Streaming)],
    );
    beta.append("b1", "m1");
    let hub = hub_over(&mut [("alpha", &mut alpha), ("beta", &mut beta)]);

    let mut sessions = hub.sessions();
    sessions.sort_by(SessionRow::compare_recent);
    assert_eq!(
        sessions
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        ["b1", "a1"],
        "the session with conversation comes first, though its store is second"
    );
    assert_eq!(hub.projects().len(), 1, "one project, held by both stores");
    assert_eq!(hub.runtimes().len(), 1, "one runtime, held by both stores");
    assert_eq!(hub.owner("a1").as_deref(), Some("alpha"));
    assert_eq!(hub.owner("b1").as_deref(), Some("beta"));
    assert_eq!(hub.owned_count("alpha"), 1);
    assert_eq!(hub.owned_count("beta"), 1);
}

#[test]
fn a_session_two_stores_hold_is_answered_from_its_owner() {
    // Rule: a session both stores hold is the first store's in record order;
    // a new order moves the owner, publishes the owner's row and resyncs the
    // session's readers once.
    let p1 = project("p1", "app", &["/w/app"]);
    let mut alpha = Db::holding(
        std::slice::from_ref(&p1),
        &[session("x", "p1", "from alpha", StreamState::Streaming)],
    );
    let mut beta = Db::holding(
        std::slice::from_ref(&p1),
        &[session("x", "p1", "from beta", StreamState::Indexed)],
    );
    let hub = hub_over(&mut [("alpha", &mut alpha), ("beta", &mut beta)]);
    assert_eq!(hub.owner("x").as_deref(), Some("alpha"));
    assert_eq!(
        hub.session("x").unwrap().title.as_deref(),
        Some("from alpha")
    );
    assert_eq!(hub.sessions().len(), 1, "one row for the session, not two");

    let meta = hub.subscribe_meta();
    let (reader, _stamp) = hub.subscribe_session("x", 5);
    hub.set_stores(vec!["beta".into(), "alpha".into()]);
    assert_eq!(hub.owner("x").as_deref(), Some("beta"));
    assert_eq!(
        hub.session("x").unwrap().title.as_deref(),
        Some("from beta")
    );
    assert_eq!(items(&reader), [HubItem::Resync], "one resync at the move");
    let seen = mutations(&meta);
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[0], usage_moved("x"), "its usage is read from beta now");
    assert!(
        matches!(&seen[1], Mutation::Session(row) if row.title.as_deref() == Some("from beta"))
    );
    assert_eq!(hub.owned_count("beta"), 1);
    assert_eq!(hub.owned_count("alpha"), 0);
}

#[test]
fn the_owner_holds_a_session_and_never_selects_it() {
    // Rule (settled): the owner is the first store in order that HOLDS the
    // session listed and published. Store alpha is first, and its sources
    // would select X; the hub is never told so, and alpha does not hold X.
    let p1 = project("p1", "app", &["/w/app"]);
    let mut alpha = Db::holding(
        std::slice::from_ref(&p1),
        &[session("a1", "p1", "alpha's own", StreamState::Streaming)],
    );
    let mut beta = Db::holding(
        std::slice::from_ref(&p1),
        &[session("x", "p1", "from beta", StreamState::Streaming)],
    );
    let hub = hub_over(&mut [("alpha", &mut alpha), ("beta", &mut beta)]);
    assert_eq!(hub.owner("x").as_deref(), Some("beta"));
    assert_eq!(
        hub.session("x").unwrap().title.as_deref(),
        Some("from beta")
    );

    let meta = hub.subscribe_meta();
    let (reader, _stamp) = hub.subscribe_session("x", 5);

    // alpha copies X in, still pending: not listed and published there, so
    // beta still answers it and nobody hears a thing.
    alpha.apply(vec![IngestOp::SessionMeta(session(
        "x",
        "p1",
        "from alpha",
        StreamState::Pending,
    ))]);
    assert_eq!(alpha.pump_meta(&hub, "alpha"), 0);
    assert_eq!(hub.owner("x").as_deref(), Some("beta"));
    assert_eq!(
        hub.session("x").unwrap().title.as_deref(),
        Some("from beta")
    );
    assert!(items(&reader).is_empty());
    assert!(items(&meta).is_empty());

    // alpha publishes X: alpha owns it now, its row is the one answered, and
    // the session's reader got exactly one resync at the move.
    alpha
        .store
        .set_session_stream_state("x", StreamState::Streaming)
        .unwrap();
    assert_eq!(alpha.pump_meta(&hub, "alpha"), 2);
    assert_eq!(hub.owner("x").as_deref(), Some("alpha"));
    assert_eq!(
        hub.session("x").unwrap().title.as_deref(),
        Some("from alpha")
    );
    assert_eq!(items(&reader), [HubItem::Resync]);
    let seen = mutations(&meta);
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(
        seen[0],
        usage_moved("x"),
        "its usage is read from alpha now"
    );
    assert!(
        matches!(&seen[1], Mutation::Session(row) if row.title.as_deref() == Some("from alpha"))
    );
}

#[test]
fn a_sessions_usage_is_told_of_by_the_store_that_owns_it() {
    // Rule: what another store records of a session is not what a reader is
    // answered, so nobody hears of it before that store owns the session.
    let p1 = project("p1", "app", &["/w/app"]);
    let x = session("x", "p1", "in both", StreamState::Streaming);
    let mut alpha = Db::holding(std::slice::from_ref(&p1), std::slice::from_ref(&x));
    let mut beta = Db::holding(std::slice::from_ref(&p1), std::slice::from_ref(&x));
    let hub = hub_over(&mut [("alpha", &mut alpha), ("beta", &mut beta)]);
    let meta = hub.subscribe_meta();
    let used = || {
        vec![IngestOp::SessionUsage(SessionUsageRow {
            session_id: "x".into(),
            key: "step-1".into(),
            ts: 3_600_000,
            model: None,
            tokens: TokenSnapshot {
                input: Some(5),
                ..TokenSnapshot::default()
            },
            identity: None,
        })]
    };
    beta.apply(used());
    beta.pump_meta(&hub, "beta");
    let seen = mutations(&meta);
    assert!(!seen.contains(&usage_moved("x")), "{seen:?}");
    alpha.apply(used());
    alpha.pump_meta(&hub, "alpha");
    let seen = mutations(&meta);
    assert!(seen.contains(&usage_moved("x")), "{seen:?}");
}

#[test]
fn a_session_every_holder_has_pending_stays_listed_from_the_first() {
    // Rule: when no holder has it published, the first holder answers it.
    let p1 = project("p1", "app", &["/w/app"]);
    let mut alpha = Db::holding(
        std::slice::from_ref(&p1),
        &[session("x", "p1", "from alpha", StreamState::Pending)],
    );
    let mut beta = Db::holding(
        std::slice::from_ref(&p1),
        &[session("x", "p1", "from beta", StreamState::Pending)],
    );
    let hub = hub_over(&mut [("alpha", &mut alpha), ("beta", &mut beta)]);
    assert_eq!(hub.owner("x").as_deref(), Some("alpha"));
    assert_eq!(
        hub.session("x").unwrap().title.as_deref(),
        Some("from alpha")
    );

    // beta publishes first: the published copy is the one answered.
    beta.store
        .set_session_stream_state("x", StreamState::Indexed)
        .unwrap();
    beta.pump_meta(&hub, "beta");
    assert_eq!(hub.owner("x").as_deref(), Some("beta"));
}

#[test]
fn a_project_unions_its_root_paths_and_a_runtime_is_enabled_when_any_store_enables_it() {
    // Rules: a project is the first holder's row with every holder's root
    // paths (the first's, then each later one's new paths in its order); a
    // runtime is the first holder's row, enabled when any holder's is.
    let mut alpha = Db::new(vec![
        IngestOp::Runtime(runtime("/srv/alpha")),
        IngestOp::Project(project("p1", "app", &["/w/a", "/w/shared"])),
    ]);
    alpha.store.set_runtime_enabled("rt1", false).unwrap();
    let mut beta = Db::new(vec![
        IngestOp::Runtime(runtime("/srv/beta")),
        IngestOp::Project(project("p1", "beta's name", &["/w/shared", "/w/b"])),
    ]);
    let hub = hub_over(&mut [("alpha", &mut alpha), ("beta", &mut beta)]);

    let projects = hub.projects();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].name, "app", "the first holder's row");
    assert_eq!(projects[0].root_paths, ["/w/a", "/w/shared", "/w/b"]);
    let runtimes = hub.runtimes();
    assert_eq!(runtimes.len(), 1);
    assert_eq!(
        runtimes[0].data_root, "/srv/alpha",
        "the first holder's row"
    );
    assert!(runtimes[0].enabled, "beta enables it");

    // beta disables it too: the merged runtime changes, and is published.
    let meta = hub.subscribe_meta();
    beta.store.set_runtime_enabled("rt1", false).unwrap();
    assert_eq!(beta.pump_meta(&hub, "beta"), 1);
    let seen = mutations(&meta);
    assert!(
        matches!(seen.as_slice(), [Mutation::Runtime(row)] if !row.enabled && row.data_root == "/srv/alpha"),
        "{seen:?}"
    );
    assert!(!hub.runtimes()[0].enabled);
}

#[test]
fn a_change_that_leaves_the_merged_row_as_it_was_publishes_nothing() {
    // Rule: a store's diff is published only when it changes the merged row.
    let p1 = project("p1", "app", &["/w/app"]);
    let mut alpha = Db::holding(
        std::slice::from_ref(&p1),
        &[session("x", "p1", "from alpha", StreamState::Streaming)],
    );
    let mut beta = Db::holding(
        std::slice::from_ref(&p1),
        &[session("x", "p1", "from beta", StreamState::Streaming)],
    );
    beta.store.set_runtime_enabled("rt1", false).unwrap();
    let hub = hub_over(&mut [("alpha", &mut alpha), ("beta", &mut beta)]);
    let meta = hub.subscribe_meta();

    // beta retitles a session alpha owns, and enables a runtime alpha
    // already enables: beta's mirror changes, the merged view does not.
    beta.apply(vec![IngestOp::SessionMeta(session(
        "x",
        "p1",
        "beta's new title",
        StreamState::Streaming,
    ))]);
    beta.store.set_runtime_enabled("rt1", true).unwrap();
    assert_eq!(beta.pump_meta(&hub, "beta"), 0);
    assert!(items(&meta).is_empty());
    assert_eq!(
        hub.session("x").unwrap().title.as_deref(),
        Some("from alpha")
    );

    // The owner's own change is published.
    alpha.apply(vec![IngestOp::SessionMeta(session(
        "x",
        "p1",
        "alpha's new title",
        StreamState::Streaming,
    ))]);
    assert_eq!(alpha.pump_meta(&hub, "alpha"), 1);
    assert_eq!(mutations(&meta).len(), 1);
}

#[test]
fn a_session_mutation_is_delivered_only_from_the_store_that_owns_it() {
    // Rule: two stores holding one session never send two streams. The
    // owner's traffic is ringed and delivered; another holder's is neither,
    // its sweeps included.
    let p1 = project("p1", "app", &["/w/app"]);
    let mut alpha = Db::holding(
        std::slice::from_ref(&p1),
        &[session("x", "p1", "from alpha", StreamState::Streaming)],
    );
    let mut beta = Db::holding(
        std::slice::from_ref(&p1),
        &[session("x", "p1", "from beta", StreamState::Streaming)],
    );
    let hub = hub_over(&mut [("alpha", &mut alpha), ("beta", &mut beta)]);
    let (reader, stamp) = hub.subscribe_session("x", 0);

    beta.append("x", "from-beta");
    let report = beta.pump(&hub, "beta", 1);
    assert_eq!(report.session_mutations, 0, "not ringed");
    assert!(items(&reader).is_empty(), "not delivered");

    beta.rewrite("x", "beta-rewritten", 1);
    let report = beta.pump(&hub, "beta", 2);
    assert_eq!(report.resyncs, 0, "another holder's sweep resyncs nobody");
    assert!(items(&reader).is_empty());

    alpha.append("x", "from-alpha");
    let report = alpha.pump(&hub, "alpha", 3);
    assert_eq!(report.session_mutations, 1);
    let seen = mutations(&reader);
    assert!(
        matches!(seen.as_slice(), [Mutation::Message(row)] if row.timeline_id == "from-alpha"),
        "{seen:?}"
    );
    match hub.replay_session("x", stamp, 4) {
        rosetta_store::hot::Replay::Mutations(ringed) => {
            assert_eq!(ringed.len(), 1, "only the owner's mutation is in the ring")
        }
        other => panic!("expected a replay, got {other:?}"),
    }

    alpha.rewrite("x", "alpha-rewritten", 1);
    let report = alpha.pump(&hub, "alpha", 5);
    assert_eq!(report.resyncs, 1, "the owner's sweep resyncs its reader");
    assert_eq!(items(&reader), [HubItem::Resync]);
}

#[test]
fn removing_a_store_resyncs_its_readers_and_nobody_else() {
    // Rules: every meta subscriber gets one resync; every reader of a
    // session the store OWNED gets one; a reader of another store's session
    // gets nothing; no mutation is published; the lists answer without it.
    let shared = project("p1", "app", &["/w/app"]);
    let mut alpha = Db::holding(
        &[shared.clone(), project("pa", "alpha only", &["/w/alpha"])],
        &[
            session("a1", "pa", "alpha only", StreamState::Streaming),
            session("x", "p1", "from alpha", StreamState::Streaming),
        ],
    );
    let mut beta = Db::holding(
        &[shared],
        &[
            session("b1", "p1", "beta only", StreamState::Streaming),
            session("x", "p1", "from beta", StreamState::Streaming),
        ],
    );
    let hub = hub_over(&mut [("alpha", &mut alpha), ("beta", &mut beta)]);
    assert_eq!(hub.owned_count("alpha"), 2);
    let first_meta = hub.subscribe_meta();
    let second_meta = hub.subscribe_meta();
    let (on_a1, _) = hub.subscribe_session("a1", 1);
    let (on_x, _) = hub.subscribe_session("x", 1);
    let (on_b1, _) = hub.subscribe_session("b1", 1);

    let removed = hub.remove_store("alpha", 2);
    assert_eq!(
        removed,
        RemovedStore {
            sessions: 1,
            projects: 1,
            runtimes: 0,
            resyncs: 4,
        },
        "a1 and pa left; x, p1 and rt1 stay from beta; two meta readers, a1's and x's"
    );
    assert_eq!(items(&first_meta), [HubItem::Resync], "no mutation follows");
    assert_eq!(items(&second_meta), [HubItem::Resync]);
    assert_eq!(items(&on_a1), [HubItem::Resync]);
    assert_eq!(items(&on_x), [HubItem::Resync]);
    assert!(items(&on_b1).is_empty(), "beta's own session sees nothing");

    assert_eq!(sorted_ids(hub.sessions()), ["b1", "x"]);
    assert_eq!(hub.owner("x").as_deref(), Some("beta"));
    assert_eq!(
        hub.session("x").unwrap().title.as_deref(),
        Some("from beta")
    );
    assert_eq!(hub.session("a1"), None);
    assert_eq!(
        hub.projects()
            .into_iter()
            .map(|row| row.id)
            .collect::<Vec<_>>(),
        ["p1"]
    );
    assert_eq!(hub.runtimes().len(), 1);
    assert_eq!(hub.owned_count("alpha"), 0);
    assert_eq!(hub.owned_count("beta"), 2);

    // A store the hub does not hold removes nothing and resyncs nobody.
    assert_eq!(hub.remove_store("alpha", 3), RemovedStore::default());
}

#[test]
fn a_store_the_order_no_longer_names_is_removed() {
    // Rule: set_stores removes a store it no longer names as remove_store
    // does, and makes a store it names first, empty, in its place.
    let p1 = project("p1", "app", &["/w/app"]);
    let mut alpha = Db::holding(
        std::slice::from_ref(&p1),
        &[session("a1", "p1", "alpha", StreamState::Streaming)],
    );
    let mut beta = Db::holding(
        std::slice::from_ref(&p1),
        &[session("b1", "p1", "beta", StreamState::Streaming)],
    );
    let hub = hub_over(&mut [("alpha", &mut alpha), ("beta", &mut beta)]);
    let meta = hub.subscribe_meta();
    hub.set_stores(vec!["gamma".into(), "beta".into()]);
    assert_eq!(items(&meta), [HubItem::Resync]);
    assert_eq!(sorted_ids(hub.sessions()), ["b1"]);
    assert_eq!(hub.owner("b1").as_deref(), Some("beta"));
}

#[test]
fn the_library_revision_is_one_stores_own_and_a_sum_over_several() {
    // Rules: one store's revision verbatim; over several, the sum of (each
    // revision + 1), announced once per move and never when it stood still;
    // removing a store at revision 0 still moves it.
    let p1 = project("p1", "app", &["/w/app"]);
    let mut home = Db::holding(
        std::slice::from_ref(&p1),
        &[session("h1", "p1", "home", StreamState::Streaming)],
    );
    let one = Hub::new(HubConfig::default(), 1);
    assert_eq!(one.library_revision(), None, "before any read");
    home.pump_meta(&one, HOME_STORE);
    assert_eq!(one.library_revision(), Some(0), "one store: verbatim");
    let meta = one.subscribe_meta();
    home.apply(vec![IngestOp::HtmlArtifact(publication("h1", "review"))]);
    home.pump_meta(&one, HOME_STORE);
    assert_eq!(one.library_revision(), Some(1));
    assert!(
        mutations(&meta).contains(&Mutation::ArtifactsChanged { revision: 1 }),
        "one store announces its own revision"
    );

    let mut alpha = Db::holding(
        std::slice::from_ref(&p1),
        &[session("a1", "p1", "alpha", StreamState::Streaming)],
    );
    let mut beta = Db::holding(
        std::slice::from_ref(&p1),
        &[session("b1", "p1", "beta", StreamState::Streaming)],
    );
    let mut gamma = Db::holding(
        std::slice::from_ref(&p1),
        &[session("g1", "p1", "gamma", StreamState::Streaming)],
    );
    let hub = hub_over(&mut [
        ("alpha", &mut alpha),
        ("beta", &mut beta),
        ("gamma", &mut gamma),
    ]);
    assert_eq!(hub.library_revision(), Some(3), "(0+1) + (0+1) + (0+1)");
    let meta = hub.subscribe_meta();
    let library = |seen: Vec<Mutation>| -> Vec<u64> {
        seen.into_iter()
            .filter_map(|mutation| match mutation {
                Mutation::ArtifactsChanged { revision } => Some(revision),
                _ => None,
            })
            .collect()
    };

    alpha.apply(vec![IngestOp::HtmlArtifact(publication("a1", "review"))]);
    alpha.pump_meta(&hub, "alpha");
    assert_eq!(hub.library_revision(), Some(4));
    assert_eq!(library(mutations(&meta)), [4], "announced once");

    alpha.apply(vec![IngestOp::HtmlArtifact(publication("a1", "review"))]);
    alpha.pump_meta(&hub, "alpha");
    assert_eq!(
        library(mutations(&meta)),
        Vec::<u64>::new(),
        "it stood still"
    );

    beta.apply(vec![IngestOp::HtmlArtifact(publication("b1", "review"))]);
    beta.pump_meta(&hub, "beta");
    assert_eq!(library(mutations(&meta)), [5]);

    // gamma is at revision 0: removing it still moves the value.
    hub.remove_store("gamma", 1);
    assert_eq!(hub.library_revision(), Some(4), "(1+1) + (1+1)");
    assert_eq!(items(&meta), [HubItem::Resync], "the snapshot carries it");
}

#[test]
fn one_home_store_through_todays_methods_is_todays_hub() {
    // Rule: a daemon that never names a store sees today's hub byte for
    // byte. Today's hub published its one mirror's diffs verbatim, so a hub
    // driven through today's methods must deliver exactly what a bare
    // mirror computes over the same store, in the same order, and hold the
    // same rows and revision.
    let p1 = project("p1", "app", &["/w/app"]);
    let mut db = Db::holding(
        std::slice::from_ref(&p1),
        &[
            session("s1", "p1", "first", StreamState::Streaming),
            session("s2", "p1", "second", StreamState::Pending),
        ],
    );
    let hub = Hub::new(HubConfig::default(), 1);
    let twin = Hub::new(HubConfig::default(), 1);
    let mut mirror = MetaMirror::default();
    hub.set_hide_pending(true);
    twin.set_hide_pending_store(HOME_STORE, true);
    mirror.set_hide_pending(true);
    assert!(hub.hides_pending() && twin.hides_pending_store(HOME_STORE));

    let first = db.store.drain_meta_effects();
    db.store.drain_effects();
    let expected = mirror.refresh_meta(db.store.conn(), &first).unwrap();
    let meta = hub.subscribe_meta();
    let twin_meta = twin.subscribe_meta();
    assert_eq!(
        hub.absorb_meta(db.store.conn(), first.clone()).unwrap(),
        expected.len()
    );
    twin.absorb_meta_store(HOME_STORE, db.store.conn(), first)
        .unwrap();
    assert_eq!(mutations(&meta), expected);
    assert_eq!(mutations(&twin_meta), expected);

    let steps: [fn(&mut Db); 4] = [
        |db| db.append("s1", "m1"),
        |db| {
            db.store
                .set_session_stream_state("s1", StreamState::Indexed)
                .unwrap();
        },
        |db| {
            db.apply(vec![
                IngestOp::SessionMeta(session("s2", "p1", "renamed", StreamState::Pending)),
                IngestOp::Project(project("p1", "app", &["/w/app", "/w/app-worktree"])),
                IngestOp::Runtime(runtime("~/.config/agent")),
                IngestOp::HtmlArtifact(publication("s1", "review")),
            ]);
        },
        |db| {
            // A row the projection no longer holds leaves silently.
            db.store
                .conn()
                .execute("DELETE FROM session WHERE id = 's2'", [])
                .unwrap();
        },
    ];
    for step in steps {
        step(&mut db);
        db.store.drain_effects();
        let mut effects = db.store.drain_meta_effects();
        effects.sessions.insert("s2".into());
        let expected = mirror.refresh_meta(db.store.conn(), &effects).unwrap();
        assert_eq!(
            hub.absorb_meta(db.store.conn(), effects.clone()).unwrap(),
            expected.len()
        );
        twin.absorb_meta_store(HOME_STORE, db.store.conn(), effects)
            .unwrap();
        assert_eq!(mutations(&meta), expected);
        assert_eq!(mutations(&twin_meta), expected);
    }

    let expected = mirror.reveal_pending(db.store.conn()).unwrap();
    assert_eq!(hub.reveal_pending(db.store.conn()).unwrap(), expected.len());
    twin.reveal_pending_store(HOME_STORE, db.store.conn())
        .unwrap();
    assert_eq!(mutations(&meta), expected);
    assert_eq!(mutations(&twin_meta), expected);
    assert!(!hub.hides_pending());

    let expected = mirror.warm(db.store.conn()).unwrap();
    assert_eq!(hub.rewarm(db.store.conn()).unwrap(), expected.len());
    assert_eq!(mutations(&meta), expected);

    fn by_id<T>(mut rows: Vec<T>, id: impl Fn(&T) -> &str) -> Vec<T> {
        rows.sort_by(|left, right| id(left).cmp(id(right)));
        rows
    }
    let rows = |hub: &Hub| {
        (
            by_id(hub.sessions(), |row| row.id.as_str()),
            by_id(hub.projects(), |row| row.id.as_str()),
            by_id(hub.runtimes(), |row| row.id.as_str()),
            hub.library_revision(),
        )
    };
    let expected = (
        by_id(mirror.sessions().cloned().collect(), |row: &SessionRow| {
            row.id.as_str()
        }),
        by_id(mirror.projects().cloned().collect(), |row: &ProjectRow| {
            row.id.as_str()
        }),
        by_id(mirror.runtimes().cloned().collect(), |row: &RuntimeRow| {
            row.id.as_str()
        }),
        mirror.library_revision(),
    );
    assert_eq!(rows(&hub), expected);
    assert_eq!(rows(&twin), expected);
    assert_eq!(hub.library_revision(), Some(1));
    assert_eq!(hub.owner("s1").as_deref(), Some(HOME_STORE));
    assert_eq!(hub.session("s2"), None, "the dropped session left");
}

#[test]
fn one_home_store_absorbs_row_effects_as_todays_hub() {
    // Rule: the live path's report and delivery are today's with one store.
    let p1 = project("p1", "app", &["/w/app"]);
    let mut db = Db::holding(
        std::slice::from_ref(&p1),
        &[session("s1", "p1", "first", StreamState::Streaming)],
    );
    let hub = Hub::new(HubConfig::default(), 1);
    hub.warm(db.store.conn()).unwrap();
    db.store.drain_effects();
    db.store.drain_meta_effects();
    let meta = hub.subscribe_meta();
    let (reader, _stamp) = hub.subscribe_session("s1", 0);

    db.append("s1", "m1");
    db.store.drain_meta_effects();
    let effects = db.store.drain_effects();
    let report = hub.absorb(db.store.conn(), effects, 1).unwrap();
    assert_eq!(report.session_mutations, 1);
    assert_eq!(report.meta_events, 1, "the session's activity moved");
    let seen = mutations(&reader);
    assert!(
        matches!(seen.as_slice(), [Mutation::Message(row)] if row.timeline_id == "m1"),
        "{seen:?}"
    );
    assert!(matches!(
        mutations(&meta).as_slice(),
        [Mutation::Session(_)]
    ));
}

fn search_over(db: &std::path::Path) -> Arc<dyn SearchBackend> {
    Arc::new(Fts5SidecarSearch::new(db.to_path_buf()))
}

fn handle(name: &str) -> Arc<StoreHandle> {
    let db = PathBuf::from(format!("/nonexistent/{name}/store.db"));
    Arc::new(StoreHandle::new(
        name,
        db.clone(),
        Arc::new(ProjectionReader::file(db.clone())),
        search_over(&db),
    ))
}

fn names(set: &StoreSet) -> Vec<String> {
    set.all().iter().map(|store| store.name.clone()).collect()
}

#[test]
fn a_store_set_keeps_record_order() {
    let set = StoreSet::new(vec![handle("a"), handle("b"), handle("c")]);
    assert_eq!(names(&set), ["a", "b", "c"]);
    assert_eq!(
        set.get("b").unwrap().db.as_path(),
        std::path::Path::new("/nonexistent/b/store.db")
    );
    assert!(set.get("d").is_none());

    // insert appends a new name, and replaces a held one where it stands.
    set.insert(handle("d"));
    let replacement = handle("b");
    set.insert(replacement.clone());
    assert_eq!(names(&set), ["a", "b", "c", "d"]);
    assert!(Arc::ptr_eq(&set.get("b").unwrap(), &replacement));

    // set_order: the named first, in that order; the rest after, in their
    // old order; an unknown name is skipped.
    set.set_order(&["c".into(), "zz".into(), "a".into()]);
    assert_eq!(names(&set), ["c", "a", "b", "d"]);

    assert_eq!(
        set.remove("a").map(|store| store.name.clone()).as_deref(),
        Some("a")
    );
    assert!(set.remove("a").is_none());
    assert_eq!(names(&set), ["c", "b", "d"]);
}

struct NoCommands;

impl RawCommandReader for NoCommands {
    fn read_command(
        &self,
        _source: &rosetta_store::queries::CommandSource,
    ) -> Result<Option<String>, String> {
        Ok(None)
    }
}

/// A daemon's control that answers nothing: the state's fields are under
/// test, not its routes.
struct NoControl;

impl StoreControl for NoControl {
    fn list(&self) -> rosetta_protocol::StoresResponse {
        rosetta_protocol::StoresResponse {
            format: 2,
            stores: Vec::new(),
            legacy: None,
            split: None,
        }
    }

    fn sessions(
        &self,
        _: &str,
        _: Option<&str>,
        _: usize,
    ) -> Result<rosetta_protocol::StoreSessionsResponse, ControlError> {
        Err(ControlError::Internal("not under test".into()))
    }

    fn reload(
        &self,
        _: std::time::Duration,
    ) -> Result<rosetta_protocol::ReloadResponse, ControlError> {
        Err(ControlError::Internal("not under test".into()))
    }

    fn delete(&self, _: &str) -> Result<rosetta_protocol::DeleteStoreResponse, ControlError> {
        Err(ControlError::Internal("not under test".into()))
    }

    fn adopt_prices(&self, _: &str) -> Result<(), ControlError> {
        Err(ControlError::Internal("not under test".into()))
    }
}

/// Under a control, the state keeps nothing of its first store: once the set
/// lets the store go, the last reader of its projection (and so a first
/// build's memory generation, held by that reader) goes with it.
#[test]
fn a_daemon_state_keeps_nothing_of_its_first_store() {
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    let health = Arc::new(DaemonHealth::new(1));
    let boost = Arc::new(BoostLedger::new());
    let commands: Arc<dyn RawCommandReader> = Arc::new(NoCommands);
    let alpha_db = PathBuf::from("/nonexistent/alpha/store.db");
    let projection = Arc::new(ProjectionReader::file(alpha_db.clone()));
    let alpha = Arc::new(
        StoreHandle::new(
            "alpha",
            alpha_db.clone(),
            projection.clone(),
            search_over(&alpha_db),
        )
        .with_health(health.clone())
        .with_boost(boost.clone())
        .with_raw_commands(commands.clone()),
    );
    let stores = Arc::new(StoreSet::new(vec![alpha, handle("beta")]));
    let home = PathBuf::from("/nonexistent/home/projection.db");
    let control: Arc<dyn StoreControl> = Arc::new(NoControl);
    let state = AppState::with_stores(
        hub,
        stores.clone(),
        Some(control),
        home.clone(),
        search_over(&home),
    );
    assert!(!Arc::ptr_eq(&state.projection, &projection));
    assert!(state.health.is_none() && state.boost.is_none() && state.raw_commands.is_none());
    assert_eq!(
        Arc::strong_count(&health),
        2,
        "the handle's and this test's"
    );
    assert_eq!(Arc::strong_count(&boost), 2, "the handle's and this test's");

    // The set lets alpha go: only this test holds its projection now.
    drop(stores.remove("alpha"));
    assert_eq!(
        Arc::strong_count(&projection),
        1,
        "the state holds alpha's projection"
    );
    assert_eq!(
        Arc::strong_count(&health),
        1,
        "the state holds alpha's health"
    );
    drop(state);
}

#[test]
fn a_one_store_state_serves_home_over_its_own_objects() {
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    let db = PathBuf::from("/nonexistent/home/projection.db");
    for state in [
        AppState::new(hub.clone(), db.clone()),
        AppState::with_search(hub.clone(), db.clone(), search_over(&db)),
    ] {
        let stores = state.stores.all();
        assert_eq!(stores.len(), 1);
        let home = &stores[0];
        assert_eq!(home.name, HOME_STORE);
        assert!(Arc::ptr_eq(&home.projection, &state.projection));
        assert!(Arc::ptr_eq(&home.db, &state.db));
        assert!(Arc::ptr_eq(&home.search, &state.search));
        assert!(state.control.is_none());
    }
}

#[test]
fn a_state_of_several_stores_reads_its_single_store_fields_from_the_first() {
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    let health = Arc::new(DaemonHealth::new(1));
    let boost = Arc::new(BoostLedger::new());
    let commands: Arc<dyn RawCommandReader> = Arc::new(NoCommands);
    let alpha_db = PathBuf::from("/nonexistent/alpha/store.db");
    let alpha = Arc::new(
        StoreHandle::new(
            "alpha",
            alpha_db.clone(),
            Arc::new(ProjectionReader::file(alpha_db.clone())),
            search_over(&alpha_db),
        )
        .with_health(health.clone())
        .with_boost(boost.clone())
        .with_raw_commands(commands.clone()),
    );
    let stores = Arc::new(StoreSet::new(vec![alpha.clone(), handle("beta")]));
    let home = PathBuf::from("/nonexistent/home/projection.db");
    let merged = search_over(&home);
    let state = AppState::with_stores(
        hub.clone(),
        stores.clone(),
        None,
        home.clone(),
        merged.clone(),
    );
    assert!(Arc::ptr_eq(&state.stores, &stores));
    assert!(Arc::ptr_eq(&state.projection, &alpha.projection));
    assert!(Arc::ptr_eq(state.health.as_ref().unwrap(), &health));
    assert!(Arc::ptr_eq(state.boost.as_ref().unwrap(), &boost));
    assert!(Arc::ptr_eq(state.raw_commands.as_ref().unwrap(), &commands));
    assert!(Arc::ptr_eq(&state.search, &merged), "the merged search");
    assert_eq!(state.db.as_path(), home.as_path(), "the daemon's own --db");

    // An empty set reads a file over the daemon's own path, and nothing else.
    let empty = AppState::with_stores(hub, Arc::new(StoreSet::default()), None, home, merged);
    assert!(empty.stores.all().is_empty());
    assert!(empty.health.is_none() && empty.boost.is_none() && empty.raw_commands.is_none());
}
