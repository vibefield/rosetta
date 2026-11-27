//! The turns view's tests: a recording sink, a store written live and a hub
//! fed from its commits, and a real socket through the router.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use tokio_tungstenite::tungstenite::Message;

use rosetta_core::rows::{
    MessageKind, MessageRow, ProjectRow, RuntimeRow, SessionRole, SessionRow, StreamState,
};
use rosetta_core::timeline::{Notice, Provenance, TurnEndOutcome};
use rosetta_core::{
    CanonicalText, CorrelationDerivation, EvidenceOrder, GroupDerivation, GroupKind, IngestOp,
    SourceIdentity, StatusBasis, TimelineBody, TimelineEntry, TimelineGroup, TokenSnapshot,
    ToolAction, ToolInteraction, ToolStatus, ToolStatusFact, ToolUpdatePatch,
};
use rosetta_protocol::{ErrorCode, ServerFrame, Stamp, TurnState};
use rosetta_store::{Batch, CheckpointUpdate, SourceMode, SourceWrite, Store, queries};

use super::{clamp_limit, run_turns_stream};
use crate::http::{AppState, ProjectionReader, router};
use crate::hub::{Hub, HubConfig};
use crate::ws::{FrameSink, run_session_stream};

#[derive(Clone, Default)]
struct RecordingSink {
    frames: Arc<Mutex<Vec<ServerFrame>>>,
}

impl FrameSink for RecordingSink {
    async fn send(&mut self, frame: ServerFrame) -> Result<(), ()> {
        self.frames.lock().unwrap().push(frame);
        Ok(())
    }

    async fn ping(&mut self) -> Result<(), ()> {
        Ok(())
    }
}

async fn wait_for_frames(frames: &Arc<Mutex<Vec<ServerFrame>>>, count: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if frames.lock().unwrap().len() >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("frames arrived in time");
}

struct Harness {
    _dir: tempfile::TempDir,
    _store: Store,
    state: AppState,
}

fn message(timeline_id: &str, kind: MessageKind, cursor: i64) -> MessageRow {
    MessageRow {
        timeline_id: timeline_id.into(),
        session_id: "s1".into(),
        ordinal: 0,
        kind,
        subtype: None,
        uuid: None,
        parent_uuid: None,
        ts: Some(3_600_000),
        model: None,
        effort: None,
        content: Some(format!("content of {timeline_id}")),
        tool: None,
        attachments: Vec::new(),
        citations: Vec::new(),
        group: None,
        response: None,
        block_index: None,
        branch_tool_id: None,
        usage: None,
        agent_version: None,
        src_cursor: Some(cursor),
        src_offset: None,
    }
}

/// One session, s1, with a prompt and a reply, on a file projection.
fn harness() -> Harness {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("projection.sqlite");
    let mut store = Store::open(&db).unwrap();
    store
        .apply(&Batch {
            ops: vec![
                IngestOp::Runtime(RuntimeRow {
                    id: "rt1".into(),
                    kind: "test".into(),
                    data_root: "/tmp/test".into(),
                    enabled: true,
                    account: None,
                    config: None,
                    skills: None,
                    versions_seen: None,
                    discovered_at: 1_000,
                    label: None,
                    provenance: Default::default(),
                }),
                IngestOp::Project(ProjectRow {
                    id: "p1".into(),
                    name: "app".into(),
                    root_paths: vec!["/w/app".into()],
                    git_repo: None,
                }),
                IngestOp::SessionMeta(SessionRow {
                    id: "s1".into(),
                    native_session_id: "native-s1".into(),
                    runtime_id: "rt1".into(),
                    project_id: Some("p1".into()),
                    cwd: Some("/w/app".into()),
                    parent_session_id: None,
                    delegation: None,
                    root_session_id: "s1".into(),
                    role: SessionRole::Main,
                    title: None,
                    summary: None,
                    started_at: 10_000,
                    updated_at: 10_000,
                    activity: None,
                    stream_state: StreamState::Streaming,
                }),
            ],
            checkpoints: vec![CheckpointUpdate {
                runtime_id: "rt1".into(),
                stream: "transcript".into(),
                path: "p/s1.jsonl".into(),
                session_id: Some("s1".into()),
                expected: None,
                next: "blob-v0".into(),
                updated_at: Some(1),
            }],
            source: None,
        })
        .unwrap();
    let cursor = queries::cursor_state(store.conn(), "rt1", "p/s1.jsonl")
        .unwrap()
        .unwrap()
        .id;
    store
        .apply(&Batch {
            ops: [
                message("m0", MessageKind::User, cursor),
                message("m1", MessageKind::Agent, cursor),
            ]
            .into_iter()
            .flat_map(IngestOp::project_message)
            .collect(),
            checkpoints: vec![],
            source: Some(SourceWrite {
                cursor_id: cursor,
                session_id: "s1".into(),
                generation: 0,
                first_sequence: 0,
                mode: SourceMode::Append,
            }),
        })
        .unwrap();
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    hub.warm(store.conn()).unwrap();
    Harness {
        _dir: dir,
        _store: store,
        state: AppState::new(hub, db),
    }
}

/// The text frames a real socket at `path` receives before it goes quiet.
async fn socket_frames(state: &AppState, path: &str, count: usize) -> Vec<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}{path}"))
        .await
        .unwrap();
    let mut texts = Vec::new();
    while texts.len() < count {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await
            .expect("a frame arrived")
            .expect("the stream is open")
            .unwrap();
        if let Message::Text(text) = message {
            texts.push(text.to_string());
        }
    }
    server.abort();
    texts
}

/// What the session stream sends to a recording sink, serialized as the
/// socket serializes each frame.
async fn recorded_frames(state: &AppState, count: usize) -> Vec<String> {
    let sink = RecordingSink::default();
    let frames = sink.frames.clone();
    let state = state.clone();
    let task = tokio::spawn(async move {
        let mut sink = sink;
        run_session_stream(state, "s1".into(), None, &mut sink).await;
    });
    wait_for_frames(&frames, count).await;
    task.abort();
    let frames = frames.lock().unwrap();
    frames
        .iter()
        .map(|frame| serde_json::to_string(frame).unwrap())
        .collect()
}

#[tokio::test]
async fn a_socket_that_asks_no_view_or_an_unknown_one_sends_todays_frames_byte_for_byte() {
    let h = harness();
    for path in ["/ws/sessions/s1", "/ws/sessions/s1?view=rows"] {
        // The socket first, so the session's ring (and its stamp) exists
        // before the recording reads it: both then stamp the same point.
        let socket = socket_frames(&h.state, path, 2).await;
        let recorded = recorded_frames(&h.state, 2).await;
        assert_eq!(socket, recorded, "{path}");
        assert!(socket[0].contains("\"frame\":\"hello\""), "{path}");
        assert!(
            socket[1].contains("\"frame\":\"timeline_snapshot\""),
            "{path}"
        );
    }
}

/// A session written live: rows go through the store as an agent's
/// appends do, and the hub hears each commit when `absorb` is called.
struct Live {
    _dir: tempfile::TempDir,
    store: Store,
    cursor: i64,
    state: AppState,
}

fn session_row(id: &str, state: StreamState) -> SessionRow {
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
        started_at: 10_000,
        updated_at: 10_000,
        activity: None,
        stream_state: state,
    }
}

fn base_ops(session: &str, state: StreamState) -> Vec<IngestOp> {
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
            discovered_at: 1_000,
            label: None,
            provenance: Default::default(),
        }),
        IngestOp::Project(ProjectRow {
            id: "p1".into(),
            name: "app".into(),
            root_paths: vec!["/w/app".into()],
            git_repo: None,
        }),
        IngestOp::SessionMeta(session_row(session, state)),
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

fn live() -> Live {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("projection.sqlite");
    let mut store = Store::open(&db).unwrap();
    store.observe_effects();
    store
        .apply(&Batch {
            ops: base_ops("s1", StreamState::Streaming),
            checkpoints: vec![checkpoint("p/s1.jsonl", "s1")],
            source: None,
        })
        .unwrap();
    let cursor = queries::cursor_state(store.conn(), "rt1", "p/s1.jsonl")
        .unwrap()
        .unwrap()
        .id;
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    hub.warm(store.conn()).unwrap();
    store.drain_effects();
    Live {
        _dir: dir,
        store,
        cursor,
        state: AppState::new(hub, db),
    }
}

fn inline(text: &str) -> CanonicalText {
    CanonicalText::inline(text).unwrap()
}

fn entry(id: &str, kind: GroupKind, body: TimelineBody) -> TimelineEntry {
    TimelineEntry {
        timeline_id: id.into(),
        session_id: "s1".into(),
        ordinal: 0,
        group: TimelineGroup {
            id: format!("g-{id}"),
            kind,
            derivation: GroupDerivation::Native,
        },
        response: None,
        block_index: None,
        native_id: None,
        parent_native_id: None,
        at: Some(3_600_000),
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
    }
}

fn prompt(id: &str) -> TimelineEntry {
    entry(
        id,
        GroupKind::HumanTurn,
        TimelineBody::User {
            text: Some(inline(&format!("prompt {id}"))),
            attachments: vec![],
        },
    )
}

fn reply(id: &str) -> TimelineEntry {
    entry(
        id,
        GroupKind::AgentCycle,
        TimelineBody::Agent {
            text: Some(inline(&format!("reply {id}"))),
            attachments: vec![],
            citations: vec![],
        },
    )
}

/// A shell call, still running, correlated by its own id.
fn tool(id: &str) -> TimelineEntry {
    let mut call = ToolInteraction::unknown(id, CorrelationDerivation::NativeId, "Bash");
    call.action = ToolAction::Shell {
        command: inline("cargo test"),
        source_truncated: false,
        cwd: None,
        timeout_ms: None,
        background: false,
        outcome: None,
    };
    entry(
        id,
        GroupKind::AgentCycle,
        TimelineBody::ToolUse {
            tool: Box::new(call),
        },
    )
}

fn end(id: &str, outcome: TurnEndOutcome) -> TimelineEntry {
    entry(
        id,
        GroupKind::SystemCycle,
        TimelineBody::Notice {
            notice: Notice::TurnEnded {
                outcome,
                reason: None,
            },
        },
    )
}

impl Live {
    fn source(&self) -> Option<SourceWrite> {
        Some(SourceWrite {
            cursor_id: self.cursor,
            session_id: "s1".into(),
            generation: 0,
            first_sequence: 0,
            mode: SourceMode::Append,
        })
    }

    /// One commit of `rows`, in order (the store assigns the ordinals).
    fn append(&mut self, rows: Vec<TimelineEntry>) {
        let cursor = self.cursor;
        let ops = rows
            .into_iter()
            .map(|mut row| {
                row.provenance.src_cursor = Some(cursor);
                IngestOp::Message(Box::new(row))
            })
            .collect();
        self.store
            .apply(&Batch {
                ops,
                checkpoints: vec![],
                source: self.source(),
            })
            .unwrap();
    }

    fn finish_tool(&mut self, id: &str) {
        self.store
            .apply(&Batch {
                ops: vec![IngestOp::ToolUpdate {
                    session_id: "s1".into(),
                    correlation_key: id.into(),
                    evidence: EvidenceOrder {
                        source_identity: SourceIdentity("test:turns".into()),
                        generation: 0,
                        record_offset: 1,
                        mutation_index: 0,
                    },
                    patch: Box::new(ToolUpdatePatch {
                        status: Some(ToolStatusFact {
                            value: ToolStatus::Succeeded,
                            basis: StatusBasis::NativeTerminalRecord,
                        }),
                        ..Default::default()
                    }),
                    at: Some(3_700_000),
                }],
                checkpoints: vec![],
                source: self.source(),
            })
            .unwrap();
    }

    fn absorb(&mut self) {
        let effects = self.store.drain_effects();
        self.state
            .hub
            .absorb(self.store.conn(), effects, super::now_ms())
            .unwrap();
    }

    fn watermark(&self) -> String {
        queries::session_watermark(self.store.conn(), "s1").unwrap()
    }

    /// A turns stream of `limit` from `resume`, recorded.
    fn turns(
        &self,
        session: &str,
        resume: Option<Stamp>,
        limit: i64,
    ) -> (Arc<Mutex<Vec<ServerFrame>>>, tokio::task::JoinHandle<()>) {
        let sink = RecordingSink::default();
        let frames = sink.frames.clone();
        let state = self.state.clone();
        let session = session.to_owned();
        let task = tokio::spawn(async move {
            let mut sink = sink;
            run_turns_stream(state, session, resume, limit, &mut sink).await;
        });
        (frames, task)
    }
}

/// The keys and stamps of the `turn_changed` frames from `from` on.
fn changes(frames: &Arc<Mutex<Vec<ServerFrame>>>, from: usize) -> Vec<(String, Option<Stamp>)> {
    frames.lock().unwrap()[from..]
        .iter()
        .map(|frame| match frame {
            ServerFrame::TurnChanged { stamp, turn } => (turn.key.clone(), *stamp),
            other => panic!("expected turn_changed, got {other:?}"),
        })
        .collect()
}

fn hello_stamp(frames: &Arc<Mutex<Vec<ServerFrame>>>) -> Stamp {
    match &frames.lock().unwrap()[0] {
        ServerFrame::Hello {
            stamp: Some(stamp), ..
        } => *stamp,
        other => panic!("expected a stamped hello, got {other:?}"),
    }
}

/// Lets a running stream take what the hub queued, then counts frames.
async fn settle(frames: &Arc<Mutex<Vec<ServerFrame>>>) -> usize {
    tokio::time::sleep(Duration::from_millis(100)).await;
    frames.lock().unwrap().len()
}

#[tokio::test]
async fn the_view_sends_hello_then_a_snapshot_of_the_newest_limit_turns() {
    let mut h = live();
    let mut rows = Vec::new();
    for turn in 0..25 {
        rows.push(prompt(&format!("p{turn}")));
        rows.push(reply(&format!("r{turn}")));
    }
    h.append(rows);
    h.absorb();
    let (frames, task) = h.turns("s1", None, 20);
    wait_for_frames(&frames, 2).await;
    {
        let seen = frames.lock().unwrap();
        assert!(matches!(seen[0], ServerFrame::Hello { stamp: Some(_), .. }));
        match &seen[1] {
            ServerFrame::TurnsSnapshot {
                session_id,
                turns,
                watermark,
                more_before,
                withheld,
                ..
            } => {
                assert_eq!(session_id, "s1");
                let keys: Vec<&str> = turns.iter().map(|turn| turn.key.as_str()).collect();
                let expected: Vec<String> = (5..25).map(|turn| format!("p{turn}")).collect();
                assert_eq!(keys, expected);
                assert_eq!(watermark, &h.watermark());
                assert!(more_before);
                assert!(!withheld);
            }
            other => panic!("expected a turns snapshot, got {other:?}"),
        }
    }
    task.abort();

    // The limit is clamped, never refused: through the real router.
    assert_eq!(clamp_limit(None), 20);
    assert_eq!(clamp_limit(Some(0)), 1);
    assert_eq!(clamp_limit(Some(500)), 100);
    for (path, count, more) in [
        ("/ws/sessions/s1?view=turns&limit=0", 1, true),
        ("/ws/sessions/s1?view=turns&limit=500", 25, false),
        ("/ws/sessions/s1?view=turns", 20, true),
    ] {
        let texts = socket_frames(&h.state, path, 2).await;
        let snapshot: serde_json::Value = serde_json::from_str(&texts[1]).unwrap();
        assert_eq!(snapshot["frame"], "turns_snapshot", "{path}");
        assert_eq!(snapshot["turns"].as_array().unwrap().len(), count, "{path}");
        assert_eq!(snapshot["more_before"], more, "{path}");
    }
}

#[tokio::test]
async fn one_reply_sends_one_frame_for_its_turn() {
    let mut h = live();
    h.append(vec![prompt("p0")]);
    h.absorb();
    let (frames, task) = h.turns("s1", None, 20);
    wait_for_frames(&frames, 2).await;
    let hello = hello_stamp(&frames);
    h.append(vec![reply("r0")]);
    h.absorb();
    wait_for_frames(&frames, 3).await;
    let seen = changes(&frames, 2);
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "p0");
    assert_eq!(seen[0].1.map(|stamp| stamp.seq), Some(hello.seq + 1));
    assert_eq!(settle(&frames).await, 3);
    task.abort();
}

#[tokio::test]
async fn fifty_rows_of_one_turn_in_one_burst_send_one_frame() {
    let mut h = live();
    h.append(vec![prompt("p0")]);
    h.absorb();
    let (frames, task) = h.turns("s1", None, 20);
    wait_for_frames(&frames, 2).await;
    // One commit of fifty rows: the hub queues fifty items before the
    // stream runs again, and they are one burst.
    h.append((0..50).map(|row| tool(&format!("t{row}"))).collect());
    h.absorb();
    wait_for_frames(&frames, 3).await;
    assert_eq!(settle(&frames).await, 3);
    match &frames.lock().unwrap()[2] {
        ServerFrame::TurnChanged { turn, stamp } => {
            assert_eq!(turn.key, "p0");
            assert_eq!(turn.tools, 50);
            assert!(stamp.is_some());
        }
        other => panic!("expected one turn_changed, got {other:?}"),
    }
    task.abort();
}

#[tokio::test]
async fn an_arriving_opener_changes_the_turn_before_it_and_the_new_one_oldest_first() {
    let mut h = live();
    h.append(vec![prompt("p0"), reply("r0")]);
    h.absorb();
    let (frames, task) = h.turns("s1", None, 20);
    wait_for_frames(&frames, 2).await;
    let hello = hello_stamp(&frames);
    h.append(vec![prompt("p1")]);
    h.absorb();
    wait_for_frames(&frames, 4).await;
    let seen = changes(&frames, 2);
    // Every frame but the last is unstamped; the last carries the burst's
    // last stamp.
    assert_eq!(
        seen,
        vec![
            ("p0".to_owned(), None),
            (
                "p1".to_owned(),
                Some(Stamp {
                    epoch: hello.epoch,
                    seq: hello.seq + 1
                })
            ),
        ]
    );
    let held = frames.lock().unwrap();
    let ServerFrame::TurnChanged { turn, .. } = &held[2] else {
        unreachable!()
    };
    // The turn before is no longer the newest: no end, so unknown.
    assert_eq!(turn.outcome.state, TurnState::Unknown);
    drop(held);
    task.abort();
}

#[tokio::test]
async fn a_burst_of_two_turns_stamps_only_its_last_frame() {
    let mut h = live();
    h.append(vec![prompt("p0")]);
    h.absorb();
    let (frames, task) = h.turns("s1", None, 20);
    wait_for_frames(&frames, 2).await;
    let hello = hello_stamp(&frames);
    h.append(vec![reply("r0"), prompt("p1"), reply("r1")]);
    h.absorb();
    wait_for_frames(&frames, 4).await;
    assert_eq!(settle(&frames).await, 4);
    assert_eq!(
        changes(&frames, 2),
        vec![
            ("p0".to_owned(), None),
            (
                "p1".to_owned(),
                Some(Stamp {
                    epoch: hello.epoch,
                    seq: hello.seq + 3
                })
            ),
        ]
    );
    task.abort();
}

#[tokio::test]
async fn a_tool_update_sends_its_turns_frame() {
    let mut h = live();
    h.append(vec![prompt("p0"), tool("t0"), prompt("p1"), reply("r1")]);
    h.absorb();
    let (frames, task) = h.turns("s1", None, 20);
    wait_for_frames(&frames, 2).await;
    {
        let seen = frames.lock().unwrap();
        let ServerFrame::TurnsSnapshot { turns, .. } = &seen[1] else {
            panic!("expected a turns snapshot");
        };
        assert_eq!(turns[0].running, 1);
    }
    h.finish_tool("t0");
    h.absorb();
    wait_for_frames(&frames, 3).await;
    assert_eq!(settle(&frames).await, 3);
    match &frames.lock().unwrap()[2] {
        ServerFrame::TurnChanged { turn, .. } => {
            assert_eq!(turn.key, "p0");
            assert_eq!(turn.running, 0);
        }
        other => panic!("expected turn_changed, got {other:?}"),
    }
    task.abort();
}

#[tokio::test]
async fn a_recorded_end_resends_the_windows_turns_whose_state_it_moved() {
    let mut h = live();
    h.append(vec![
        prompt("p0"),
        reply("r0"),
        prompt("p1"),
        reply("r1"),
        prompt("p2"),
    ]);
    h.absorb();
    // A window of two: p1 and p2. p0 is held by no client of this view.
    let (frames, task) = h.turns("s1", None, 2);
    wait_for_frames(&frames, 2).await;
    h.append(vec![reply("r2"), end("e2", TurnEndOutcome::Finished)]);
    h.absorb();
    wait_for_frames(&frames, 4).await;
    assert_eq!(settle(&frames).await, 4);
    let seen = frames.lock().unwrap();
    let states: Vec<(String, TurnState)> = seen[2..]
        .iter()
        .map(|frame| match frame {
            ServerFrame::TurnChanged { turn, .. } => (turn.key.clone(), turn.outcome.state),
            other => panic!("expected turn_changed, got {other:?}"),
        })
        .collect();
    assert_eq!(
        states,
        vec![
            ("p1".to_owned(), TurnState::CutOff),
            ("p2".to_owned(), TurnState::Finished),
        ]
    );
    drop(seen);
    task.abort();
}

#[tokio::test]
async fn a_watermark_that_moved_under_a_burst_sends_a_snapshot_not_changes() {
    let mut h = live();
    h.append(vec![prompt("p0")]);
    h.absorb();
    let (frames, task) = h.turns("s1", None, 20);
    wait_for_frames(&frames, 2).await;
    let before = h.watermark();
    // A second source of the session joins its cursors, then a row.
    h.store
        .apply(&Batch {
            ops: vec![],
            checkpoints: vec![checkpoint("p/s1-more.jsonl", "s1")],
            source: None,
        })
        .unwrap();
    h.append(vec![reply("r0")]);
    h.absorb();
    assert_ne!(h.watermark(), before);
    wait_for_frames(&frames, 3).await;
    match &frames.lock().unwrap()[2] {
        ServerFrame::TurnsSnapshot {
            watermark, turns, ..
        } => {
            assert_eq!(watermark, &h.watermark());
            assert_eq!(turns.len(), 1);
        }
        other => panic!("expected a turns snapshot, got {other:?}"),
    }
    task.abort();
}

#[tokio::test]
async fn a_sweep_resyncs_then_sends_a_replacement_snapshot() {
    let mut h = live();
    h.append(vec![prompt("p0"), reply("r0")]);
    h.absorb();
    let (frames, task) = h.turns("s1", None, 20);
    wait_for_frames(&frames, 2).await;
    // An empty activation of a new generation sweeps the session.
    h.store
        .apply(&Batch {
            ops: vec![],
            checkpoints: vec![],
            source: Some(SourceWrite {
                cursor_id: h.cursor,
                session_id: "s1".into(),
                generation: 1,
                first_sequence: 0,
                mode: SourceMode::Activate,
            }),
        })
        .unwrap();
    h.absorb();
    wait_for_frames(&frames, 4).await;
    let seen = frames.lock().unwrap();
    assert!(matches!(seen[2], ServerFrame::Resync), "{:?}", seen[2]);
    match &seen[3] {
        ServerFrame::TurnsSnapshot { turns, .. } => assert!(turns.is_empty()),
        other => panic!("expected a replacement snapshot, got {other:?}"),
    }
    drop(seen);
    task.abort();
}

#[tokio::test]
async fn a_resume_replays_the_changes_unstamped_then_catches_up() {
    let mut h = live();
    h.append(vec![prompt("p0")]);
    h.absorb();
    let (first, task) = h.turns("s1", None, 20);
    wait_for_frames(&first, 2).await;
    let resume = hello_stamp(&first);
    task.abort();
    h.append(vec![reply("r0")]);
    h.absorb();
    h.append(vec![prompt("p1")]);
    h.absorb();
    let (frames, task) = h.turns("s1", Some(resume), 20);
    wait_for_frames(&frames, 4).await;
    assert_eq!(settle(&frames).await, 4);
    let seen = frames.lock().unwrap();
    let ServerFrame::Hello {
        stamp: Some(now), ..
    } = &seen[0]
    else {
        panic!("expected a stamped hello, got {:?}", seen[0]);
    };
    for (frame, key) in seen[1..3].iter().zip(["p0", "p1"]) {
        match frame {
            ServerFrame::TurnChanged { stamp, turn } => {
                assert_eq!(turn.key, key);
                assert_eq!(*stamp, None);
            }
            other => panic!("expected an unstamped turn_changed, got {other:?}"),
        }
    }
    match &seen[3] {
        ServerFrame::CaughtUp { stamp } => assert_eq!(stamp, now),
        other => panic!("expected caught_up, got {other:?}"),
    }
    drop(seen);
    task.abort();
}

#[tokio::test]
async fn a_session_that_does_not_exist_answers_not_found_and_ends() {
    let h = live();
    let (frames, task) = h.turns("nobody", None, 20);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the stream ended")
        .unwrap();
    let seen = frames.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(matches!(seen[0], ServerFrame::Hello { .. }));
    match &seen[1] {
        ServerFrame::Error { error } => assert_eq!(error.code, ErrorCode::NotFound),
        other => panic!("expected not_found, got {other:?}"),
    }
}

#[tokio::test]
async fn a_withheld_session_says_so_and_its_mutations_send_nothing() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("projection.sqlite");
    let uri = format!(
        "file:rosetta-ws-turns-held-{}?mode=memory&cache=shared",
        std::process::id()
    );
    let mut store = Store::open_shared_in_memory_for_rebuild_with_assets(&uri, &db).unwrap();
    store.observe_effects();
    store
        .apply(&Batch {
            ops: base_ops("s1", StreamState::Pending),
            checkpoints: vec![checkpoint("p/s1.jsonl", "s1")],
            source: None,
        })
        .unwrap();
    let cursor = queries::cursor_state(store.conn(), "rt1", "p/s1.jsonl")
        .unwrap()
        .unwrap()
        .id;
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    hub.set_hide_pending(true);
    hub.warm(store.conn()).unwrap();
    store.drain_effects();
    let projection = Arc::new(ProjectionReader::shared_memory(&uri).unwrap());
    let mut h = Live {
        _dir: dir,
        store,
        cursor,
        state: AppState::new(hub, db).with_projection(projection),
    };
    h.append(vec![prompt("p0"), reply("r0")]);
    h.absorb();
    let (frames, task) = h.turns("s1", None, 20);
    wait_for_frames(&frames, 2).await;
    match &frames.lock().unwrap()[1] {
        ServerFrame::TurnsSnapshot {
            turns, withheld, ..
        } => {
            assert!(withheld);
            assert!(turns.is_empty());
        }
        other => panic!("expected a withheld snapshot, got {other:?}"),
    }
    h.append(vec![prompt("p1")]);
    h.absorb();
    assert_eq!(settle(&frames).await, 2);
    task.abort();
}
