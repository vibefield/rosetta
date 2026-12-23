//! `GET /api/sessions/{id}/context`: a session the daemon holds is answered
//! from its agent's own record, whichever store holds it; a session it does
//! not hold is not found; without a reader every session is unsupported; and
//! the session's own read grant opens it, no other session's does.

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;

use rosetta_protocol::{
    ContextEntry, ContextEntryKind, ContextPart, ContextPartId, ContextReading, ContextUnavailable,
    SessionContextResponse,
};
use rosetta_server::SessionContextProbe;

mod stores_support;
use stores_support::*;

/// A daemon's reader that answers one window for every session, and records
/// what it was asked.
#[derive(Default)]
struct FakeRecords {
    asked: Mutex<Vec<[String; 3]>>,
}

impl SessionContextProbe for FakeRecords {
    fn context(
        &self,
        kind: &str,
        data_root: &str,
        native_session_id: &str,
    ) -> SessionContextResponse {
        self.asked
            .lock()
            .unwrap()
            .push([kind, data_root, native_session_id].map(str::to_owned));
        SessionContextResponse::Read { reading: window() }
    }
}

fn window() -> ContextReading {
    ContextReading {
        used_tokens: 700,
        window_tokens: 1_000,
        compacts_at_tokens: None,
        parts: vec![ContextPart {
            id: ContextPartId::Conversation,
            tokens: Some(700),
            count: None,
            entries: vec![ContextEntry {
                kind: ContextEntryKind::Section,
                name: "tool-results".into(),
                scope: None,
                tokens: Some(700),
                state: None,
                holds: None,
            }],
        }],
    }
}

fn served(probe: Option<Arc<FakeRecords>>) -> Two {
    two_shaped(
        db(&["a1"], Vec::new()),
        db(&["b1"], Vec::new()),
        None,
        |state, _| match probe {
            Some(probe) => state.with_session_context(probe),
            None => state,
        },
    )
}

async fn ask(app: &axum::Router, session: &str) -> SessionContextResponse {
    let reply = get(app, &format!("/api/sessions/{session}/context")).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    serde_json::from_value(reply.body).unwrap()
}

#[tokio::test]
async fn a_session_is_answered_from_its_agents_record_whichever_store_holds_it() {
    let probe = Arc::new(FakeRecords::default());
    let two = served(Some(probe.clone()));
    for session in ["a1", "b1"] {
        assert_eq!(
            ask(&two.app, session).await,
            SessionContextResponse::Read { reading: window() }
        );
    }
    // The agent, the root its runtime's id is minted from, and the agent's
    // own id for the session: what names one record on this machine's disk.
    assert_eq!(
        *probe.asked.lock().unwrap(),
        [
            ["test", "/tmp/test", "native-a1"],
            ["test", "/tmp/test", "native-b1"],
        ]
    );
}

#[tokio::test]
async fn a_session_no_store_holds_is_not_found_and_nothing_is_read() {
    let probe = Arc::new(FakeRecords::default());
    let two = served(Some(probe.clone()));
    let reply = get(&two.app, "/api/sessions/nobody/context").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.body["error"]["code"], "not_found");
    assert!(probe.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn with_no_reader_every_session_is_unsupported_for_good() {
    assert_eq!(
        ask(&served(None).app, "a1").await,
        SessionContextResponse::Unavailable {
            reason: ContextUnavailable::Unsupported,
            retryable: false,
        }
    );
}

#[tokio::test]
async fn a_sessions_own_read_grant_opens_it_and_no_other_sessions_does() {
    let probe = Arc::new(FakeRecords::default());
    let two = served(Some(probe.clone()));
    let uri = "/api/sessions/a1/context";
    let foreign = call(&two.app, "GET", uri, &grant_for("b1")).await;
    assert_eq!(foreign.status, StatusCode::UNAUTHORIZED);
    assert_eq!(foreign.reason.as_deref(), Some("wrong-session"));
    assert!(probe.asked.lock().unwrap().is_empty());
    let own = call(&two.app, "GET", uri, &grant_for("a1")).await;
    assert_eq!(own.status, StatusCode::OK, "{}", own.body);
}
