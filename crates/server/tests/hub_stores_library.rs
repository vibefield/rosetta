//! The artifact library across stores, when a store lifts its admission
//! barrier. Lifting it shows the publications of sessions still Pending
//! without a revision step, and the store's mirror announces the library once
//! at its unmoved revision so that a library reader re-reads. Over several
//! stores the hub republishes that announcement as one `ArtifactsChanged`
//! carrying the unmoved sum, exactly as one store's is published verbatim.

use rosetta_core::IngestOp;
use rosetta_core::html_artifacts::{HtmlArtifactPublication, identity};
use rosetta_core::rows::{ProjectRow, RuntimeRow, SessionRole, SessionRow, StreamState};
use rosetta_server::{HOME_STORE, Hub, HubConfig, HubItem, Subscription};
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

fn project() -> ProjectRow {
    ProjectRow {
        id: "p1".into(),
        name: "app".into(),
        root_paths: vec!["/w/app".into()],
        git_repo: None,
    }
}

fn session(id: &str, state: StreamState) -> SessionRow {
    SessionRow {
        id: id.into(),
        native_session_id: format!("native-{id}"),
        runtime_id: "rt1".into(),
        project_id: Some("p1".into()),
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
        stream_state: state,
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

/// One store's projection, in memory, observing both effect tiers: runtime
/// `rt1`, project `p1`, the one session, and the publications given (each
/// in that session). A publication steps the store's library revision.
fn store(session_row: SessionRow, publications: &[&str]) -> Store {
    let mut store = Store::open_in_memory().unwrap();
    store.observe_effects();
    store.observe_meta_effects();
    let id = session_row.id.clone();
    let mut ops = vec![
        IngestOp::Runtime(runtime()),
        IngestOp::Project(project()),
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

/// The library revisions a meta subscriber was told of since the last call.
fn announced(meta: &Subscription) -> Vec<u64> {
    let mut revisions = Vec::new();
    while let Some(item) = meta.try_recv() {
        if let HubItem::Mutation { mutation, .. } = item
            && let Mutation::ArtifactsChanged { revision } = mutation.as_ref()
        {
            revisions.push(*revision);
        }
    }
    revisions
}

#[test]
fn a_store_that_lifts_its_barrier_announces_the_library_once_at_the_unmoved_sum() {
    // Rule: over several stores, a store's own announcement is republished as
    // one `ArtifactsChanged` carrying the sum, even when the sum did not move:
    // the lift shows publications without a revision step, and a library
    // reader must hear of them. A pass that announces nothing stays silent.
    let alpha = store(session("a1", StreamState::Streaming), &[]);
    // beta is built fresh behind the barrier: its one session is still
    // Pending and holds a publication.
    let beta = store(session("b1", StreamState::Pending), &["review"]);
    let hub = Hub::new(HubConfig::default(), 1);
    hub.set_stores(vec!["alpha".into(), "beta".into()]);
    hub.set_hide_pending_store("beta", true);
    hub.warm_store("alpha", alpha.conn()).unwrap();
    hub.warm_store("beta", beta.conn()).unwrap();
    assert!(hub.hides_pending_store("beta"));
    assert_eq!(hub.library_revision(), Some(3), "(0+1) + (1+1)");
    let meta = hub.subscribe_meta();

    assert_eq!(hub.reveal_pending_store("beta", beta.conn()).unwrap(), 1);
    assert!(!hub.hides_pending_store("beta"));
    assert_eq!(hub.library_revision(), Some(3), "the sum did not move");
    assert_eq!(announced(&meta), [3], "announced once, at the unmoved sum");

    // The barrier lifts once; a second lift and an empty pass say nothing.
    assert_eq!(hub.reveal_pending_store("beta", beta.conn()).unwrap(), 0);
    assert_eq!(
        hub.absorb_meta_store("alpha", alpha.conn(), Default::default())
            .unwrap(),
        0
    );
    assert_eq!(announced(&meta), Vec::<u64>::new(), "nothing stood to say");
}

#[test]
fn one_store_that_lifts_its_barrier_announces_its_own_revision_verbatim() {
    // Rule: one store is today's hub: the mirror's announcement at the lift
    // is published as it is, at the store's own unmoved revision.
    let home = store(session("h1", StreamState::Pending), &["review"]);
    let hub = Hub::new(HubConfig::default(), 1);
    hub.set_hide_pending(true);
    hub.warm(home.conn()).unwrap();
    assert_eq!(hub.library_revision(), Some(1), "one store: verbatim");
    let meta = hub.subscribe_meta();

    assert_eq!(hub.reveal_pending(home.conn()).unwrap(), 1);
    assert!(!hub.hides_pending_store(HOME_STORE));
    assert_eq!(hub.library_revision(), Some(1));
    assert_eq!(announced(&meta), [1]);
}
