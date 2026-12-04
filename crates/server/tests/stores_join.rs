//! A store that joins or leaves a daemon that already serves. The hub tells
//! its meta subscribers of every row the joining store brings into the merged
//! view, whichever warm the store's engine starts with, and the store set's
//! generation moves at every add, remove and reorder and never comes back,
//! so a value read before a change is never read again.

use std::path::PathBuf;
use std::sync::Arc;

use rosetta_core::IngestOp;
use rosetta_core::html_artifacts::{HtmlArtifactPublication, identity};
use rosetta_core::rows::{ProjectRow, RuntimeRow, SessionRole, SessionRow, StreamState};
use rosetta_search::{Fts5SidecarSearch, SearchBackend};
use rosetta_server::{
    HOME_STORE, Hub, HubConfig, HubItem, ProjectionReader, StoreHandle, StoreSet, Subscription,
};
use rosetta_store::hot::Mutation;
use rosetta_store::{Batch, Store};

fn runtime() -> RuntimeRow {
    RuntimeRow {
        id: "rt1".into(),
        kind: "claude-code".into(),
        data_root: "~/.agent".into(),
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

fn project(id: &str, path: &str) -> ProjectRow {
    ProjectRow {
        id: id.into(),
        name: id.into(),
        root_paths: vec![path.into()],
        git_repo: None,
    }
}

fn session(id: &str, project: &str) -> SessionRow {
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
        title: Some(id.into()),
        summary: None,
        started_at: 10_000,
        updated_at: 10_000,
        activity: None,
        stream_state: StreamState::Streaming,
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

/// One store's projection, in memory: runtime `rt1`, the project, its one
/// session (Streaming, so listed and published), and the publications given,
/// each stepping the store's library revision.
fn store(project_row: ProjectRow, session_row: SessionRow, publications: &[&str]) -> Store {
    let mut store = Store::open_in_memory().unwrap();
    store.observe_effects();
    store.observe_meta_effects();
    let id = session_row.id.clone();
    let mut ops = vec![
        IngestOp::Runtime(runtime()),
        IngestOp::Project(project_row),
        IngestOp::SessionMeta(session_row),
    ];
    for name in publications {
        ops.push(IngestOp::HtmlArtifact(publication(&id, name)));
    }
    store
        .apply(&Batch {
            ops,
            ..Batch::default()
        })
        .unwrap();
    store.drain_effects();
    store.drain_meta_effects();
    store
}

/// What a meta subscriber heard since the last call, one word per item.
fn heard(meta: &Subscription) -> Vec<String> {
    let mut seen = Vec::new();
    while let Some(item) = meta.try_recv() {
        seen.push(match item {
            HubItem::Resync => "resync".to_owned(),
            HubItem::Mutation { mutation, .. } => match mutation.as_ref() {
                Mutation::Session(row) => format!("session {}", row.id),
                Mutation::Project(row) => format!("project {}", row.id),
                Mutation::Runtime(row) => format!("runtime {}", row.id),
                Mutation::ArtifactsChanged { revision } => format!("library {revision}"),
                other => format!("{other:?}"),
            },
        });
    }
    seen
}

#[test]
fn a_store_that_joins_a_serving_hub_through_warm_store_is_heard() {
    // Rule: a store whose folder is not empty, joining a hub that already
    // serves, tells every meta subscriber what it brings into the merged
    // view (its new rows, then the library's new sum), so `/ws/meta` agrees
    // with `/api/sessions`. A later rewarm with nothing new stays silent,
    // because nothing was left unsaid.
    let alpha = store(project("p1", "/w/app"), session("a1", "p1"), &["review"]);
    let beta = store(project("p2", "/w/lib"), session("b1", "p2"), &[]);
    let hub = Hub::new(HubConfig::default(), 1);
    hub.set_stores(vec!["alpha".into()]);
    hub.warm_store("alpha", alpha.conn()).unwrap();
    assert_eq!(hub.library_revision(), Some(1), "one store: verbatim");
    let meta = hub.subscribe_meta();
    let (reader, _stamp) = hub.subscribe_session("a1", 5);

    // A reload adds beta at the end of the order. What the new order alone
    // says is not this test's rule.
    hub.set_stores(vec!["alpha".into(), "beta".into()]);
    heard(&meta);

    // beta's engine starts with warm_store, as at a start.
    // Rows loaded: its runtime, project and session (the library's first
    // read is the store's baseline, not a row).
    assert_eq!(hub.warm_store("beta", beta.conn()).unwrap(), 3);
    assert_eq!(heard(&meta), ["project p2", "session b1", "library 3"]);
    assert_eq!(hub.sessions().len(), 2, "both listed");
    assert_eq!(hub.library_revision(), Some(3), "(1+1) + (0+1)");
    assert_eq!(hub.owner("b1").as_deref(), Some("beta"));
    assert!(
        reader.try_recv().is_none(),
        "alpha's session is still alpha's: its reader hears nothing"
    );
    assert_eq!(hub.status().meta_events, 3, "counted as a rewarm counts");

    assert_eq!(hub.rewarm_store("beta", beta.conn()).unwrap(), 0);
    assert_eq!(heard(&meta), Vec::<String>::new());
}

#[test]
fn the_one_store_of_a_hub_warms_as_today() {
    // Rule: while the hub holds one partition, warm is today's: it loads the
    // store and publishes nothing, so today's daemon, which warms before its
    // transport binds, sees today's totals.
    let home = store(project("p1", "/w/app"), session("h1", "p1"), &["review"]);
    let hub = Hub::new(HubConfig::default(), 1);
    let meta = hub.subscribe_meta();
    assert_eq!(hub.warm(home.conn()).unwrap(), 3, "rows loaded");
    assert_eq!(heard(&meta), Vec::<String>::new());
    assert_eq!(hub.status().meta_events, 0);
    assert_eq!(hub.owner("h1").as_deref(), Some(HOME_STORE));
    assert_eq!(hub.library_revision(), Some(1));
}

fn handle(name: &str) -> Arc<StoreHandle> {
    let db = PathBuf::from(format!("/nonexistent/{name}/store.db"));
    let search: Arc<dyn SearchBackend> = Arc::new(Fts5SidecarSearch::new(db.clone()));
    Arc::new(StoreHandle::new(
        name,
        db.clone(),
        Arc::new(ProjectionReader::file(db)),
        search,
    ))
}

#[test]
fn the_store_sets_generation_moves_at_every_add_remove_and_reorder() {
    // Rule: the generation moves by one at every change of the set's names
    // or their order, and at nothing else, so it never comes back to a value
    // it had.
    assert_eq!(StoreSet::default().generation(), 0);
    let set = StoreSet::new(vec![handle("a"), handle("b")]);
    let start = set.generation();
    assert_eq!(start, 2, "each store `new` is given is an add");

    set.insert(handle("c"));
    assert_eq!(set.generation(), start + 1, "an add");
    set.insert(handle("b"));
    assert_eq!(set.generation(), start + 1, "a replacement is no add");

    set.set_order(&["a".into(), "b".into(), "c".into()]);
    assert_eq!(set.generation(), start + 1, "the order did not move");
    set.set_order(&["zz".into()]);
    assert_eq!(set.generation(), start + 1, "an unknown name moves nothing");
    set.set_order(&["c".into()]);
    assert_eq!(set.generation(), start + 2, "c first: the order moved");

    assert!(set.remove("c").is_some());
    assert_eq!(set.generation(), start + 3, "a remove");
    assert!(set.remove("c").is_none());
    assert_eq!(set.generation(), start + 3, "a remove that removed nothing");

    // The names are as they were at the start; the generation is not.
    let names: Vec<String> = set.all().iter().map(|store| store.name.clone()).collect();
    assert_eq!(names, ["a", "b"]);
    assert_ne!(set.generation(), start);
}

#[test]
fn a_library_value_that_comes_back_is_told_apart_by_the_generation() {
    // Rule: the library's revision can come back to a value it had (a store
    // comes and goes), so what a cursor binds is the pair: the store set's
    // generation, read first, and the revision. The pair never comes back.
    let alpha = store(project("p1", "/w/app"), session("a1", "p1"), &["review"]);
    let beta = store(project("p2", "/w/lib"), session("b1", "p2"), &[]);
    let hub = Hub::new(HubConfig::default(), 1);
    let set = StoreSet::new(vec![handle("alpha")]);
    hub.set_stores(vec!["alpha".into()]);
    hub.warm_store("alpha", alpha.conn()).unwrap();
    let bound = |set: &StoreSet, hub: &Hub| (set.generation(), hub.library_revision());
    let before = bound(&set, &hub);

    // A reload adds beta, then a delete takes it out again.
    set.insert(handle("beta"));
    hub.set_stores(vec!["alpha".into(), "beta".into()]);
    hub.warm_store("beta", beta.conn()).unwrap();
    let with_two = bound(&set, &hub);
    hub.remove_store("beta", 1);
    set.remove("beta");
    let after = bound(&set, &hub);

    assert_eq!(before.1, Some(1));
    assert_eq!(with_two.1, Some(3));
    assert_eq!(after.1, before.1, "the revision came back");
    assert_ne!(after, before, "the pair did not");
    assert_ne!(after, with_two);
}
