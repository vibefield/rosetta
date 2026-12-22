//! The transport across stores: the four store routes over the daemon's
//! control (and over a state that has none), the grant they refuse, every
//! per-session read answered by the store that owns the session, a member
//! found in the store that holds it with its rendition made there, a member
//! being sent when its store closes, and search that keeps a hit only from the
//! owner.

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

    fn adopt_prices(&self, file: &str) -> Result<(), ControlError> {
        self.calls.lock().unwrap().push(format!("prices {file}"));
        match file {
            "older" => Err(ControlError::Invalid("it is from yesterday".into())),
            _ => Ok(()),
        }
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
async fn a_price_file_goes_to_the_daemon_whole_and_a_refusal_keeps_its_reason() {
    let control = Arc::new(FakeControl::default());
    let t = plain_two(Some(control.clone()));
    let taken = send(&t.app, "POST", "/api/pricing", &bearer(), "the file").await;
    assert_eq!(taken.status, StatusCode::OK, "{}", taken.body);
    // The answer is the book in use, as the read says it.
    let read = get(&t.app, "/api/pricing").await.body;
    assert_eq!(taken.body, read["book"]);
    assert_eq!(taken.body["version"], read["catalog_version"]);
    assert_eq!(taken.body["built_in"], true);

    let refused = send(&t.app, "POST", "/api/pricing", &bearer(), "older").await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.body["error"]["code"], "bad_request");
    assert_eq!(refused.body["error"]["message"], "it is from yesterday");
    assert_eq!(
        *control.calls.lock().unwrap(),
        vec!["prices the file", "prices older"]
    );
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
        ("POST", "/api/pricing"),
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
async fn bounded_session_lists_match_the_filtered_full_sort() {
    use rosetta_core::rows::{ProjectRow, SessionRole, SessionRow};
    use rosetta_protocol::SessionsResponse;

    let mut ops = vec![IngestOp::Project(ProjectRow {
        id: "p2".into(),
        name: "other".into(),
        root_paths: vec!["/w/other".into()],
        git_repo: None,
    })];
    // Many equal timestamps and some unknowns, interspersed with another
    // project. Even the smallest page has to break ties by id.
    for i in 0..33 {
        let id = format!("s{i:02}");
        let mut row = session(&id);
        if i % 3 == 0 {
            row.project_id = Some("p2".into());
        }
        ops.push(IngestOp::SessionMeta(row));
        if i % 4 != 0 {
            ops.push(prompt(&id, &format!("prompt-{i}"), 0, "same activity"));
        }
    }
    let mut child = session("child");
    child.parent_session_id = Some("s01".into());
    child.root_session_id = "s01".into();
    child.role = SessionRole::Subagent;
    ops.push(IngestOp::SessionMeta(child));
    ops.push(prompt("child", "child-prompt", 0, "child activity"));
    let t = two(db(&[], ops), db(&["s01", "beta"], vec![]), None);
    let mut expected = t.hub.sessions();
    expected
        .retain(|row| row.parent_session_id.is_none() && row.project_id.as_deref() == Some("p1"));
    expected.sort_by(SessionRow::compare_recent);
    for limit in [1, 2, 3, 8, 12, 23, 24] {
        let page = get(&t.app, &format!("/api/sessions?project=p1&limit={limit}")).await;
        let page: SessionsResponse = serde_json::from_value(page.body).unwrap();
        assert_eq!(page.sessions, expected[..limit.min(expected.len())]);
    }
    let page = get(&t.app, "/api/sessions?project=p1&native_session_id=native-s03,native-child,%20native-child,native-s02&limit=2").await;
    let page: SessionsResponse = serde_json::from_value(page.body).unwrap();
    assert_eq!(
        page.sessions
            .iter()
            .map(|r| r.id.as_str())
            .collect::<Vec<_>>(),
        ["child", "s02"]
    );
}

#[test]
fn session_scope_and_store_pages_keep_ownership_and_explicit_ancestry() {
    let mut ops = Vec::new();
    for (id, parent) in [("child", "root"), ("branch", "child"), ("leaf", "branch")] {
        let mut row = session(id);
        row.parent_session_id = Some(parent.into());
        row.root_session_id = "root".into();
        row.role = rosetta_core::rows::SessionRole::Subagent;
        ops.push(IngestOp::SessionMeta(row));
    }
    let t = two(
        db(&["root", "shared"], ops),
        db(&["shared", "z", "t", "w", "v"], vec![]),
        None,
    );
    let hub = &t.hub;
    assert_eq!(
        hub.session_scope(&["child".into(), "missing".into()]),
        ["child", "missing", "branch"]
    );
    let mut all = hub.session_scope(&["root".into(), "child".into()]);
    all.sort();
    assert_eq!(all, ["branch", "child", "leaf", "root"]);
    let page = |name: &str, after: Option<&str>| {
        let (rows, more) = hub.owned_sessions_after(name, after, 2);
        (rows.into_iter().map(|row| row.id).collect::<Vec<_>>(), more)
    };
    assert_eq!(
        page("alpha", None),
        (vec!["root".into(), "shared".into()], false)
    );
    assert_eq!(page("beta", None), (vec!["t".into(), "v".into()], true));
    assert_eq!(
        page("beta", Some("v")),
        (vec!["w".into(), "z".into()], false)
    );
    hub.set_stores(vec!["beta".into(), "alpha".into()]);
    assert_eq!(
        page("beta", None),
        (vec!["shared".into(), "t".into()], true)
    );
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
        ("POST", "/api/pricing", StatusCode::BAD_REQUEST),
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

/// A video member of `len` bytes (an `ftyp` box, then padding): several of
/// the reads its body is sent in.
fn clip(len: usize) -> ProjectionAsset {
    let mut bytes = Vec::with_capacity(len);
    bytes.extend_from_slice(&24_u32.to_be_bytes());
    bytes.extend_from_slice(b"ftypisom");
    bytes.extend_from_slice(&[0, 0, 2, 0]);
    bytes.extend_from_slice(b"isomiso2");
    bytes.extend((bytes.len()..len).map(|index| (index % 251) as u8));
    ProjectionAsset::new("video/mp4", bytes).unwrap()
}

/// Alpha with nothing, beta holding `asset`.
fn beta_holding(asset: &ProjectionAsset) -> Two {
    two(
        db(&["a1"], Vec::new()),
        db(
            &["b1"],
            vec![IngestOp::ProjectionAsset {
                asset: asset.clone(),
            }],
        ),
        None,
    )
}

/// The answer to one request with the daemon's bearer, its body not yet read.
async fn asked(
    app: &axum::Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
) -> axum::response::Response {
    use tower::ServiceExt;
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", bearer());
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    app.clone()
        .oneshot(request.body(axum::body::Body::empty()).unwrap())
        .await
        .unwrap()
}

/// A member being sent when its store closes (the transport's half of a
/// delete) is read no further: its body ends with an error, so its
/// connection ends short. The close waits for the read already handed to the
/// connection until that is written, here dropped. Whole, and by an open
/// range as a player asks.
#[tokio::test]
async fn a_member_being_sent_when_its_store_closes_is_read_no_further() {
    use http_body_util::BodyExt;
    let asset = clip(1024 * 1024);
    let uri = format!("/api/assets/{}", asset.file_name().unwrap());
    for (range, status) in [
        (None, StatusCode::OK),
        (Some("bytes=300000-"), StatusCode::PARTIAL_CONTENT),
    ] {
        let t = beta_holding(&asset);
        let headers: Vec<(&str, &str)> = range.map(|range| ("range", range)).into_iter().collect();
        let answer = asked(&t.app, "GET", &uri, &headers).await;
        assert_eq!(answer.status(), status);
        let mut body = answer.into_body();
        let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(first.len(), 256 * 1024);

        let beta = t.stores.remove("beta").unwrap();
        assert!(
            !beta.close_renditions(Duration::from_millis(50)),
            "{range:?}: the close ended while a read of the member was still to be written"
        );
        drop(first);
        assert!(
            body.frame().await.unwrap().is_err(),
            "{range:?}: the member was read on after its store closed"
        );
        assert!(body.frame().await.is_none());
        assert!(
            beta.close_renditions(Duration::ZERO),
            "{range:?}: the close still waits after the member's body ended"
        );
    }
}

/// A member asked of a store that is closed and not yet out of the set is
/// not found, by GET and by HEAD.
#[tokio::test]
async fn a_member_asked_of_a_closed_store_is_not_found() {
    let asset = clip(4096);
    let uri = format!("/api/assets/{}", asset.file_name().unwrap());
    let t = beta_holding(&asset);
    assert_eq!(get(&t.app, &uri).await.status, StatusCode::OK);
    assert!(
        t.stores
            .get("beta")
            .unwrap()
            .close_renditions(Duration::ZERO)
    );
    for method in ["GET", "HEAD"] {
        assert_eq!(
            asked(&t.app, method, &uri, &[]).await.status(),
            StatusCode::NOT_FOUND,
            "{method}"
        );
    }
}

/// A member two stores hold is answered by the other once one of them is
/// closed, though the closed one is first in order and not yet out of the
/// set: the member itself, and a rendition of it, made in the other's folder.
#[tokio::test]
async fn a_member_two_stores_hold_is_answered_by_the_other_once_one_is_closed() {
    let asset = picture();
    let name = asset.file_name().unwrap();
    let holding = || {
        db(
            &["s1"],
            vec![IngestOp::ProjectionAsset {
                asset: asset.clone(),
            }],
        )
    };
    let t = two(holding(), holding(), None);
    assert!(
        t.stores
            .get("alpha")
            .unwrap()
            .close_renditions(Duration::ZERO)
    );
    let whole = get(&t.app, &format!("/api/assets/{name}")).await;
    assert_eq!(whole.status, StatusCode::OK);
    assert_eq!(whole.bytes, asset.bytes);
    let tile = get(&t.app, &format!("/api/assets/{name}?image=tile")).await;
    assert_eq!(tile.status, StatusCode::OK);
    let made = |db: &Path| {
        files_under(&rosetta_store::assets::asset_root(db))
            .into_iter()
            .filter(|path| path.file_name().is_some_and(|file| file != name.as_str()))
            .count()
    };
    assert!(
        made(&t.beta.path) > 0,
        "the rendition is made in beta's folder"
    );
    assert_eq!(
        made(&t.alpha.path),
        0,
        "nothing is written in the closed store's"
    );
}

/// A member whose check is still under way when its store closes is not
/// found once the check ends, by GET and by HEAD: no head of a 200 follows
/// the close. The store closes here from inside the check, its wait over at
/// once, as a delete's is when a large member takes longer to hash.
#[tokio::test]
async fn a_member_whose_check_outlives_its_stores_close_is_not_found() {
    use rosetta_server::http::members::{TRUST_AFTER, VerifiedMembers};
    let asset = clip(4096);
    let uri = format!("/api/assets/{}", asset.file_name().unwrap());
    for method in ["GET", "HEAD"] {
        let holding = db(
            &["b1"],
            vec![IngestOp::ProjectionAsset {
                asset: asset.clone(),
            }],
        );
        let t = two_shaped(
            db(&["a1"], Vec::new()),
            holding,
            None,
            |mut state, stores| {
                let stores = stores.clone();
                state.members = Arc::new(VerifiedMembers::with_clock(
                    TRUST_AFTER,
                    Arc::new(move || {
                        if let Some(beta) = stores.get("beta") {
                            beta.close_renditions(Duration::ZERO);
                        }
                        std::time::SystemTime::now()
                    }),
                ));
                state
            },
        );
        assert_eq!(
            asked(&t.app, method, &uri, &[]).await.status(),
            StatusCode::NOT_FOUND,
            "{method}"
        );
    }
}

/// An answer that sends nothing of the member (a HEAD, a 304, a 416) holds
/// nothing of its store once it is made: the close does not wait for it.
#[tokio::test]
async fn an_answer_with_no_byte_of_the_member_holds_nothing_of_its_store() {
    let asset = clip(4096);
    let name = asset.file_name().unwrap();
    let uri = format!("/api/assets/{name}");
    let etag = format!("\"{}\"", &name[..64]);
    let t = beta_holding(&asset);
    let head = asked(&t.app, "HEAD", &uri, &[]).await;
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(head.headers()["content-length"], "4096");
    let unchanged = asked(&t.app, "GET", &uri, &[("if-none-match", &etag)]).await;
    assert_eq!(unchanged.status(), StatusCode::NOT_MODIFIED);
    let outside = asked(&t.app, "GET", &uri, &[("range", "bytes=9000-")]).await;
    assert_eq!(outside.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert!(
        t.stores
            .remove("beta")
            .unwrap()
            .close_renditions(Duration::ZERO),
        "the close waited for an answer that sends nothing of the member"
    );
    drop((head, unchanged, outside));
}

/// On a real connection, a reader that stops reading a member (a paused
/// player holding its range open) is sent no more than its connection had
/// when the store closed: the member is larger than a loopback connection
/// buffers, and it never arrives whole. The close waits, at most its time,
/// for the reads the connection holds unwritten, and ends once the
/// connection has.
#[tokio::test(flavor = "multi_thread")]
async fn a_reader_that_stops_reading_a_member_is_sent_no_more_once_its_store_closed() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let asset = clip(32 << 20);
    let t = beta_holding(&asset);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = t.app.clone();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut reader = tokio::net::TcpStream::connect(address).await.unwrap();
    let request = format!(
        "GET /api/assets/{} HTTP/1.1\r\nHost: rosetta\r\nAuthorization: {}\r\nConnection: close\r\n\r\n",
        asset.file_name().unwrap(),
        bearer()
    );
    reader.write_all(request.as_bytes()).await.unwrap();
    let mut head = [0; 12];
    reader.read_exact(&mut head).await.unwrap();
    assert_eq!(&head, b"HTTP/1.1 200");

    let beta = t.stores.remove("beta").unwrap();
    let closing = beta.clone();
    tokio::task::spawn_blocking(move || closing.close_renditions(Duration::from_millis(300)))
        .await
        .unwrap();
    let mut rest = Vec::new();
    // The connection ends short of the member's length, with or without a reset.
    let _ = reader.read_to_end(&mut rest).await;
    assert!(
        rest.len() < asset.bytes.len(),
        "the whole member arrived after its store closed"
    );
    let closed =
        tokio::task::spawn_blocking(move || beta.close_renditions(Duration::from_secs(30)));
    assert!(
        closed.await.unwrap(),
        "the close still waits after the connection ended"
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
