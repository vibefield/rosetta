//! `GET /api/spend` over a real file-backed projection: which root sessions an
//! ask reaches, what stays out of an answer that was not asked for it, and the
//! bounds an ask must keep. That the parts add up is proven at the read
//! (`rosetta-store`, `tests/spend.rs`).

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

use rosetta_core::IngestOp;
use rosetta_core::rows::{
    MessageKind, MessageRow, RuntimeRow, SessionRole, SessionRow, SessionUsageRow, StreamState,
    TokenSnapshot,
};
use rosetta_protocol::{ApiError, ErrorCode, SpendResponse};
use rosetta_server::{AppState, Hub, HubConfig, router};
use rosetta_store::{Batch, Store};
use tempfile::TempDir;

const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;
/// The window's end, on a whole hour: a day of spend before it.
const T: i64 = 496_000 * HOUR;
const HAIKU: &str = "claude-haiku-4-5";

fn session(id: &str, parent: Option<&str>) -> IngestOp {
    IngestOp::SessionMeta(SessionRow {
        id: id.into(),
        native_session_id: format!("native-{id}"),
        runtime_id: "rt1".into(),
        project_id: None,
        cwd: None,
        parent_session_id: parent.map(Into::into),
        delegation: None,
        root_session_id: parent.unwrap_or(id).into(),
        role: if parent.is_some() {
            SessionRole::Subagent
        } else {
            SessionRole::Main
        },
        title: parent.map(|_| "Explore".into()),
        summary: None,
        started_at: T - 72 * HOUR,
        updated_at: T - 72 * HOUR,
        activity: None,
        stream_state: StreamState::Streaming,
    })
}

fn row(session: &str, ordinal: i64, kind: MessageKind, at: i64) -> MessageRow {
    MessageRow {
        timeline_id: format!("{session}-{ordinal}"),
        session_id: session.into(),
        ordinal,
        kind,
        subtype: None,
        uuid: None,
        parent_uuid: None,
        ts: Some(at),
        model: None,
        effort: None,
        content: Some(format!("row {ordinal}")),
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

fn input(tokens: i64) -> TokenSnapshot {
    TokenSnapshot {
        input: Some(tokens),
        output: Some(0),
        ..TokenSnapshot::default()
    }
}

/// A turn of one prompt and one reply that used `tokens` of input: a dollar
/// for a million.
fn turn(session: &str, ordinal: i64, from: i64, to: i64, tokens: i64) -> Vec<IngestOp> {
    let mut ops = IngestOp::project_message(row(session, ordinal, MessageKind::User, from));
    ops.extend(IngestOp::project_message(MessageRow {
        model: Some(HAIKU.into()),
        usage: Some(input(tokens)),
        ..row(session, ordinal + 1, MessageKind::Agent, to)
    }));
    ops
}

struct Harness {
    _dir: TempDir,
    app: Router,
}

/// s1: a turn in the window and one long before it, and a subagent's turn in
/// the window. s2: a turn in the window, the newest. late: no message in the
/// window, but usage its agent recorded there. old: nothing in the window.
fn harness() -> Harness {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("projection.sqlite");
    let mut store = Store::open(&db).unwrap();
    let mut ops = vec![
        IngestOp::Runtime(RuntimeRow {
            id: "rt1".into(),
            kind: "claude-code".into(),
            data_root: "~/.claude".into(),
            enabled: true,
            account: None,
            config: None,
            skills: None,
            versions_seen: None,
            discovered_at: 1_000,
            label: None,
            provenance: Default::default(),
        }),
        session("s1", None),
        session("c1", Some("s1")),
        session("s2", None),
        session("late", None),
        session("old", None),
        IngestOp::SessionUsage(SessionUsageRow {
            session_id: "late".into(),
            key: "total".into(),
            ts: T - 3 * HOUR,
            model: Some(HAIKU.into()),
            tokens: input(50),
            identity: None,
        }),
    ];
    ops.extend(turn("s1", 0, T - 60 * HOUR, T - 59 * HOUR, 1_000));
    ops.extend(turn("s1", 2, T - 2 * HOUR, T - 2 * HOUR + 10 * MIN, 2_000));
    ops.extend(turn("c1", 0, T - 2 * HOUR + 5 * MIN, T - 100 * MIN, 4_000));
    ops.extend(turn("s2", 0, T - 20 * MIN, T - 10 * MIN, 8_000));
    ops.extend(turn("late", 0, T - 60 * HOUR, T - 59 * HOUR, 7));
    ops.extend(turn("old", 0, T - 60 * HOUR, T - 59 * HOUR, 9));
    store
        .apply(&Batch {
            ops,
            ..Batch::default()
        })
        .unwrap();
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    hub.warm(store.conn()).unwrap();
    Harness {
        _dir: dir,
        app: router(AppState::new(hub, db)),
    }
}

impl Harness {
    async fn get(&self, query: &str) -> (StatusCode, Value) {
        let uri = format!("/api/spend?{query}");
        let response = self
            .app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn spend(&self, query: &str) -> SpendResponse {
        let (status, body) = self.get(query).await;
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        serde_json::from_value(body).unwrap()
    }
}

fn day() -> String {
    format!("since_ms={}&until_ms={T}", T - 24 * HOUR)
}

fn ids(answer: &SpendResponse) -> Vec<&str> {
    answer.sessions.iter().map(|s| s.id.as_str()).collect()
}

#[tokio::test]
async fn every_root_session_with_anything_in_the_window_answers() {
    let h = harness();
    let answer = h.spend(&day()).await;
    // The newest activity first. `late` had none in the window, and spent.
    assert_eq!(ids(&answer), ["s2", "s1", "late"]);
    assert!(!answer.truncated);
    assert_eq!(answer.step_ms, None);
    assert_eq!(answer.prices.name, rosetta_pricing::pricing_version());

    let s1 = &answer.sessions[1];
    assert_eq!(s1.runtime, "claude-code");
    // Its subagent's spend is its own.
    assert_eq!(s1.window.tokens.input, 6_000);
    assert_eq!(s1.window.cost_micro_usd, Some(6_000));
    assert_eq!(s1.total.tokens.input, 7_000);
    assert_eq!(s1.first_ms, Some(T - 60 * HOUR));
    assert_eq!(s1.last_ms, Some(T - 100 * MIN));
    assert_eq!(answer.sessions[2].window.tokens.input, 50);
    assert_eq!(answer.sessions[2].total.tokens.input, 57);
}

#[tokio::test]
async fn named_sessions_answer_whatever_the_window_holds() {
    let h = harness();
    let answer = h
        .spend(&format!("{}&sessions=old,s2,c1,nobody", day()))
        .await;
    // A subagent is part of its root, and nobody is nobody.
    assert_eq!(ids(&answer), ["s2", "old"]);
    let old = &answer.sessions[1];
    assert_eq!(old.window.cost_micro_usd, Some(0));
    assert_eq!(old.total.tokens.input, 9);
    assert!(old.models.is_empty());
    assert!(!answer.truncated);
}

#[tokio::test]
async fn what_was_not_asked_is_left_out() {
    let h = harness();
    let (_, plain) = h.get(&format!("{}&sessions=s1", day())).await;
    assert!(plain.get("step_ms").is_none());
    let plain = &plain["sessions"][0];
    for key in ["members", "steps", "worked_ms"] {
        assert!(plain.get(key).is_none(), "{key}: {plain}");
    }
    assert!(plain["window"].get("by_kind").is_none());

    let everything = format!(
        "{}&sessions=s1&step_ms={HOUR}&split=kind&members=true&worked=true",
        day()
    );
    let answer = h.spend(&everything).await;
    assert_eq!(answer.step_ms, Some(HOUR));
    let s1 = &answer.sessions[0];
    assert_eq!(s1.window.by_kind.unwrap().input.cost_micro_usd, Some(6_000));
    // Two turns, five of their minutes side by side.
    assert_eq!(s1.worked_ms, Some(20 * MIN));
    let steps = s1.steps.as_ref().unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!((steps[0].at_ms, steps[0].tokens), (T - 2 * HOUR, 6_000));
    let members = s1.members.as_ref().unwrap();
    assert_eq!(members.len(), 2);
    assert!(members[0].root && !members[1].root);
    assert_eq!(members[1].id.as_deref(), Some("c1"));
    assert_eq!(members[1].kind.as_deref(), Some("Explore"));
    assert_eq!(members[1].worked_ms, Some(15 * MIN));
    assert_eq!(members[1].steps.as_ref().unwrap()[0].tokens, 4_000);
}

#[tokio::test]
async fn without_an_end_the_window_ends_now() {
    let h = harness();
    let answer = h.spend("since_ms=0").await;
    assert_eq!(answer.until_ms, answer.as_of_ms);
    assert_eq!(answer.sessions.len(), 4);
    for session in &answer.sessions {
        assert_eq!(session.window, session.total);
    }
}

#[tokio::test]
async fn an_ask_keeps_its_bounds() {
    let h = harness();
    let many = (0..257).map(|at| format!("s{at}")).collect::<Vec<_>>();
    for query in [
        String::new(),
        format!("until_ms={T}"),
        format!("since_ms={T}&until_ms={T}"),
        format!("{}&step_ms=0", day()),
        format!("{}&step_ms=999", day()),
        // A day holds 86,400 seconds.
        format!("{}&step_ms=1000", day()),
        format!("since_ms={}&until_ms={}&step_ms=1000", i64::MIN, i64::MAX),
        format!("{}&split=model", day()),
        format!("{}&sessions={}", day(), many.join(",")),
    ] {
        let (status, body) = h.get(&query).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        let error: ApiError = serde_json::from_value(body["error"].clone()).unwrap();
        assert_eq!(error.code, ErrorCode::BadRequest, "{query}");
    }
    // The finest steps a day can be asked in.
    let finest = h.spend(&format!("{}&step_ms=8640", day())).await;
    assert_eq!(finest.sessions.len(), 3);
}
