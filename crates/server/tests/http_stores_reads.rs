//! The reads that span stores: the aggregates summed by their key (each
//! store published first), a contribution row kept from its session's
//! owner, activity read from the store that owns each session, the artifact
//! library merged under a cursor that binds the set of stores, a cold run's
//! routes answered by the store whose run it is, and a runtime's enrolled
//! label over every store.

use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use tempfile::TempDir;

use rosetta_core::IngestOp;
use rosetta_core::html_artifacts::{HtmlArtifactPublication, identity};
use rosetta_core::rows::{MessageKind, MessageRow, TokenSnapshot};
use rosetta_protocol::{
    ApiError, ArtifactPage, ErrorCode, Ingestion, IngestionAction, IngestionControlRequest,
    IngestionState,
};
use rosetta_search::Fts5SidecarSearch;
use rosetta_server::ingestion::{IngestionControl, IngestionReply};
use rosetta_server::{
    AppState, DaemonHealth, EnrolledRuntimes, Hub, HubConfig, ProjectionReader, StoreHandle,
    StoreSet, router,
};
use rosetta_store::{Batch, Store};

mod stores_support;
use stores_support::*;

/// One message of `model` in `session` at `hour` (UTC, 1970-01-01) that
/// used `input` tokens.
fn spent(
    session: &str,
    id: &str,
    ordinal: i64,
    hour: i64,
    model: &str,
    input: i64,
) -> Vec<IngestOp> {
    IngestOp::project_message(MessageRow {
        timeline_id: id.into(),
        session_id: session.into(),
        ordinal,
        kind: MessageKind::Agent,
        subtype: None,
        uuid: None,
        parent_uuid: None,
        ts: Some(hour * 3_600_000 + 60_000),
        model: Some(model.into()),
        effort: None,
        content: Some("spent".into()),
        tool: None,
        attachments: Vec::new(),
        citations: Vec::new(),
        group: None,
        response: None,
        block_index: None,
        branch_tool_id: None,
        usage: Some(TokenSnapshot {
            input: Some(input),
            output: Some(1),
            ..Default::default()
        }),
        agent_version: None,
        src_cursor: None,
        src_offset: None,
    })
}

fn usage_of(rows: &[(&str, &str, i64, i64, &str, i64)]) -> Vec<IngestOp> {
    rows.iter()
        .flat_map(|(session, id, ordinal, hour, model, input)| {
            spent(session, id, *ordinal, *hour, model, *input)
        })
        .collect()
}

const ALPHA_USAGE: &[(&str, &str, i64, i64, &str, i64)] = &[
    ("a1", "a1-1", 0, 1, "claude-opus-4-8", 100),
    ("a1", "a1-2", 1, 2, "big-pickle", 5),
    ("a2", "a2-1", 0, 3, "claude-opus-4-8", 40),
];
const BETA_USAGE: &[(&str, &str, i64, i64, &str, i64)] = &[
    ("b1", "b1-1", 0, 1, "claude-opus-4-8", 50),
    ("b1", "b1-2", 1, 2, "model-b", 7),
    ("b1", "b1-3", 2, 2, "big-pickle", 3),
];

const AGGREGATES: &[&str] = &[
    "/api/projects/p1/heatmap",
    "/api/projects/p1/heatmap?offset_minutes=-60",
    "/api/projects/p1/usage",
    "/api/projects/p1/usage?since_ms=3600000",
    "/api/projects/p1/usage/day?day=1970-01-01",
    "/api/projects/p1/usage/day?day=1970-01-01&offset_minutes=330",
    "/api/projects/p1/contribution",
    "/api/pricing",
];

#[tokio::test]
async fn aggregates_over_two_stores_answer_as_one_store_holding_both() {
    let t = two(
        db(&["a1", "a2"], usage_of(ALPHA_USAGE)),
        db(&["b1"], usage_of(BETA_USAGE)),
        None,
    );
    let mut both = usage_of(ALPHA_USAGE);
    both.extend(usage_of(BETA_USAGE));
    let union = db(&["a1", "a2", "b1"], both);
    let alone = one(&union);
    for uri in AGGREGATES {
        let merged = get(&t.app, uri).await;
        let single = get(&alone, uri).await;
        assert_eq!(merged.status, StatusCode::OK, "{uri}: {}", merged.body);
        assert_eq!(single.status, StatusCode::OK, "{uri}");
        assert_eq!(merged.body, single.body, "{uri}");
    }
    // The sums are real: two stores' tokens on one day, one model's coverage
    // summed across them.
    let heatmap = get(&t.app, "/api/projects/p1/heatmap").await.body;
    assert_eq!(heatmap["days"][0]["tokens"], 100 + 5 + 40 + 50 + 7 + 3 + 6);
    let pricing = get(&t.app, "/api/pricing").await.body;
    let pickle = pricing["unpriced"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["model"] == "big-pickle")
        .unwrap()
        .clone();
    assert_eq!(pickle["tokens"], 5 + 1 + 3 + 1);
    // An invalid day is refused over several stores as over one.
    let refused = get(&t.app, "/api/projects/p1/usage/day?day=1970-02-30").await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_contribution_row_of_a_session_two_stores_hold_is_its_owners() {
    // `both` is held by the two stores; alpha, first in record order, owns
    // it, and only alpha's copy of its row is answered.
    let t = two(
        db(
            &["a1", "both"],
            usage_of(&[
                ("a1", "a1-1", 0, 1, "claude-opus-4-8", 100),
                ("both", "both-a", 0, 1, "claude-opus-4-8", 30),
            ]),
        ),
        db(
            &["b1", "both"],
            usage_of(&[
                ("b1", "b1-1", 0, 1, "claude-opus-4-8", 50),
                ("both", "both-b", 0, 1, "claude-opus-4-8", 20),
            ]),
        ),
        None,
    );
    assert_eq!(t.hub.owner("both").as_deref(), Some("alpha"));
    let rows = get(&t.app, "/api/projects/p1/contribution").await.body;
    let rows: Vec<(String, i64)> = rows["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["session_id"].as_str().unwrap().to_owned(),
                row["tokens"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            ("a1".to_owned(), 101),
            ("b1".to_owned(), 51),
            ("both".to_owned(), 31),
        ],
        "largest first, `both` from alpha alone"
    );
}

/// A store mid-build: its projection is a RAM generation not yet published.
struct Building {
    _dir: TempDir,
    _store: Store,
    handle: Arc<StoreHandle>,
}

fn building(name: &str) -> Building {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("store.db");
    let uri = format!(
        "file:rosetta-stores-reads-{name}-{}?mode=memory&cache=shared",
        std::process::id()
    );
    let store = Store::open_shared_in_memory_for_rebuild_with_assets(&uri, &path).unwrap();
    let handle = Arc::new(StoreHandle::new(
        name,
        path.clone(),
        Arc::new(ProjectionReader::shared_memory(&uri).unwrap()),
        Arc::new(Fts5SidecarSearch::new(&path)),
    ));
    Building {
        _dir: dir,
        _store: store,
        handle,
    }
}

/// The router over `stores`, in order, served by `hub`.
fn served(
    hub: Arc<Hub>,
    stores: Vec<Arc<StoreHandle>>,
    enrolled: EnrolledRuntimes,
) -> (TempDir, Router) {
    let home = TempDir::new().unwrap();
    let home_db = home.path().join("projection.sqlite");
    let search = Arc::new(Fts5SidecarSearch::new(&home_db));
    let app = router(
        AppState::with_stores(hub, Arc::new(StoreSet::new(stores)), None, home_db, search)
            .with_enrolled(Arc::new(enrolled))
            .with_auth(Arc::new(policy())),
    );
    (home, app)
}

#[tokio::test]
async fn an_aggregate_waits_until_every_store_is_published() {
    let alpha = db(&["a1", "a2"], usage_of(ALPHA_USAGE));
    let gamma = building("gamma");
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    hub.set_stores(vec!["alpha".into(), "gamma".into()]);
    hub.warm_store("alpha", alpha.store.conn()).unwrap();
    let (_home, app) = served(
        hub,
        vec![handle("alpha", &alpha), gamma.handle.clone()],
        EnrolledRuntimes::default(),
    );
    for uri in AGGREGATES {
        let reply = get(&app, uri).await;
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "{uri}");
        assert_eq!(reply.body["error"]["code"], "not_ready", "{uri}");
    }
    // Once the building store is the only one left, alpha answers alone.
    let (_home, alone) = served(
        Arc::new(Hub::new(HubConfig::default(), 1)),
        vec![handle("alpha", &alpha)],
        EnrolledRuntimes::default(),
    );
    assert_eq!(
        get(&alone, "/api/projects/p1/heatmap").await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn spend_over_two_stores_answers_as_one_store_holding_both() {
    let t = two(
        db(&["a1", "a2"], usage_of(ALPHA_USAGE)),
        db(&["b1"], usage_of(BETA_USAGE)),
        None,
    );
    let mut both = usage_of(ALPHA_USAGE);
    both.extend(usage_of(BETA_USAGE));
    let union = db(&["a1", "a2", "b1"], both);
    let alone = one(&union);
    for query in ["", "&sessions=b1,a1", "&step_ms=3600000&members=true"] {
        let uri = format!("/api/spend?since_ms=0&until_ms=100000000{query}");
        let mut merged = get(&t.app, &uri).await;
        let mut single = get(&alone, &uri).await;
        assert_eq!(merged.status, StatusCode::OK, "{uri}: {}", merged.body);
        assert_eq!(single.status, StatusCode::OK, "{uri}: {}", single.body);
        for body in [&mut merged.body, &mut single.body] {
            body.as_object_mut().unwrap().remove("as_of_ms").unwrap();
        }
        assert_eq!(merged.body, single.body, "{uri}");
    }
}

/// A store still being built holds a part of its rows: a sum over them would
/// be a wrong figure, so its sessions wait and the answer says it is not all.
#[tokio::test]
async fn spend_leaves_out_a_store_that_is_still_being_built() {
    let alpha = db(&["a1", "a2"], usage_of(ALPHA_USAGE));
    let mut delta = building("delta");
    delta
        ._store
        .apply(&Batch {
            ops: vec![IngestOp::SessionMeta(session("d1"))],
            ..Batch::default()
        })
        .unwrap();
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    hub.set_stores(vec!["alpha".into(), "delta".into()]);
    hub.warm_store("alpha", alpha.store.conn()).unwrap();
    hub.warm_store("delta", delta._store.conn()).unwrap();
    let (_home, app) = served(
        hub,
        vec![handle("alpha", &alpha), delta.handle.clone()],
        EnrolledRuntimes::default(),
    );
    let ids = |body: &serde_json::Value| {
        let sessions = body["sessions"].as_array().unwrap().iter();
        sessions
            .map(|session| session["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let window = "/api/spend?since_ms=0&until_ms=100000000";
    let answer = get(&app, window).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(ids(&answer.body), ["a2", "a1"]);
    assert_eq!(answer.body["truncated"], true);
    // Named, it is left out the same way; alpha's own sessions are whole.
    let named = get(&app, &format!("{window}&sessions=d1")).await;
    assert_eq!(ids(&named.body), [""; 0]);
    assert_eq!(named.body["truncated"], true);
    // So is a session no one has heard of yet: it can be in what is missing.
    let unknown = get(&app, &format!("{window}&sessions=a1,d2")).await;
    assert_eq!(ids(&unknown.body), ["a1"]);
    assert_eq!(unknown.body["truncated"], true);
    let whole = get(&app, &format!("{window}&sessions=a1")).await;
    assert_eq!(whole.body["truncated"], false);

    let (_home, building) = served(
        Arc::new(Hub::new(HubConfig::default(), 1)),
        vec![delta.handle.clone()],
        EnrolledRuntimes::default(),
    );
    let refused = get(&building, window).await;
    assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refused.body["error"]["code"], "not_ready");
}

#[tokio::test]
async fn activity_reads_each_sessions_turns_from_the_store_that_owns_it() {
    let t = two(
        db(
            &["a1"],
            vec![
                prompt("a1", "a1-p", 0, "alpha prompt"),
                reply("a1", "a1-r", 1, "alpha reply"),
            ],
        ),
        db(
            &["b1"],
            vec![
                prompt("b1", "b1-p", 0, "beta prompt"),
                reply("b1", "b1-r", 1, "beta reply"),
            ],
        ),
        None,
    );
    let reply = get(
        &t.app,
        "/api/activity?since_ms=0&until_ms=100000&gap_ms=60000",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let sessions = reply.body["sessions"].as_array().unwrap();
    let mut turns: Vec<(String, usize)> = sessions
        .iter()
        .map(|session| {
            (
                session["session"]["id"].as_str().unwrap().to_owned(),
                session["turns"].as_array().unwrap().len(),
            )
        })
        .collect();
    turns.sort();
    assert_eq!(
        turns,
        vec![("a1".to_owned(), 2), ("b1".to_owned(), 2)],
        "beta's session has its turns, read from beta"
    );
}

fn publication(session: &str, name: &str, at: i64) -> IngestOp {
    IngestOp::HtmlArtifact(HtmlArtifactPublication {
        id: identity(&["publication", session, name]),
        artifact_id: identity(&["artifact", session, name]),
        session_id: session.into(),
        timeline_id: name.into(),
        title: name.into(),
        filename: format!("{name}.html"),
        path: Some(format!("/w/app/{name}.html")),
        url: None,
        native_id: None,
        version: None,
        published_at: Some(at),
        source_offset: 10,
        description: None,
        dropped_files: Some(0),
        icon: None,
    })
}

/// alpha holds a1's five publications and `both`'s newest; beta holds b1's
/// five and its own copy of `both`'s. alpha owns `both`.
fn library() -> Two {
    let mut alpha = vec![publication("both", "shared", 11)];
    let mut beta = vec![publication("both", "shared", 11)];
    for at in [10, 8, 6, 4, 2] {
        alpha.push(publication("a1", &format!("a{at}"), at));
    }
    for at in [9, 7, 5, 3, 1] {
        beta.push(publication("b1", &format!("b{at}"), at));
    }
    two(db(&["a1", "both"], alpha), db(&["b1", "both"], beta), None)
}

async fn page(app: &Router, query: &str) -> (StatusCode, serde_json::Value) {
    let reply = get(app, &format!("/api/artifacts?{query}")).await;
    (reply.status, reply.body)
}

fn titles(page: &ArtifactPage) -> Vec<String> {
    page.entries
        .iter()
        .map(|entry| entry.publication.title.clone())
        .collect()
}

/// Every page of the library at `limit`, from the head to its end.
async fn walk(app: &Router, limit: u32) -> (Vec<String>, Vec<(String, String)>) {
    let mut titles_seen = Vec::new();
    let mut owners = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..40 {
        let query = match &cursor {
            None => format!("limit={limit}"),
            Some(cursor) => format!("limit={limit}&cursor={cursor}"),
        };
        let (status, body) = page(app, &query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let page: ArtifactPage = serde_json::from_value(body).unwrap();
        assert!(page.entries.len() <= limit as usize);
        titles_seen.extend(titles(&page));
        owners.extend(page.entries.iter().map(|entry| {
            (
                entry.publication.title.clone(),
                entry.publication.session_id.clone(),
            )
        }));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return (titles_seen, owners),
        }
    }
    panic!("the walk at limit {limit} did not end");
}

#[tokio::test]
async fn the_library_is_merged_across_stores_newest_first_at_every_page_size() {
    let t = library();
    let expected: Vec<String> = [
        "shared", "a10", "b9", "a8", "b7", "a6", "b5", "a4", "b3", "a2", "b1",
    ]
    .iter()
    .map(|title| title.to_string())
    .collect();
    for limit in [1, 2, 3, 4, 5, 7, 11, 50, 100] {
        let (seen, _) = walk(&t.app, limit).await;
        assert_eq!(seen, expected, "limit {limit}");
    }
    // A first page of two: the newest of each store, `both`'s row once.
    let (_, first) = page(&t.app, "limit=2").await;
    let first: ArtifactPage = serde_json::from_value(first).unwrap();
    assert_eq!(titles(&first), ["shared", "a10"]);
    assert!(first.next_cursor.is_some());
}

#[tokio::test]
async fn a_row_of_a_session_another_store_owns_is_never_answered() {
    // beta owns nothing of `both`, yet holds a newer copy of its publication
    // under a newer time: it is skipped, and the walk still ends.
    let t = two(
        db(&["a1", "both"], vec![publication("both", "shared", 5)]),
        db(
            &["b1", "both"],
            vec![
                publication("both", "shared-late", 20),
                publication("both", "shared-later", 21),
                publication("b1", "b3", 3),
            ],
        ),
        None,
    );
    for limit in [1, 2, 10] {
        let (seen, owners) = walk(&t.app, limit).await;
        assert_eq!(seen, ["shared", "b3"], "limit {limit}");
        assert_eq!(owners[0].1, "both");
    }
}

#[tokio::test]
async fn a_library_cursor_expires_when_the_set_or_its_revision_moves() {
    let mut t = library();
    let first = |app: Router| async move {
        let (_, body) = page(&app, "limit=3").await;
        let page: ArtifactPage = serde_json::from_value(body).unwrap();
        page.next_cursor.expect("a next page")
    };

    // The same filter must come back with the cursor.
    let cursor = first(t.app.clone()).await;
    let (status, body) = page(&t.app, &format!("limit=3&cursor={cursor}&agent=other")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, _) = page(&t.app, "limit=3&cursor=not-a-cursor").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // A one-store library's own cursor, given to the merged one.
    let (status, body) = page(&t.app, "limit=3&cursor=%7B%22epoch%22%3A%22x%22%7D").await;
    assert_eq!(status, StatusCode::GONE, "{body}");

    // A new order of the stores moves the generation.
    t.stores.set_order(&["beta".into(), "alpha".into()]);
    let (status, body) = page(&t.app, &format!("limit=3&cursor={cursor}")).await;
    assert_eq!(status, StatusCode::GONE, "{body}");
    assert_eq!(body["error"]["code"], "cursor_expired");
    t.stores.set_order(&["alpha".into(), "beta".into()]);

    // A publication in beta moves the summed revision once the hub reads it.
    let cursor = first(t.app.clone()).await;
    let (status, _) = page(&t.app, &format!("limit=3&cursor={cursor}")).await;
    assert_eq!(status, StatusCode::OK);
    t.beta
        .store
        .apply(&Batch {
            ops: vec![publication("b1", "b0", 0)],
            ..Batch::default()
        })
        .unwrap();
    t.hub.rewarm_store("beta", t.beta.store.conn()).unwrap();
    let (status, body) = page(&t.app, &format!("limit=3&cursor={cursor}")).await;
    assert_eq!(status, StatusCode::GONE, "{body}");

    // A store leaves: the set is one store again, and a merged cursor is
    // refused as expired, never read as that store's own.
    let cursor = first(t.app.clone()).await;
    t.stores.remove("beta");
    t.hub.remove_store("beta", 1);
    let (status, body) = page(&t.app, &format!("limit=3&cursor={cursor}")).await;
    assert_eq!(status, StatusCode::GONE, "{body}");
    let (status, body) = page(&t.app, "limit=3").await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A cold run's control that answers for one run id.
struct Run(&'static str);

impl IngestionControl for Run {
    fn snapshot(&self) -> Ingestion {
        Ingestion {
            id: self.0.into(),
            index_id: format!("index-{}", self.0),
            revision: 1,
            state: IngestionState::Running,
            phase: None,
            created_at: 1,
            updated_at: 1,
            progress_epoch: "e".into(),
            runtime_ids: Vec::new(),
            allowed_actions: Vec::new(),
            error: None,
        }
    }

    fn observe_phase(&self, _phase: rosetta_protocol::IngestPhase) {}

    fn command(
        &self,
        id: &str,
        _index_id: &str,
        _key: &str,
        _action: IngestionAction,
        _request: IngestionControlRequest,
    ) -> Result<IngestionReply, ApiError> {
        if id == self.0 {
            Ok(IngestionReply {
                run: self.snapshot(),
                accepted: true,
            })
        } else {
            Err(ApiError {
                code: ErrorCode::NotFound,
                message: "unknown ingestion".into(),
                details: None,
            })
        }
    }
}

fn with_run(db: &Db, name: &str, run: &'static str) -> Arc<StoreHandle> {
    let health = DaemonHealth::new(1).with_ingestion(Arc::new(Run(run)));
    Arc::new(
        StoreHandle::new(
            name,
            db.path.clone(),
            Arc::new(ProjectionReader::file(db.path.clone())),
            Arc::new(db.search.clone()),
        )
        .with_health(Arc::new(health)),
    )
}

#[tokio::test]
async fn a_cold_runs_routes_are_answered_by_the_store_whose_run_it_is() {
    let alpha = db(&["a1"], Vec::new());
    let beta = db(&["b1"], Vec::new());
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    let (_home, app) = served(
        hub,
        vec![
            with_run(&alpha, "alpha", "run-alpha"),
            with_run(&beta, "beta", "run-beta"),
        ],
        EnrolledRuntimes::default(),
    );
    for run in ["run-alpha", "run-beta"] {
        let reply = get(&app, &format!("/api/ingestions/{run}")).await;
        assert_eq!(reply.status, StatusCode::OK, "{run}: {}", reply.body);
        assert_eq!(reply.body["id"], run);
    }
    let unknown = get(&app, "/api/ingestions/run-gamma").await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    assert_eq!(unknown.body["error"]["message"], "unknown ingestion");
}

#[tokio::test]
async fn an_enrolled_runtimes_label_is_said_over_every_store() {
    let alpha = db(&["a1"], Vec::new());
    let beta = db(&["b1"], Vec::new());
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    hub.set_stores(vec!["alpha".into(), "beta".into()]);
    hub.warm_store("alpha", alpha.store.conn()).unwrap();
    hub.warm_store("beta", beta.store.conn()).unwrap();
    let (_home, app) = served(
        hub,
        vec![handle("alpha", &alpha), handle("beta", &beta)],
        EnrolledRuntimes::new([("rt1".to_string(), Some("Work".to_string()))]),
    );
    let runtimes = get(&app, "/api/runtimes").await.body;
    let runtimes = runtimes["runtimes"].as_array().unwrap();
    assert_eq!(
        runtimes.len(),
        1,
        "one row per runtime id, over both stores"
    );
    assert_eq!(runtimes[0]["label"], "Work");
    assert_eq!(runtimes[0]["provenance"], "enrolled");
}
