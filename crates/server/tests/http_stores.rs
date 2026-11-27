//! The transport across stores: the four store routes over the daemon's
//! control (and over a state that has none), the grant they refuse, every
//! per-session read answered by the store that owns the session, a member
//! found in the store that holds it with its rendition made there, and search
//! that keeps a hit only from the owner.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;

use rosetta_core::{IngestOp, ProjectionAsset};
use rosetta_protocol::{
    DeleteStoreResponse, ReloadResponse, SearchResponse, SplitState, StoreChange, StoreRow,
    StoreSession, StoreSessionsResponse, StoreSplit, StoreState, StoresResponse, TimelinePage,
    TurnPage,
};
use rosetta_search::SearchState;
use rosetta_server::{AppState, ControlError, Hub, HubConfig, StoreControl, router};

mod stores_support;
use stores_support::*;

/// A daemon's control that answers canned rows and records each call.
#[derive(Default)]
struct FakeControl {
    calls: Mutex<Vec<String>>,
}

fn store_row(name: &str) -> StoreRow {
    StoreRow {
        name: name.into(),
        state: StoreState::Live,
        named: true,
        sources: Vec::new(),
        sessions: 3,
        bytes: Some(4_096),
        measured_at: Some(1_000),
        canonical_ready: true,
        search: SearchState::synchronous(),
        error: None,
    }
}

impl StoreControl for FakeControl {
    fn list(&self) -> StoresResponse {
        self.calls.lock().unwrap().push("list".into());
        StoresResponse {
            format: 2,
            stores: vec![store_row("alpha"), store_row("beta")],
            legacy: None,
            split: Some(StoreSplit {
                state: SplitState::Done,
                stores_done: 2,
                stores_total: 2,
                unassigned_sessions: 0,
            }),
        }
    }

    fn sessions(
        &self,
        name: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<StoreSessionsResponse, ControlError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("sessions {name} {cursor:?} {limit}"));
        Ok(StoreSessionsResponse {
            name: name.into(),
            sessions: Vec::new(),
            next: Some("after".into()),
        })
    }

    fn reload(&self, wait: Duration) -> Result<ReloadResponse, ControlError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("reload {}", wait.as_millis()));
        Ok(ReloadResponse {
            format: 2,
            stores: vec![rosetta_protocol::ReloadedStore {
                name: "beta".into(),
                change: StoreChange::Updated,
                sessions: None,
                bytes: None,
                removed: None,
            }],
            selected: Vec::new(),
            removed_sessions: 0,
            split: None,
        })
    }

    fn delete(&self, name: &str) -> Result<DeleteStoreResponse, ControlError> {
        self.calls.lock().unwrap().push(format!("delete {name}"));
        match name {
            "named" => Err(ControlError::Conflict("the record still names it".into())),
            "nobody" => Err(ControlError::NotFound("no store nobody".into())),
            "_home" => Err(ControlError::Invalid("the home store".into())),
            "late" => Err(ControlError::ShuttingDown),
            _ => Ok(DeleteStoreResponse {
                deleted: name.into(),
                sessions: 3,
                bytes: None,
                removed: true,
            }),
        }
    }
}

#[tokio::test]
async fn the_store_routes_answer_from_the_daemons_control() {
    let control = Arc::new(FakeControl::default());
    let t = plain_two(Some(control.clone()));
    let list = get(&t.app, "/api/stores").await;
    assert_eq!(list.status, StatusCode::OK);
    let list: StoresResponse = serde_json::from_value(list.body).unwrap();
    assert_eq!(list, control.list());

    let sessions = get(&t.app, "/api/stores/beta/sessions?limit=2&cursor=c1").await;
    assert_eq!(sessions.status, StatusCode::OK);
    let sessions: StoreSessionsResponse = serde_json::from_value(sessions.body).unwrap();
    assert_eq!(sessions.next.as_deref(), Some("after"));
    // No limit is the most a page answers.
    get(&t.app, "/api/stores/beta/sessions").await;

    let reload = post(&t.app, "/api/enrollment/reload?wait_ms=500").await;
    assert_eq!(reload.status, StatusCode::OK);
    serde_json::from_value::<ReloadResponse>(reload.body).unwrap();
    // No wait is two seconds.
    post(&t.app, "/api/enrollment/reload").await;

    let deleted = post(&t.app, "/api/stores/beta/delete").await;
    assert_eq!(deleted.status, StatusCode::OK);
    let deleted: DeleteStoreResponse = serde_json::from_value(deleted.body).unwrap();
    assert_eq!(deleted.deleted, "beta");

    assert_eq!(
        *control.calls.lock().unwrap(),
        vec![
            "list",
            "list",
            "sessions beta Some(\"c1\") 2",
            "sessions beta None 5000",
            "reload 500",
            "reload 2000",
            "delete beta",
        ]
    );
}

#[tokio::test]
async fn the_store_routes_refuse_a_bound_they_do_not_take() {
    let control = Arc::new(FakeControl::default());
    let t = plain_two(Some(control.clone()));
    for (method, uri) in [
        ("GET", "/api/stores/beta/sessions?limit=0"),
        ("GET", "/api/stores/beta/sessions?limit=5001"),
        ("POST", "/api/enrollment/reload?wait_ms=10001"),
    ] {
        let reply = call(&t.app, method, uri, &bearer()).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(reply.body["error"]["code"], "bad_request", "{uri}");
    }
    assert!(control.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_control_refusal_keeps_its_status_and_code() {
    let t = plain_two(Some(Arc::new(FakeControl::default())));
    for (name, status, code) in [
        ("named", StatusCode::CONFLICT, "invalid_transition"),
        ("nobody", StatusCode::NOT_FOUND, "not_found"),
        ("_home", StatusCode::BAD_REQUEST, "bad_request"),
        ("late", StatusCode::SERVICE_UNAVAILABLE, "shutting_down"),
    ] {
        let reply = post(&t.app, &format!("/api/stores/{name}/delete")).await;
        assert_eq!(reply.status, status, "{name}");
        assert_eq!(reply.body["error"]["code"], code, "{name}");
    }
}

#[tokio::test]
async fn no_grant_opens_a_store_route() {
    let t = plain_two(Some(Arc::new(FakeControl::default())));
    let grant = grant_for("a1");
    for (method, uri) in [
        ("GET", "/api/stores"),
        ("GET", "/api/stores/alpha/sessions"),
        ("POST", "/api/enrollment/reload"),
        ("POST", "/api/stores/alpha/delete"),
    ] {
        let reply = call(&t.app, method, uri, &grant).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{uri}");
        assert_eq!(reply.reason.as_deref(), Some("wrong-route"), "{uri}");
    }
    // The same grant opens its own session's read.
    let own = call(&t.app, "GET", "/api/sessions/a1/turns", &grant).await;
    assert_eq!(own.status, StatusCode::OK);
}

#[tokio::test]
async fn a_state_without_control_lists_what_it_serves_and_changes_nothing() {
    let home = db(&["s2", "s1"], Vec::new());
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    hub.warm(home.store.conn()).unwrap();
    let app = router(AppState::new(hub, home.path.clone()).with_auth(Arc::new(policy())));

    let list = get(&app, "/api/stores").await;
    assert_eq!(list.status, StatusCode::OK);
    let list: StoresResponse = serde_json::from_value(list.body).unwrap();
    assert_eq!(list.format, 1);
    assert_eq!(list.stores.len(), 1);
    assert_eq!(list.stores[0].name, "_home");
    assert_eq!(list.stores[0].sessions, 2);
    assert!(list.legacy.is_none() && list.split.is_none());

    let first = get(&app, "/api/stores/_home/sessions?limit=1").await;
    let first: StoreSessionsResponse = serde_json::from_value(first.body).unwrap();
    let ids = |page: &StoreSessionsResponse| {
        page.sessions
            .iter()
            .map(|row: &StoreSession| row.session_id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&first), vec!["s1"]);
    assert_eq!(first.sessions[0].kind, "test");
    assert_eq!(first.sessions[0].native_session_id, "native-s1");
    let next = first.next.expect("a second page");
    let second = get(
        &app,
        &format!("/api/stores/_home/sessions?limit=1&cursor={next}"),
    )
    .await;
    let second: StoreSessionsResponse = serde_json::from_value(second.body).unwrap();
    assert_eq!(ids(&second), vec!["s2"]);
    assert_eq!(second.next, None);

    for (method, uri, status) in [
        (
            "GET",
            "/api/stores/elsewhere/sessions",
            StatusCode::NOT_FOUND,
        ),
        ("POST", "/api/enrollment/reload", StatusCode::BAD_REQUEST),
        ("POST", "/api/stores/_home/delete", StatusCode::BAD_REQUEST),
        (
            "POST",
            "/api/stores/elsewhere/delete",
            StatusCode::NOT_FOUND,
        ),
    ] {
        let reply = call(&app, method, uri, &bearer()).await;
        assert_eq!(reply.status, status, "{uri}");
    }
}

fn timeline_ids(page: &TimelinePage) -> Vec<String> {
    page.entries
        .iter()
        .map(|entry| entry.timeline_id.clone())
        .collect()
}

#[tokio::test]
async fn each_per_session_read_answers_from_the_store_that_owns_the_session() {
    // `both` is held by the two stores, each with rows of its own: alpha,
    // first in record order, owns it.
    let t = two(
        db(
            &["a1", "both"],
            vec![
                prompt("a1", "a1-p", 0, "alpha prompt"),
                reply("a1", "a1-r", 1, "alpha reply"),
                prompt("both", "both-alpha", 0, "held by alpha"),
            ],
        ),
        db(
            &["b1", "both"],
            vec![
                prompt("b1", "b1-p", 0, "beta prompt"),
                prompt("both", "both-beta", 0, "held by beta"),
            ],
        ),
        None,
    );
    let timeline = |id: &str| format!("/api/sessions/{id}/timeline");
    for (id, expected) in [
        ("a1", vec!["a1-p", "a1-r"]),
        ("b1", vec!["b1-p"]),
        ("both", vec!["both-alpha"]),
    ] {
        let reply = get(&t.app, &timeline(id)).await;
        assert_eq!(reply.status, StatusCode::OK, "{id}: {}", reply.body);
        let page: TimelinePage = serde_json::from_value(reply.body).unwrap();
        assert_eq!(timeline_ids(&page), expected, "{id}");
    }
    let turns = get(&t.app, "/api/sessions/b1/turns").await;
    let turns: TurnPage = serde_json::from_value(turns.body).unwrap();
    assert_eq!(turns.turns.len(), 1);
    assert_eq!(turns.turns[0].key, "b1-p");
    let entry = get(&t.app, "/api/sessions/b1/timeline/b1-p").await;
    assert_eq!(entry.status, StatusCode::OK);
    let rows = get(&t.app, "/api/sessions/b1/turns/b1-p/rows").await;
    let rows: TimelinePage = serde_json::from_value(rows.body).unwrap();
    assert_eq!(timeline_ids(&rows), vec!["b1-p"]);
    // A session no store holds is the first store's honest 404.
    let missing = get(&t.app, &timeline("nobody")).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    // The two stores stay apart: alpha holds no row of b1.
    assert!(
        rosetta_store::queries::session_stream_state(t.alpha.store.conn(), "b1")
            .unwrap()
            .is_none()
    );
    assert!(
        rosetta_store::queries::session_stream_state(t.beta.store.conn(), "b1")
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn a_member_of_the_second_store_is_served_and_its_rendition_made_in_that_store() {
    let asset = picture();
    let name = asset.file_name().unwrap();
    let t = two(
        db(&["a1"], Vec::new()),
        db(
            &["b1"],
            vec![IngestOp::ProjectionAsset {
                asset: asset.clone(),
            }],
        ),
        None,
    );
    let whole = get(&t.app, &format!("/api/assets/{name}")).await;
    assert_eq!(whole.status, StatusCode::OK);
    assert_eq!(whole.bytes, asset.bytes);

    let rendition = get(&t.app, &format!("/api/assets/{name}?image=tile")).await;
    assert_eq!(rendition.status, StatusCode::OK);
    let alpha_media = rosetta_store::assets::asset_root(&t.alpha.path);
    let beta_media = rosetta_store::assets::asset_root(&t.beta.path);
    let made = |root: &Path| {
        files_under(root)
            .into_iter()
            .filter(|path| path.file_name().is_some_and(|file| file != name.as_str()))
            .count()
    };
    assert!(
        made(&beta_media) > 0,
        "the rendition lives in beta's folder"
    );
    assert_eq!(made(&alpha_media), 0, "nothing is written in alpha's");

    // A member no store holds is a 404.
    let other = ProjectionAsset::new("image/png", b"not held".to_vec())
        .unwrap()
        .file_name()
        .unwrap();
    let missing = get(&t.app, &format!("/api/assets/{other}")).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

/// The transport's half of a store's delete: once the store leaves the set
/// and the hub, neither its member nor a rendition of it is served, and none
/// was ever made in another store's folder. Removing the folder itself, and
/// with it every rendition, is the daemon's delete.
#[tokio::test]
async fn a_picture_of_a_store_that_left_the_set_is_no_longer_served() {
    let asset = picture();
    let name = asset.file_name().unwrap();
    let t = two(
        db(&["a1"], Vec::new()),
        db(
            &["b1"],
            vec![IngestOp::ProjectionAsset {
                asset: asset.clone(),
            }],
        ),
        None,
    );
    let tile = format!("/api/assets/{name}?image=tile");
    assert_eq!(get(&t.app, &tile).await.status, StatusCode::OK);

    t.stores.remove("beta");
    t.hub.remove_store("beta", 1);
    assert_eq!(
        get(&t.app, &format!("/api/assets/{name}")).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(get(&t.app, &tile).await.status, StatusCode::NOT_FOUND);
    let alpha_media = rosetta_store::assets::asset_root(&t.alpha.path);
    assert!(
        files_under(&alpha_media).is_empty(),
        "nothing of beta's picture is in alpha's folder"
    );
}

#[tokio::test]
async fn search_keeps_a_hit_only_from_the_store_that_owns_its_session() {
    let t = two(
        db(
            &["a1", "both"],
            vec![
                prompt("a1", "a1-p", 0, "needle in alpha"),
                prompt("both", "both-alpha", 0, "needle held twice"),
            ],
        ),
        db(
            &["b1", "both"],
            vec![
                prompt("b1", "b1-p", 0, "needle in beta"),
                prompt("both", "both-beta", 0, "needle held twice"),
            ],
        ),
        None,
    );
    let reply = get(&t.app, "/api/search?q=needle").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let found: SearchResponse = serde_json::from_value(reply.body).unwrap();
    let mut ids: Vec<&str> = found
        .hits
        .iter()
        .map(|hit| hit.timeline_id.as_str())
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["a1-p", "b1-p", "both-alpha"]);
}
