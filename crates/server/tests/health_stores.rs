//! `/api/status` over a daemon of several stores: each store keeps a health
//! of its own, and the answer folds them. The phase is live only when every
//! named store is, both runtime lists carry the store each row reads for,
//! storage is summed, the metadata stamp is the latest, and one store answers
//! exactly as it always did, with none of the added fields.

use std::sync::Arc;
use std::time::Duration;

use rosetta_protocol::{
    DaemonMemory, DaemonStorage, DeleteStoreResponse, IngestPhase, ProjectBackfill, ReloadResponse,
    StatusResponse, StoreRow, StoreSessionsResponse, StoreState, StoresResponse,
};
use rosetta_search::SearchState;
use rosetta_server::{
    AppState, ControlError, DaemonHealth, Footprint, Hub, HubConfig, IngestCounters,
    RuntimeIdentity, RuntimeTick, StoreControl,
};

mod stores_support;
use stores_support::*;

/// The daemon's control, answering one canned state for each store it names.
struct States(Vec<(&'static str, StoreState)>);

impl StoreControl for States {
    fn list(&self) -> StoresResponse {
        StoresResponse {
            format: 2,
            stores: self
                .0
                .iter()
                .map(|(name, state)| StoreRow {
                    name: (*name).into(),
                    state: *state,
                    named: true,
                    sources: Vec::new(),
                    sessions: 0,
                    bytes: None,
                    measured_at: None,
                    canonical_ready: true,
                    search: SearchState::synchronous(),
                    error: None,
                })
                .collect(),
            legacy: None,
            split: None,
        }
    }

    fn sessions(
        &self,
        _: &str,
        _: Option<&str>,
        _: usize,
    ) -> Result<StoreSessionsResponse, ControlError> {
        Err(ControlError::Internal("not under test".into()))
    }

    fn reload(&self, _: Duration) -> Result<ReloadResponse, ControlError> {
        Err(ControlError::Internal("not under test".into()))
    }

    fn delete(&self, _: &str) -> Result<DeleteStoreResponse, ControlError> {
        Err(ControlError::Internal("not under test".into()))
    }

    fn adopt_prices(&self, _: &str) -> Result<(), ControlError> {
        Err(ControlError::Internal("not under test".into()))
    }
}

fn identity(id: &str) -> RuntimeIdentity {
    RuntimeIdentity::new(id, "test", None)
}

fn storage(record: u64, measured_at: i64) -> DaemonStorage {
    DaemonStorage {
        record_bytes: record,
        archive_bytes: record * 2,
        search_bytes: record * 3,
        media_bytes: record * 4,
        measured_at,
    }
}

/// A health with a measurer that answers `storage`.
fn measured(now: i64, storage: Option<DaemonStorage>) -> Arc<DaemonHealth> {
    Arc::new(
        DaemonHealth::new(now).with_footprint(Arc::new(move || Footprint {
            storage,
            memory: Some(DaemonMemory {
                footprint_bytes: 7_000,
                archive_bytes: None,
            }),
        })),
    )
}

/// Alpha then beta, each with the health given, served by one hub.
fn served(
    alpha: &Arc<DaemonHealth>,
    beta: &Arc<DaemonHealth>,
    control: Option<Arc<dyn StoreControl>>,
) -> Two {
    let t = plain_two(control);
    for (name, db, health) in [("alpha", &t.alpha, alpha), ("beta", &t.beta, beta)] {
        let bare = Arc::try_unwrap(handle(name, db)).ok().expect("one owner");
        t.stores.insert(Arc::new(bare.with_health(health.clone())));
    }
    t
}

async fn status(t: &Two) -> (StatusResponse, serde_json::Value) {
    let reply = get(&t.app, "/api/status").await;
    assert_eq!(reply.status, axum::http::StatusCode::OK);
    (
        serde_json::from_value(reply.body.clone()).unwrap(),
        reply.body,
    )
}

#[tokio::test]
async fn the_phase_is_live_only_when_every_store_is() {
    let alpha = measured(1_000, None);
    let beta = measured(1_000, None);
    let t = served(&alpha, &beta, None);

    // Alpha is live; beta is still skimming.
    alpha.ingest_register(&identity("rt1"), 1, 1);
    alpha.ingest_live();
    beta.ingest_register(&identity("rt1"), 4, 40);
    beta.ingest_skim("rt1", Arc::new(IngestCounters::default));
    let (body, _) = status(&t).await;
    let daemon = body.daemon.unwrap();
    assert_eq!(daemon.ingest.phase, IngestPhase::Backfilling);
    let stores = daemon.stores.unwrap();
    assert_eq!(
        stores
            .iter()
            .map(|store| (store.name.as_str(), store.phase))
            .collect::<Vec<_>>(),
        [
            ("alpha", IngestPhase::Live),
            ("beta", IngestPhase::Backfilling)
        ]
    );

    // The first store that is not live holds the phase, in record order.
    alpha.ingest_phase(IngestPhase::Publishing);
    let (body, _) = status(&t).await;
    assert_eq!(body.daemon.unwrap().ingest.phase, IngestPhase::Publishing);

    // Both live.
    alpha.ingest_live();
    beta.ingest_live();
    let (body, _) = status(&t).await;
    assert_eq!(body.daemon.unwrap().ingest.phase, IngestPhase::Live);
}

#[tokio::test]
async fn a_store_never_reads_live_while_its_state_says_otherwise() {
    let alpha = measured(1_000, None);
    let beta = measured(1_000, None);
    alpha.ingest_live();
    beta.ingest_live();
    let control = Arc::new(States(vec![
        ("alpha", StoreState::Live),
        ("beta", StoreState::Failed),
    ]));
    let t = served(&alpha, &beta, Some(control));
    let (body, _) = status(&t).await;
    let daemon = body.daemon.unwrap();
    let stores = daemon.stores.unwrap();
    assert_eq!(stores[1].state, StoreState::Failed);
    assert_eq!(stores[1].phase, IngestPhase::Discovering);
    assert_eq!(daemon.ingest.phase, IngestPhase::Discovering);
}

#[tokio::test]
async fn a_retired_store_holds_nothing_back_and_is_still_listed() {
    let alpha = measured(1_000, None);
    let beta = measured(1_000, None);
    alpha.ingest_live();
    alpha.ingest_metadata_ready(2_000);
    // The retired store's last health stopped mid-skim.
    beta.ingest_register(&identity("rt1"), 4, 40);
    beta.ingest_skim("rt1", Arc::new(IngestCounters::default));
    let control = Arc::new(States(vec![
        ("alpha", StoreState::Live),
        ("beta", StoreState::Retired),
    ]));
    let t = served(&alpha, &beta, Some(control));
    let (body, _) = status(&t).await;
    let daemon = body.daemon.unwrap();
    assert_eq!(daemon.ingest.phase, IngestPhase::Live);
    assert_eq!(daemon.ingest.metadata_ready_at, Some(2_000));
    let stores = daemon.stores.unwrap();
    assert_eq!(stores.len(), 2);
    assert_eq!(stores[1].state, StoreState::Retired);
}

#[tokio::test]
async fn both_runtime_lists_carry_their_store_and_one_runtime_stands_once_per_store() {
    let alpha = measured(1_000, None);
    let beta = measured(1_000, None);
    for (health, files) in [(&alpha, 3), (&beta, 5)] {
        health.ingest_register(&identity("rt1"), files, 10 * files);
        health.update(
            &identity("rt1"),
            RuntimeTick {
                ticks: files,
                ..RuntimeTick::default()
            },
            1_500,
        );
    }
    beta.ingest_register(&identity("rt2"), 1, 1);
    let t = served(&alpha, &beta, None);
    let (body, raw) = status(&t).await;
    let daemon = body.daemon.unwrap();

    let ticks: Vec<_> = daemon
        .runtimes
        .iter()
        .map(|row| (row.store.as_deref(), row.runtime_id.as_str(), row.ticks))
        .collect();
    assert_eq!(ticks, [(Some("alpha"), "rt1", 3), (Some("beta"), "rt1", 5)]);
    let meters: Vec<_> = daemon
        .ingest
        .runtimes
        .iter()
        .map(|row| {
            (
                row.store.as_deref(),
                row.runtime_id.as_str(),
                row.files_total,
            )
        })
        .collect();
    assert_eq!(
        meters,
        [
            (Some("alpha"), "rt1", 3),
            (Some("beta"), "rt1", 5),
            (Some("beta"), "rt2", 1)
        ]
    );
    // On the wire the field is the store's name, on every row.
    for list in [
        &raw["daemon"]["runtimes"],
        &raw["daemon"]["ingest"]["runtimes"],
    ] {
        for row in list.as_array().unwrap() {
            assert!(row["store"].is_string(), "{row}");
        }
    }
}

#[tokio::test]
async fn the_projects_of_every_store_add_up_by_id() {
    let alpha = measured(1_000, None);
    let beta = measured(1_000, None);
    let row = |id: Option<&str>, total: u64, done: u64| ProjectBackfill {
        project_id: id.map(String::from),
        sessions_total: total,
        sessions_done: done,
        bytes_total: total * 10,
        bytes_streamed: done * 10,
    };
    alpha.ingest_projects(vec![row(Some("p1"), 2, 1), row(None, 1, 0)]);
    beta.ingest_projects(vec![row(Some("p2"), 9, 3), row(Some("p1"), 3, 3)]);
    let t = served(&alpha, &beta, None);
    let (body, _) = status(&t).await;
    let projects = body.daemon.unwrap().ingest.projects;
    // Largest plan first; p1's two stores add up.
    assert_eq!(
        projects,
        [
            row(Some("p2"), 9, 3),
            row(Some("p1"), 5, 4),
            row(None, 1, 0)
        ]
    );
}

#[tokio::test]
async fn storage_is_summed_and_a_missing_figure_leaves_it_unknown() {
    let alpha = measured(1_000, Some(storage(10, 5_000)));
    let beta = measured(1_000, Some(storage(1, 4_000)));
    let t = served(&alpha, &beta, None);
    let (body, _) = status(&t).await;
    let daemon = body.daemon.unwrap();
    assert_eq!(
        daemon.storage,
        Some(DaemonStorage {
            record_bytes: 11,
            archive_bytes: 22,
            search_bytes: 33,
            media_bytes: 44,
            // Never fresher than its stalest part.
            measured_at: 4_000,
        })
    );
    assert_eq!(daemon.memory.unwrap().footprint_bytes, 7_000);

    // One store that has not measured yet: the total is unknown, not a part.
    let late = measured(1_000, None);
    let t = served(&alpha, &late, None);
    let (body, _) = status(&t).await;
    let daemon = body.daemon.unwrap();
    assert_eq!(daemon.storage, None);
}

#[tokio::test]
async fn the_metadata_stamp_is_the_latest_once_every_store_has_one() {
    let alpha = measured(1_000, None);
    let beta = measured(1_000, None);
    let t = served(&alpha, &beta, None);

    alpha.ingest_metadata_ready(2_000);
    let (body, _) = status(&t).await;
    let daemon = body.daemon.unwrap();
    assert_eq!(daemon.ingest.metadata_ready_at, None);
    let stores = daemon.stores.unwrap();
    assert_eq!(stores[0].metadata_ready_at, Some(2_000));
    assert_eq!(stores[1].metadata_ready_at, None);

    beta.ingest_metadata_ready(3_000);
    let (body, _) = status(&t).await;
    assert_eq!(body.daemon.unwrap().ingest.metadata_ready_at, Some(3_000));
}

#[tokio::test]
async fn the_daemon_started_when_its_first_store_did_and_the_hub_is_one() {
    let alpha = measured(2_000, None);
    let beta = measured(1_000, None);
    let t = served(&alpha, &beta, None);
    let (body, _) = status(&t).await;
    let daemon = body.daemon.unwrap();
    assert_eq!(daemon.started_at, 1_000);
    assert_eq!(daemon.hub, t.hub.status());
}

#[tokio::test]
async fn the_top_level_answers_for_every_store() {
    let alpha = measured(1_000, None);
    let beta = measured(1_000, None);
    let t = served(&alpha, &beta, None);
    let (body, _) = status(&t).await;
    assert!(body.canonical_ready);
    assert_eq!(body.schema_version, rosetta_store::schema::SCHEMA_VERSION);
    assert_eq!(body.artifacts_revision, t.hub.library_revision());
    assert!(body.artifacts_revision.is_some());
    let stores = body.daemon.unwrap().stores.unwrap();
    assert!(stores.iter().all(|store| store.canonical_ready));

    // One store whose canonical rows are not whole holds the whole back.
    t.beta
        .store
        .conn()
        .execute(
            "UPDATE projection_state SET canonical_ready = 0 WHERE singleton = 1",
            [],
        )
        .unwrap();
    let (body, _) = status(&t).await;
    assert!(!body.canonical_ready);
    let stores = body.daemon.unwrap().stores.unwrap();
    assert_eq!(
        stores
            .iter()
            .map(|store| store.canonical_ready)
            .collect::<Vec<_>>(),
        [true, false]
    );
}

#[tokio::test]
async fn a_state_with_no_health_has_no_daemon_block() {
    let t = plain_two(None);
    let (body, raw) = status(&t).await;
    assert_eq!(body.daemon, None);
    assert!(raw["daemon"].is_null());
    assert!(body.canonical_ready);
}

#[tokio::test]
async fn one_store_answers_as_it_always_did() {
    let db = db(&["a1"], vec![prompt("a1", "a1-p", 0, "alpha prompt")]);
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    hub.warm(db.store.conn()).unwrap();
    let health = measured(1_000, Some(storage(10, 5_000)));
    health.ingest_register(&identity("rt1"), 2, 20);
    health.ingest_live();
    health.ingest_metadata_ready(2_000);
    let app =
        router_for(AppState::new(hub.clone(), db.path.clone()).with_daemon_health(health.clone()));

    let reply = get(&app, "/api/status").await;
    assert_eq!(reply.status, axum::http::StatusCode::OK);
    let mut daemon = reply.body["daemon"].clone();
    // The snapshot is of the same health, taken at the same hub; only the
    // uptime reads a clock the test does not hold.
    let mut expected = serde_json::to_value(health.snapshot(&hub, 1_000)).unwrap();
    daemon.as_object_mut().unwrap().remove("uptime_ms");
    expected.as_object_mut().unwrap().remove("uptime_ms");
    assert_eq!(daemon, expected);

    // None of the additions, anywhere: absent, never null.
    let text = String::from_utf8(reply.bytes).unwrap();
    assert!(!text.contains("\"store\""), "{text}");
    assert!(!text.contains("\"stores\""), "{text}");
    assert!(daemon.get("stores").is_none());
}

#[tokio::test]
async fn a_set_of_one_store_with_a_name_is_one_store_too() {
    let db = db(&["a1"], vec![prompt("a1", "a1-p", 0, "alpha prompt")]);
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    hub.set_stores(vec!["alpha".into()]);
    hub.warm_store("alpha", db.store.conn()).unwrap();
    let health = measured(1_000, None);
    health.ingest_live();
    let bare = Arc::try_unwrap(handle("alpha", &db)).ok().unwrap();
    let stores = Arc::new(rosetta_server::StoreSet::new(vec![Arc::new(
        bare.with_health(health),
    )]));
    let home = tempfile::TempDir::new().unwrap();
    let search = Arc::new(rosetta_search::Fts5SidecarSearch::new(
        home.path().join("p.sqlite"),
    ));
    let app = router_for(AppState::with_stores(
        hub,
        stores,
        None,
        home.path().join("p.sqlite"),
        search,
    ));
    let reply = get(&app, "/api/status").await;
    let text = String::from_utf8(reply.bytes).unwrap();
    assert!(!text.contains("\"store\""), "{text}");
    assert!(!text.contains("\"stores\""), "{text}");
}

fn router_for(state: AppState) -> axum::Router {
    rosetta_server::router(state.with_auth(Arc::new(policy())))
}
