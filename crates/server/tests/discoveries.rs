//! Census observations are available before consent and before a projection
//! exists. Unknown estimates must survive HTTP as null, not zero or omission.
//! How many of a census's conversations the daemon already holds is counted
//! against its mirror at each answer, never at the walk.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use rosetta_protocol::{DiscoveriesResponse, DiscoveryRow};
use rosetta_server::{AppState, ConsentGate, Hub, HubConfig, router};
use tower::ServiceExt;

mod stores_support;

#[tokio::test]
async fn session_estimates_are_public_before_consent_without_a_projection() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("not-created.sqlite");
    let gate = Arc::new(ConsentGate::new());
    let rows: Vec<_> = [
        ("claude-code", true, Some(12)),
        ("pi", false, Some(0)),
        ("hermes", true, None),
    ]
    .into_iter()
    .map(|(kind, installed, sessions)| DiscoveryRow {
        kind: kind.into(),
        data_root: format!("~/.{kind}"),
        installed,
        files: if installed { 20 } else { 0 },
        sessions,
        conversations: None,
        held: None,
        bytes: 0,
        newest_modified_ms: 0,
        enabled: false,
    })
    .collect();
    gate.publish(rows.clone());
    let _consent = gate.arm();
    let app = router(
        AppState::new(Arc::new(Hub::new(HubConfig::default(), 1)), db.clone()).with_consent(gate),
    );
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/discoveries")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(wire["discoveries"][0]["sessions"], 12);
    assert_eq!(wire["discoveries"][1]["sessions"], 0);
    assert_eq!(
        wire["discoveries"][2].get("sessions"),
        Some(&serde_json::Value::Null)
    );
    let response: DiscoveriesResponse = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(response.discoveries, rows);
    assert!(!db.exists());
    // No conversation was named: both counts are null on the wire, not zero.
    for key in ["conversations", "held"] {
        assert_eq!(
            wire["discoveries"][0].get(key),
            Some(&serde_json::Value::Null),
            "{key}"
        );
    }
}

fn census(kind: &str, conversations: Option<u64>) -> DiscoveryRow {
    DiscoveryRow {
        kind: kind.into(),
        data_root: format!("~/.{kind}"),
        installed: true,
        files: 20,
        sessions: conversations,
        conversations,
        held: None,
        bytes: 0,
        newest_modified_ms: 0,
        enabled: false,
    }
}

async fn roll_call(app: &axum::Router) -> serde_json::Value {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/discoveries")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn held_counts_the_named_conversations_the_mirror_holds_when_the_route_answers() {
    let store = stores_support::db(&["a1", "a2"], Vec::new());
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    let gate = Arc::new(ConsentGate::new());
    let ids = |ids: &[&str]| Some(ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>());
    gate.publish_named(vec![
        // Three conversations named; the daemon holds two of them, once read.
        (census("claude-code", Some(3)), ids(&["a1", "a2", "a3"])),
        // None named: nothing to hold.
        (census("pi", Some(0)), ids(&[])),
        // The names could not say: no count, and none of what is held.
        (census("hermes", None), None),
    ]);
    let app = router(AppState::new(hub.clone(), store.path.clone()).with_consent(gate));

    // Before the mirror has read the store, nothing is held: a count, zero.
    let before = roll_call(&app).await;
    assert_eq!(before["discoveries"][0]["conversations"], 3);
    assert_eq!(before["discoveries"][0]["held"], 0);

    // The same published census, asked again once the sessions are listed.
    hub.warm(store.store.conn()).unwrap();
    let after = roll_call(&app).await;
    let rows = after["discoveries"].as_array().unwrap();
    assert_eq!(rows[0]["conversations"], 3);
    assert_eq!(rows[0]["held"], 2);
    assert_eq!(rows[1]["conversations"], 0);
    assert_eq!(rows[1]["held"], 0);
    for key in ["conversations", "held"] {
        assert_eq!(rows[2].get(key), Some(&serde_json::Value::Null), "{key}");
    }
}
