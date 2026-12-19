//! `GET /api/session-sources`: each asked session the daemon holds is
//! answered from the daemon's look at its agent's root, in the order asked,
//! whichever store holds it; a session it does not hold is left out; without
//! a look every answer is "cannot say"; and only the bearer may ask.

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;

use rosetta_core::IngestOp;
use rosetta_core::rows::{SessionRole, SessionRow};
use rosetta_protocol::{SessionSource, SessionSourcesResponse};
use rosetta_server::{MAX_SESSION_SOURCES, SessionSourceProbe};

mod stores_support;
use stores_support::*;

/// One ask of the daemon's look, as it arrived.
#[derive(Debug, Clone)]
struct Asked {
    kind: String,
    data_root: String,
    natives: Vec<String>,
    fresh: bool,
}

/// A daemon's look that knows which native sessions its one root holds, and
/// records what it was asked.
#[derive(Default)]
struct FakeRoots {
    held: Vec<&'static str>,
    /// Native ids the look cannot speak for.
    unsaid: Vec<&'static str>,
    asked: Mutex<Vec<Asked>>,
}

impl SessionSourceProbe for FakeRoots {
    fn present(
        &self,
        kind: &str,
        data_root: &str,
        native_session_ids: &[String],
        fresh: bool,
    ) -> Vec<Option<bool>> {
        self.asked.lock().unwrap().push(Asked {
            kind: kind.to_owned(),
            data_root: data_root.to_owned(),
            natives: native_session_ids.to_vec(),
            fresh,
        });
        native_session_ids
            .iter()
            .map(|id| {
                if self.unsaid.contains(&id.as_str()) {
                    None
                } else {
                    Some(self.held.contains(&id.as_str()))
                }
            })
            .collect()
    }
}

fn child(id: &str, parent: &str) -> IngestOp {
    IngestOp::SessionMeta(SessionRow {
        parent_session_id: Some(parent.into()),
        root_session_id: parent.into(),
        role: SessionRole::Subagent,
        ..session(id)
    })
}

fn served(probe: Option<Arc<FakeRoots>>) -> Two {
    two_shaped(
        db(&["a1", "a2"], vec![child("a1-child", "a1")]),
        db(&["b1"], Vec::new()),
        None,
        |state, _| match probe {
            Some(probe) => state.with_session_sources(probe),
            None => state,
        },
    )
}

fn source(session_id: &str, present: Option<bool>) -> SessionSource {
    SessionSource {
        session_id: session_id.into(),
        present,
    }
}

async fn ask(app: &axum::Router, query: &str) -> SessionSourcesResponse {
    let reply = get(app, &format!("/api/session-sources?{query}")).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    serde_json::from_value(reply.body).unwrap()
}

#[tokio::test]
async fn each_held_session_is_answered_from_its_agents_root_in_the_order_asked() {
    let probe = Arc::new(FakeRoots {
        held: vec!["native-a1", "native-a1-child", "native-b1"],
        unsaid: vec![],
        ..FakeRoots::default()
    });
    let two = served(Some(probe.clone()));
    // b1 is the second store's; a2's transcript is gone; a child is asked by
    // its own id; a session no store holds is left out.
    let answer = ask(&two.app, "session_id=b1,a2,nobody,a1-child,a1").await;
    assert_eq!(
        answer.sources,
        [
            source("b1", Some(true)),
            source("a2", Some(false)),
            source("a1-child", Some(true)),
            source("a1", Some(true)),
        ]
    );
    // One look for the one root every session's runtime names, with each
    // session's native id, and no fresh walk unless it is asked.
    let asked = probe.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1, "{asked:?}");
    let first = &asked[0];
    assert_eq!(
        (first.kind.as_str(), first.data_root.as_str()),
        ("test", "/tmp/test")
    );
    assert_eq!(
        first.natives,
        ["native-b1", "native-a2", "native-a1-child", "native-a1"]
    );
    assert!(!first.fresh);

    ask(&two.app, "session_id=a1&fresh=1").await;
    assert!(
        probe.asked.lock().unwrap()[1].fresh,
        "fresh=1 reaches the look"
    );
}

#[tokio::test]
async fn what_the_look_cannot_say_is_null_on_the_wire_never_false_or_left_out() {
    let probe = Arc::new(FakeRoots {
        held: vec![],
        unsaid: vec!["native-a1"],
        ..FakeRoots::default()
    });
    let two = served(Some(probe));
    let reply = get(&two.app, "/api/session-sources?session_id=a1,a2").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.body,
        serde_json::json!({ "sources": [
            { "session_id": "a1", "present": null },
            { "session_id": "a2", "present": false },
        ] })
    );
}

#[tokio::test]
async fn with_no_look_every_held_session_is_answered_cannot_say() {
    let two = served(None);
    let answer = ask(&two.app, "session_id=a1,nobody,b1").await;
    assert_eq!(answer.sources, [source("a1", None), source("b1", None)]);
    // A session none of the asked ids names: an empty answer, never a 404.
    assert_eq!(ask(&two.app, "session_id=nobody").await.sources, []);
}

#[tokio::test]
async fn a_malformed_ask_is_refused_before_any_look() {
    let probe = Arc::new(FakeRoots::default());
    let two = served(Some(probe.clone()));
    let too_many = vec!["a1"; MAX_SESSION_SOURCES + 1].join(",");
    for query in [
        String::new(),
        "session_id=".to_owned(),
        "session_id=a1,,a2".to_owned(),
        "session_id=a1&fresh=2".to_owned(),
        format!("session_id={too_many}"),
    ] {
        let reply = get(&two.app, &format!("/api/session-sources?{query}")).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(reply.body["error"]["code"], "bad_request", "{query}");
    }
    assert!(probe.asked.lock().unwrap().is_empty());
    // The most a call may ask is answered.
    let most = vec!["a1"; MAX_SESSION_SOURCES].join(",");
    assert_eq!(
        ask(&two.app, &format!("session_id={most}"))
            .await
            .sources
            .len(),
        MAX_SESSION_SOURCES
    );
}

#[tokio::test]
async fn only_the_bearer_may_ask_what_is_on_this_machines_disk() {
    let probe = Arc::new(FakeRoots::default());
    let two = served(Some(probe.clone()));
    let uri = "/api/session-sources?session_id=a1";
    let granted = call(&two.app, "GET", uri, &grant_for("a1")).await;
    assert_eq!(granted.status, StatusCode::UNAUTHORIZED);
    assert_eq!(granted.reason.as_deref(), Some("wrong-route"));
    let stranger = call(&two.app, "GET", uri, "Bearer not-this-daemons-bearer").await;
    assert_eq!(stranger.status, StatusCode::UNAUTHORIZED);
    assert!(probe.asked.lock().unwrap().is_empty());
}
