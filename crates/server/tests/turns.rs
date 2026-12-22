//! A session read by turns over HTTP: a page of the newest turns in one
//! request, older pages bound to the session's watermark, the outline, one
//! turn's rows (or one run's range inside it), the honest answers at the
//! edges (a missing session or turn, a bad limit, a session still behind the
//! admission barrier), and the grant that opens these routes for its own
//! session and never for another.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use tempfile::TempDir;
use tower::ServiceExt;

use rosetta_core::rows::{ProjectRow, RuntimeRow, SessionRole, SessionRow, StreamState};
use rosetta_core::timeline::{
    CanonicalText, CorrelationDerivation, GroupDerivation, GroupKind, Notice, Provenance,
    StatusBasis, TimelineBody, TimelineEntry, TimelineGroup, ToolAction, ToolInteraction,
    ToolStatus, ToolStatusFact, TurnEndOutcome,
};
use rosetta_core::{IngestOp, TokenSnapshot};
use rosetta_protocol::{TimelineCursor, TimelinePage, TurnOutline, TurnPage, TurnState};
use rosetta_server::grant::{self, GrantClaims};
use rosetta_server::{AppState, AuthPolicy, Hub, HubConfig, ProjectionReader, router};
use rosetta_store::{Batch, CheckpointUpdate, Store};

const TOKEN: &str = "rosetta-test-bearer-0123456789abcdef";
const KEY: [u8; 32] = *b"grant key: thirty-two bytes long";

fn inline(text: &str) -> CanonicalText {
    CanonicalText::inline(text).unwrap()
}

/// One session's rows, each at the next ordinal, keyed `<prefix><ordinal>`.
struct Rows {
    session: &'static str,
    prefix: &'static str,
    rows: Vec<TimelineEntry>,
}

impl Rows {
    fn new(session: &'static str, prefix: &'static str) -> Self {
        Self {
            session,
            prefix,
            rows: Vec::new(),
        }
    }

    fn push(&mut self, kind: GroupKind, body: TimelineBody) -> i64 {
        let ordinal = i64::try_from(self.rows.len()).unwrap();
        self.rows.push(TimelineEntry {
            timeline_id: format!("{}{ordinal}", self.prefix),
            session_id: self.session.into(),
            ordinal,
            group: TimelineGroup {
                id: format!("{}-g{ordinal}", self.prefix),
                kind,
                derivation: GroupDerivation::Native,
            },
            response: None,
            block_index: None,
            native_id: None,
            parent_native_id: None,
            at: Some(1_000 + 10 * ordinal),
            model: None,
            effort: None,
            body,
            parent_tool_native_id: None,
            usage: TokenSnapshot::default(),
            cost: None,
            provenance: Provenance {
                agent_version: None,
                src_cursor: None,
                src_offset: None,
            },
        });
        ordinal
    }

    fn prompt(&mut self, text: &str) -> i64 {
        self.push(
            GroupKind::HumanTurn,
            TimelineBody::User {
                text: Some(inline(text)),
                attachments: vec![],
            },
        )
    }

    fn reply(&mut self, text: &str) -> i64 {
        self.push(
            GroupKind::AgentCycle,
            TimelineBody::Agent {
                text: Some(inline(text)),
                attachments: vec![],
                citations: vec![],
            },
        )
    }

    fn shell(&mut self) -> i64 {
        let ordinal = self.rows.len();
        let mut tool = ToolInteraction::unknown(
            format!("{}-call-{ordinal}", self.prefix),
            CorrelationDerivation::NativeId,
            "tool",
        );
        tool.action = ToolAction::Shell {
            command: inline("cargo test"),
            source_truncated: false,
            cwd: None,
            timeout_ms: None,
            background: false,
            outcome: None,
        };
        tool.status = ToolStatusFact {
            value: ToolStatus::Succeeded,
            basis: StatusBasis::NativeTerminalRecord,
        };
        self.push(
            GroupKind::AgentCycle,
            TimelineBody::ToolUse {
                tool: Box::new(tool),
            },
        )
    }

    fn end(&mut self, outcome: TurnEndOutcome, reason: Option<&str>) -> i64 {
        self.push(
            GroupKind::SystemCycle,
            TimelineBody::Notice {
                notice: Notice::TurnEnded {
                    outcome,
                    reason: reason.map(Into::into),
                },
            },
        )
    }

    fn key(&self, ordinal: i64) -> String {
        format!("{}{ordinal}", self.prefix)
    }

    fn ops(&self) -> impl Iterator<Item = IngestOp> + '_ {
        self.rows
            .iter()
            .map(|row| IngestOp::Message(Box::new(row.clone())))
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
        title: None,
        summary: None,
        started_at: 1,
        updated_at: 1,
        activity: None,
        stream_state: state,
    }
}

fn base_ops() -> Vec<IngestOp> {
    vec![
        IngestOp::Runtime(RuntimeRow {
            id: "rt1".into(),
            kind: "test".into(),
            data_root: "/tmp/test".into(),
            enabled: true,
            account: None,
            config: None,
            skills: None,
            versions_seen: None,
            discovered_at: 1,
            label: None,
            provenance: Default::default(),
        }),
        IngestOp::Project(ProjectRow {
            id: "p1".into(),
            name: "app".into(),
            root_paths: vec!["/w/app".into()],
            git_repo: None,
        }),
    ]
}

fn checkpoint(path: &str, session: &str) -> CheckpointUpdate {
    CheckpointUpdate {
        runtime_id: "rt1".into(),
        stream: "transcript".into(),
        path: path.into(),
        session_id: Some(session.into()),
        expected: None,
        next: "blob-v0".into(),
        updated_at: Some(1),
    }
}

/// s1: sixty turns, each a prompt, a tool call and a reply, every one ended.
fn long_session() -> Rows {
    let mut rows = Rows::new("s1", "a");
    for turn in 0..60 {
        rows.prompt(&format!("question {turn}"));
        rows.shell();
        rows.reply(&format!("answer {turn}"));
        rows.end(TurnEndOutcome::Finished, None);
    }
    rows
}

/// The four turns of s2, one in each state: finished, cut off (a later turn
/// has an end), failed with its reason, and open (the newest, with no end).
struct Short {
    rows: Rows,
    finished: i64,
    cut_off: i64,
    failed: (i64, i64),
    open: i64,
}

fn short_session() -> Short {
    let mut rows = Rows::new("s2", "b");
    let finished = rows.prompt("one");
    rows.reply("first answer");
    rows.end(TurnEndOutcome::Finished, None);
    let cut_off = rows.prompt("two");
    rows.reply("second answer");
    let failed_first = rows.prompt("three");
    rows.shell();
    rows.shell();
    rows.reply("third answer");
    let failed_last = rows.end(TurnEndOutcome::Failed, Some("the provider refused"));
    let open = rows.prompt("four");
    rows.reply("fourth answer");
    Short {
        rows,
        finished,
        cut_off,
        failed: (failed_first, failed_last),
        open,
    }
}

struct Fixture {
    _dir: TempDir,
    store: Store,
    app: Router,
    short: Short,
}

/// A published projection on disk holding s1 and s2, served with a bearer
/// and a grant key.
fn fixture() -> Fixture {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("projection.sqlite");
    let mut store = Store::open(&db).unwrap();
    let long = long_session();
    let short = short_session();
    let mut ops = base_ops();
    ops.push(IngestOp::SessionMeta(session("s1", StreamState::Indexed)));
    ops.push(IngestOp::SessionMeta(session("s2", StreamState::Indexed)));
    store
        .apply(&Batch {
            ops,
            checkpoints: vec![
                checkpoint("p/s1.jsonl", "s1"),
                checkpoint("p/s2.jsonl", "s2"),
            ],
            source: None,
        })
        .unwrap();
    store
        .apply(&Batch {
            ops: long.ops().chain(short.rows.ops()).collect(),
            ..Batch::default()
        })
        .unwrap();
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    hub.warm(store.conn()).unwrap();
    let app = router(AppState::new(hub, db).with_auth(Arc::new(policy())));
    Fixture {
        _dir: dir,
        store,
        app,
        short,
    }
}

fn policy() -> AuthPolicy {
    AuthPolicy::new(Some(TOKEN), Some(KEY.to_vec()), &[]).unwrap()
}

fn bearer() -> String {
    format!("Bearer {TOKEN}")
}

fn grant_for(session: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    format!(
        "Rosetta-Grant {}",
        grant::mint(&KEY, &GrantClaims::read(session, "reader/w1", now + 60_000))
    )
}

struct Reply {
    status: StatusCode,
    version: Option<String>,
    reason: Option<String>,
    body: serde_json::Value,
}

async fn get_as(app: &Router, uri: &str, authorization: &str) -> Reply {
    let response = app
        .clone()
        .oneshot(
            Request::get(uri)
                .header("authorization", authorization)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .map(|value| value.to_str().unwrap().to_owned())
    };
    let version = header("x-rosetta-protocol-version");
    let reason = header("x-rosetta-auth");
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    // A refusal's body is a line of text, every other answer JSON.
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| serde_json::Value::String(String::from_utf8_lossy(&bytes).into()));
    Reply {
        status,
        version,
        reason,
        body,
    }
}

async fn get(app: &Router, uri: &str) -> Reply {
    get_as(app, uri, &bearer()).await
}

async fn page(app: &Router, uri: &str) -> TurnPage {
    let reply = get(app, uri).await;
    assert_eq!(reply.status, StatusCode::OK, "{uri}: {}", reply.body);
    serde_json::from_value(reply.body).unwrap()
}

async fn rows_page(app: &Router, uri: &str) -> TimelinePage {
    let reply = get(app, uri).await;
    assert_eq!(reply.status, StatusCode::OK, "{uri}: {}", reply.body);
    serde_json::from_value(reply.body).unwrap()
}

fn ordinals(page: &TimelinePage) -> Vec<i64> {
    page.entries.iter().map(|entry| entry.ordinal).collect()
}

fn prompt_keys(page: &TurnPage) -> Vec<String> {
    page.turns.iter().map(|turn| turn.key.clone()).collect()
}

/// The keys s1's turns `from..to` have (each turn is four rows).
fn s1_keys(turns: std::ops::Range<i64>) -> Vec<String> {
    turns.map(|turn| format!("a{}", turn * 4)).collect()
}

fn encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// Moves s1's watermark: a second source of the session joins its cursors.
fn move_s1_watermark(store: &mut Store) {
    store
        .apply(&Batch {
            ops: vec![],
            checkpoints: vec![checkpoint("p/s1-more.jsonl", "s1")],
            source: None,
        })
        .unwrap();
}

#[tokio::test]
async fn a_long_session_opens_on_its_newest_twenty_turns_in_one_request() {
    let f = fixture();
    let first = page(&f.app, "/api/sessions/s1/turns").await;
    assert_eq!(first.session_id, "s1");
    assert_eq!(prompt_keys(&first), s1_keys(40..60));
    assert!(first.more_before);
    assert!(!first.withheld);
    assert!(!first.watermark.is_empty());
    let newest = first.turns.last().unwrap();
    assert_eq!(newest.tools, 1);
    assert_eq!(newest.outcome.state, TurnState::Finished);
}

#[tokio::test]
async fn older_pages_follow_the_first_turns_ordinal_at_the_same_watermark() {
    let f = fixture();
    let first = page(&f.app, "/api/sessions/s1/turns").await;
    let uri = |before: i64, watermark: &str| {
        format!(
            "/api/sessions/s1/turns?before={before}&watermark={}",
            encode(watermark)
        )
    };
    let second = page(&f.app, &uri(first.turns[0].first_ordinal, &first.watermark)).await;
    assert_eq!(prompt_keys(&second), s1_keys(20..40));
    assert!(second.more_before);
    assert_eq!(second.watermark, first.watermark);
    let third = page(
        &f.app,
        &uri(second.turns[0].first_ordinal, &first.watermark),
    )
    .await;
    assert_eq!(prompt_keys(&third), s1_keys(0..20));
    assert!(!third.more_before);
    // `since` bounds the page from below, and a limit of its own sizes it.
    let since = page(&f.app, "/api/sessions/s1/turns?since=228&limit=5").await;
    assert_eq!(prompt_keys(&since), s1_keys(57..60));
    assert!(!since.more_before);
}

#[tokio::test]
async fn a_watermark_that_moved_answers_cursor_expired_never_a_rebase() {
    let mut f = fixture();
    let first = page(&f.app, "/api/sessions/s1/turns").await;
    move_s1_watermark(&mut f.store);
    let uri = format!(
        "/api/sessions/s1/turns?before={}&watermark={}",
        first.turns[0].first_ordinal,
        encode(&first.watermark)
    );
    let reply = get(&f.app, &uri).await;
    assert_eq!(reply.status, StatusCode::GONE);
    assert_eq!(reply.body["error"]["code"], "cursor_expired");
    // The head, asked again, binds the new watermark.
    let head = page(&f.app, "/api/sessions/s1/turns").await;
    assert_ne!(head.watermark, first.watermark);
}

#[tokio::test]
async fn a_missing_session_or_turn_is_not_found_with_its_code_in_the_body() {
    let f = fixture();
    for uri in [
        "/api/sessions/nobody/turns",
        "/api/sessions/nobody/turns/outline",
        "/api/sessions/nobody/turns/a0/rows",
        // A key that names no turn: unknown, another session's, and a row
        // that opens no turn.
        "/api/sessions/s1/turns/unknown/rows",
        "/api/sessions/s1/turns/b0/rows",
        "/api/sessions/s1/turns/a1/rows",
    ] {
        let reply = get(&f.app, uri).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(reply.body["error"]["code"], "not_found", "{uri}");
    }
}

#[tokio::test]
async fn a_limit_outside_its_bounds_is_a_bad_request() {
    let f = fixture();
    for uri in [
        "/api/sessions/s1/turns?limit=0",
        "/api/sessions/s1/turns?limit=101",
        "/api/sessions/s1/turns/a0/rows?limit=0",
        "/api/sessions/s1/turns/a0/rows?limit=1001",
    ] {
        let reply = get(&f.app, uri).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(reply.body["error"]["code"], "bad_request", "{uri}");
    }
    let most = page(&f.app, "/api/sessions/s1/turns?limit=100").await;
    assert_eq!(most.turns.len(), 60);
    assert!(!most.more_before);
    let one = page(&f.app, "/api/sessions/s1/turns?limit=1").await;
    assert_eq!(prompt_keys(&one), s1_keys(59..60));
    let rows = rows_page(&f.app, "/api/sessions/s1/turns/a0/rows?limit=1000").await;
    assert_eq!(ordinals(&rows), vec![0, 1, 2, 3]);
}

#[tokio::test]
async fn the_outline_marks_every_turn_with_its_key_state_and_preview() {
    let f = fixture();
    let reply = get(&f.app, "/api/sessions/s2/turns/outline").await;
    assert_eq!(reply.status, StatusCode::OK);
    let outline: TurnOutline = serde_json::from_value(reply.body).unwrap();
    assert_eq!(outline.session_id, "s2");
    assert!(!outline.withheld);
    let short = &f.short;
    let marks: Vec<(String, TurnState, Option<String>)> = outline
        .turns
        .iter()
        .map(|mark| (mark.key.clone(), mark.state, mark.preview.clone()))
        .collect();
    assert_eq!(
        marks,
        vec![
            (
                short.rows.key(short.finished),
                TurnState::Finished,
                Some("one".into())
            ),
            (
                short.rows.key(short.cut_off),
                TurnState::CutOff,
                Some("two".into())
            ),
            (
                short.rows.key(short.failed.0),
                TurnState::Failed,
                Some("three".into())
            ),
            (
                short.rows.key(short.open),
                TurnState::Open,
                Some("four".into())
            ),
        ]
    );
    // The page carries the same states, and the failed turn its reason.
    let turns = page(&f.app, "/api/sessions/s2/turns").await;
    let failed = &turns.turns[2];
    assert_eq!(failed.outcome.state, TurnState::Failed);
    assert_eq!(
        failed.outcome.reason.as_deref(),
        Some("the provider refused")
    );
    assert_eq!(turns.watermark, outline.watermark);
}

#[tokio::test]
async fn a_turns_rows_are_bounded_to_the_turn_and_narrowed_to_one_run() {
    let f = fixture();
    let (first, last) = f.short.failed;
    let key = f.short.rows.key(first);
    let base = format!("/api/sessions/s2/turns/{key}/rows");
    // The whole turn, oldest first, with nothing older to read.
    let whole = rows_page(&f.app, &base).await;
    assert_eq!(ordinals(&whole), (first..=last).collect::<Vec<_>>());
    assert_eq!(whole.cursor, None);
    // One run's range: the two tool calls alone.
    let run = rows_page(
        &f.app,
        &format!("{base}?first={}&last={}", first + 1, first + 2),
    )
    .await;
    assert_eq!(ordinals(&run), vec![first + 1, first + 2]);
    // A range past the turn's own is clamped to it.
    let wide = rows_page(&f.app, &format!("{base}?first=0&last=1000")).await;
    assert_eq!(ordinals(&wide), ordinals(&whole));
    // A range the clamp leaves empty answers no row.
    let none = rows_page(&f.app, &format!("{base}?first={}&last={}", last, first)).await;
    assert!(none.entries.is_empty());
    assert_eq!(none.cursor, None);
    assert_eq!(none.watermark, whole.watermark);
}

#[tokio::test]
async fn a_turns_rows_page_older_by_cursor_and_the_cursor_expires_when_the_watermark_moves() {
    let mut f = fixture();
    // s1's last turn: rows 236 to 239.
    let base = "/api/sessions/s1/turns/a236/rows";
    let newest = rows_page(&f.app, &format!("{base}?limit=3")).await;
    assert_eq!(ordinals(&newest), vec![237, 238, 239]);
    let cursor = newest.cursor.clone().expect("an older row remains");
    let decoded = TimelineCursor::decode(&cursor).unwrap();
    assert_eq!(decoded.session_id, "s1");
    assert_eq!(decoded.watermark, newest.watermark);
    let older = rows_page(
        &f.app,
        &format!("{base}?limit=3&cursor={}", encode(&cursor)),
    )
    .await;
    assert_eq!(ordinals(&older), vec![236]);
    assert_eq!(older.cursor, None);
    // A full page whose oldest row is the turn's first leaves nothing older.
    let exact = rows_page(&f.app, &format!("{base}?limit=4")).await;
    assert_eq!(ordinals(&exact), vec![236, 237, 238, 239]);
    assert_eq!(exact.cursor, None);
    // Another session's cursor, and any cursor once the watermark moved.
    let s2 = rows_page(&f.app, "/api/sessions/s2/turns/b0/rows?limit=1").await;
    let foreign = s2.cursor.expect("an older row of s2 remains");
    let reply = get(&f.app, &format!("{base}?cursor={}", encode(&foreign))).await;
    assert_eq!(reply.status, StatusCode::GONE);
    assert_eq!(reply.body["error"]["code"], "cursor_expired");
    move_s1_watermark(&mut f.store);
    let reply = get(
        &f.app,
        &format!("{base}?limit=3&cursor={}", encode(&cursor)),
    )
    .await;
    assert_eq!(reply.status, StatusCode::GONE);
    assert_eq!(reply.body["error"]["code"], "cursor_expired");
}

#[tokio::test]
async fn a_grant_opens_its_own_sessions_turns_and_never_another_sessions() {
    let f = fixture();
    let routes = |session: &str, key: &str| {
        [
            format!("/api/sessions/{session}/turns"),
            format!("/api/sessions/{session}/turns/outline"),
            format!("/api/sessions/{session}/turns/{key}/rows"),
        ]
    };
    let own = grant_for("s1");
    for uri in routes("s1", "a0") {
        let reply = get_as(&f.app, &uri, &own).await;
        assert_eq!(reply.status, StatusCode::OK, "{uri}: {}", reply.body);
    }
    // Past the credential check, an unknown key is the handler's own 404.
    let reply = get_as(&f.app, "/api/sessions/s1/turns/unknown/rows", &own).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.body["error"]["code"], "not_found");
    // The same grant is refused every turn route of s2.
    for uri in routes("s2", "b0") {
        let reply = get_as(&f.app, &uri, &own).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{uri}");
        assert_eq!(reply.reason.as_deref(), Some("wrong-session"), "{uri}");
    }
    // The bearer opens all six.
    for uri in routes("s1", "a0").into_iter().chain(routes("s2", "b0")) {
        let reply = get(&f.app, &uri).await;
        assert_eq!(reply.status, StatusCode::OK, "{uri}: {}", reply.body);
    }
}

#[tokio::test]
async fn every_answer_carries_the_protocol_version_and_parses_as_its_shape() {
    let f = fixture();
    let page = get(&f.app, "/api/sessions/s2/turns").await;
    let outline = get(&f.app, "/api/sessions/s2/turns/outline").await;
    let rows = get(&f.app, "/api/sessions/s2/turns/b0/rows").await;
    let missing = get(&f.app, "/api/sessions/nobody/turns").await;
    let version = rosetta_protocol::PROTOCOL_VERSION.to_string();
    for reply in [&page, &outline, &rows, &missing] {
        assert_eq!(reply.version.as_deref(), Some(version.as_str()));
    }
    serde_json::from_value::<TurnPage>(page.body).unwrap();
    serde_json::from_value::<TurnOutline>(outline.body).unwrap();
    serde_json::from_value::<TimelinePage>(rows.body).unwrap();
}

/// A fresh build's RAM generation, not yet published: `held` is still
/// Pending behind the admission barrier, `open` is admitted.
struct Unpublished {
    _dir: TempDir,
    _store: Store,
    app: Router,
}

fn unpublished(name: &str) -> Unpublished {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("projection.sqlite");
    let uri = format!(
        "file:rosetta-turns-{name}-{}?mode=memory&cache=shared",
        std::process::id()
    );
    let mut store = Store::open_shared_in_memory_for_rebuild_with_assets(&uri, &db).unwrap();
    let mut held = Rows::new("held", "h");
    held.prompt("held prompt");
    held.reply("held reply");
    let mut open = Rows::new("open", "o");
    open.prompt("open prompt");
    open.reply("open reply");
    let mut ops = base_ops();
    ops.push(IngestOp::SessionMeta(session("held", StreamState::Pending)));
    ops.push(IngestOp::SessionMeta(session("open", StreamState::Indexed)));
    store
        .apply(&Batch {
            ops,
            checkpoints: vec![
                checkpoint("p/held.jsonl", "held"),
                checkpoint("p/open.jsonl", "open"),
            ],
            source: None,
        })
        .unwrap();
    store
        .apply(&Batch {
            ops: held.ops().chain(open.ops()).collect(),
            ..Batch::default()
        })
        .unwrap();
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    hub.set_hide_pending(true);
    hub.warm(store.conn()).unwrap();
    let projection = Arc::new(ProjectionReader::shared_memory(&uri).unwrap());
    let app = router(
        AppState::new(hub, db)
            .with_projection(projection)
            .with_auth(Arc::new(policy())),
    );
    Unpublished {
        _dir: dir,
        _store: store,
        app,
    }
}

#[tokio::test]
async fn a_session_behind_the_admission_barrier_is_withheld_on_every_route() {
    let b = unpublished("withheld");
    let held = page(&b.app, "/api/sessions/held/turns").await;
    assert!(held.withheld);
    assert!(held.turns.is_empty());
    assert!(!held.more_before);
    assert!(!held.watermark.is_empty());
    let reply = get(&b.app, "/api/sessions/held/turns/outline").await;
    assert_eq!(reply.status, StatusCode::OK);
    let outline: TurnOutline = serde_json::from_value(reply.body).unwrap();
    assert!(outline.withheld);
    assert!(outline.turns.is_empty());
    let rows = rows_page(&b.app, "/api/sessions/held/turns/h0/rows").await;
    assert!(rows.entries.is_empty());
    assert_eq!(rows.cursor, None);
    // An admitted session of the same build answers its turns.
    let open = page(&b.app, "/api/sessions/open/turns").await;
    assert!(!open.withheld);
    assert_eq!(prompt_keys(&open), vec!["o0".to_owned()]);
}
