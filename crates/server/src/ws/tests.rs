//! The socket streams' tests: the session, collaboration and meta streams
//! over a real store, through a sink that records each frame.

use super::*;
use std::sync::Mutex;

use rosetta_core::IngestOp;
use rosetta_core::rows::{
    MessageKind, MessageRow, PlanRow, ProjectRow, RuntimeRow, SessionRole, SessionRow, StreamState,
};
use rosetta_store::hot::Mutation;
use rosetta_store::{Batch, CheckpointUpdate, SourceMode, SourceWrite, Store, queries};

use crate::hub::HubConfig;

#[derive(Clone, Default)]
struct RecordingSink {
    frames: Arc<Mutex<Vec<ServerFrame>>>,
    pings: Arc<std::sync::atomic::AtomicUsize>,
}

impl FrameSink for RecordingSink {
    async fn send(&mut self, frame: ServerFrame) -> Result<(), ()> {
        self.frames.lock().unwrap().push(frame);
        Ok(())
    }

    async fn ping(&mut self) -> Result<(), ()> {
        self.pings.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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
    store: Store,
    cursor: i64,
    state: AppState,
}

fn harness() -> Harness {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("projection.sqlite");
    let mut store = Store::open(&db).unwrap();
    store.observe_effects();
    store
        .apply(&Batch {
            ops: vec![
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
                IngestOp::Project(ProjectRow {
                    id: "p1".into(),
                    name: "rosetta".into(),
                    root_paths: vec!["/w/rosetta".into()],
                    git_repo: None,
                }),
                IngestOp::SessionMeta(SessionRow {
                    id: "s1".into(),
                    native_session_id: "native-s1".into(),
                    runtime_id: "rt1".into(),
                    project_id: Some("p1".into()),
                    cwd: Some("/w/rosetta".into()),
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
                path: "p/x.jsonl".into(),
                session_id: Some("s1".into()),
                expected: None,
                next: "blob-v0".into(),
                updated_at: Some(1),
            }],
            source: None,
        })
        .unwrap();
    let cursor = queries::cursor_state(store.conn(), "rt1", "p/x.jsonl")
        .unwrap()
        .unwrap()
        .id;
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    hub.warm(store.conn()).unwrap();
    store.drain_effects();
    let state = AppState::new(hub, db);
    Harness {
        _dir: dir,
        store,
        cursor,
        state,
    }
}

impl Harness {
    fn append(&mut self, timeline_id: &str) {
        let row = MessageRow {
            timeline_id: timeline_id.into(),
            session_id: "s1".into(),
            ordinal: 0,
            kind: MessageKind::User,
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
            // Real pipeline rows always carry provenance; the
            // activation sweep deletes by it.
            src_cursor: Some(self.cursor),
            src_offset: None,
        };
        self.store
            .apply(&Batch {
                ops: IngestOp::project_message(row),
                checkpoints: vec![],
                source: Some(SourceWrite {
                    cursor_id: self.cursor,
                    session_id: "s1".into(),
                    generation: 0,
                    first_sequence: 0,
                    mode: SourceMode::Append,
                }),
            })
            .unwrap();
    }

    fn absorb(&mut self) {
        let effects = self.store.drain_effects();
        self.state
            .hub
            .absorb(self.store.conn(), effects, now_ms())
            .unwrap();
    }
}

#[tokio::test]
async fn session_stream_snapshots_then_streams_and_resyncs() {
    let mut h = harness();
    h.append("m1");
    h.absorb();

    let sink = RecordingSink::default();
    let frames = sink.frames.clone();
    let state = h.state.clone();
    let task = tokio::spawn(async move {
        let mut sink = sink;
        run_session_stream(state, "s1".into(), None, &mut sink).await;
    });

    wait_for_frames(&frames, 2).await;
    {
        let seen = frames.lock().unwrap();
        assert!(matches!(seen[0], ServerFrame::Hello { stamp: Some(_), .. }));
        match &seen[1] {
            ServerFrame::TimelineSnapshot {
                entries,
                timeline_meta,
                ..
            } => {
                assert_eq!(entries.len(), 1, "snapshot covers the pre-subscribe row");
                assert_eq!(timeline_meta, &timeline_meta::TimelineMeta::default());
            }
            other => panic!("expected snapshot, got {other:?}"),
        }
    }

    h.append("m2");
    h.absorb();
    wait_for_frames(&frames, 3).await;
    {
        let seen = frames.lock().unwrap();
        match &seen[2] {
            ServerFrame::Mutation {
                stamp: Some(stamp),
                mutation: Mutation::Message(row),
            } => {
                assert_eq!(row.timeline_id, "m2");
                assert_eq!(stamp.seq, 1);
            }
            other => panic!("expected stamped live mutation, got {other:?}"),
        }
    }

    // A generation swap raises the barrier: Resync, then a replacement
    // snapshot of the renumbered session.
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
    wait_for_frames(&frames, 5).await;
    {
        let seen = frames.lock().unwrap();
        assert!(matches!(seen[3], ServerFrame::Resync));
        match &seen[4] {
            ServerFrame::TimelineSnapshot { entries, .. } => {
                assert!(entries.is_empty(), "the empty activation swept the rows");
            }
            other => panic!("expected replacement snapshot, got {other:?}"),
        }
    }
    task.abort();
}

#[tokio::test]
async fn relevant_commit_streams_one_replacement_timeline_meta_snapshot() {
    let mut h = harness();
    let sink = RecordingSink::default();
    let frames = sink.frames.clone();
    let state = h.state.clone();
    let task = tokio::spawn(async move {
        let mut sink = sink;
        run_session_stream(state, "s1".into(), None, &mut sink).await;
    });
    wait_for_frames(&frames, 2).await;

    h.store
        .apply(&Batch {
            ops: vec![IngestOp::Plan(PlanRow {
                session_id: "s1".into(),
                revision: 1,
                content: "# Plan".into(),
                updated_at: 20_000,
            })],
            ..Batch::default()
        })
        .unwrap();
    h.absorb();
    wait_for_frames(&frames, 3).await;

    let seen = frames.lock().unwrap();
    match &seen[2] {
        ServerFrame::TimelineMetaSnapshot {
            stamp: Some(_),
            timeline_meta,
        } => {
            assert_eq!(timeline_meta.plans.len(), 1);
            assert_eq!(timeline_meta.plans[0].name, "plan-r1.md");
        }
        other => panic!("expected timeline meta snapshot, got {other:?}"),
    }
    drop(seen);
    task.abort();
}

#[tokio::test]
async fn replacement_timeline_meta_hides_progressive_pending_payload() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("projection.sqlite");
    let uri = format!(
        "file:rosetta-ws-pending-{}?mode=memory&cache=shared",
        std::process::id()
    );
    let mut store = Store::open_shared_in_memory_for_rebuild_with_assets(&uri, &db).unwrap();
    store
        .apply(&Batch {
            ops: vec![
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
                IngestOp::Project(ProjectRow {
                    id: "p1".into(),
                    name: "rosetta".into(),
                    root_paths: vec!["/w/rosetta".into()],
                    git_repo: None,
                }),
                IngestOp::SessionMeta(SessionRow {
                    id: "s1".into(),
                    native_session_id: "native-s1".into(),
                    runtime_id: "rt1".into(),
                    project_id: Some("p1".into()),
                    cwd: Some("/w/rosetta".into()),
                    parent_session_id: None,
                    delegation: None,
                    root_session_id: "s1".into(),
                    role: SessionRole::Main,
                    title: None,
                    summary: None,
                    started_at: 10_000,
                    updated_at: 10_000,
                    activity: None,
                    stream_state: StreamState::Pending,
                }),
                IngestOp::Plan(PlanRow {
                    session_id: "s1".into(),
                    revision: 1,
                    content: "# Not public yet".into(),
                    updated_at: 20_000,
                }),
            ],
            ..Batch::default()
        })
        .unwrap();
    let projection = Arc::new(ProjectionReader::shared_memory(&uri).unwrap());

    let frame =
        timeline_meta_snapshot(projection, "s1".into(), Some(Stamp { epoch: 1, seq: 2 })).await;
    let frame = match frame {
        Ok(frame) => frame,
        Err(_) => panic!("timeline meta snapshot should be readable"),
    };

    match frame {
        ServerFrame::TimelineMetaSnapshot {
            stamp,
            timeline_meta,
        } => {
            assert_eq!(stamp, Some(Stamp { epoch: 1, seq: 2 }));
            assert_eq!(timeline_meta, timeline_meta::TimelineMeta::default());
        }
        other => panic!("expected timeline meta snapshot, got {other:?}"),
    }
}

#[tokio::test]
async fn resumable_stamps_replay_instead_of_snapshotting() {
    let mut h = harness();

    // First subscriber creates the ring, then observes one mutation.
    let sink = RecordingSink::default();
    let frames = sink.frames.clone();
    let state = h.state.clone();
    let task = tokio::spawn(async move {
        let mut sink = sink;
        run_session_stream(state, "s1".into(), None, &mut sink).await;
    });
    wait_for_frames(&frames, 2).await;
    h.append("m1");
    h.absorb();
    wait_for_frames(&frames, 3).await;
    let resume = {
        let seen = frames.lock().unwrap();
        match &seen[0] {
            ServerFrame::Hello { stamp, .. } => stamp.unwrap(),
            other => panic!("expected hello, got {other:?}"),
        }
    };
    task.abort();

    // More history lands while the client is away.
    h.append("m2");
    h.absorb();

    // The reconnect replays the gap — no snapshot frame.
    let sink = RecordingSink::default();
    let frames = sink.frames.clone();
    let state = h.state.clone();
    let task = tokio::spawn(async move {
        let mut sink = sink;
        run_session_stream(state, "s1".into(), Some(resume), &mut sink).await;
    });
    wait_for_frames(&frames, 4).await;
    {
        let seen = frames.lock().unwrap();
        assert!(matches!(seen[0], ServerFrame::Hello { .. }));
        assert!(matches!(seen[3], ServerFrame::CaughtUp { .. }));
        let replayed: Vec<&str> = seen[1..3]
            .iter()
            .map(|frame| match frame {
                ServerFrame::Mutation {
                    mutation: Mutation::Message(row),
                    ..
                } => row.timeline_id.as_str(),
                other => panic!("expected replayed mutations, got {other:?}"),
            })
            .collect();
        assert_eq!(replayed, vec!["m1", "m2"]);
    }
    task.abort();
}

#[tokio::test]
async fn empty_replay_and_metadata_replay_end_with_an_explicit_checkpoint() {
    let mut h = harness();
    let (_sub, resume) = h.state.hub.subscribe_session("s1", now_ms());
    for with_metadata in [false, true] {
        if with_metadata {
            h.store
                .apply(&Batch {
                    ops: vec![IngestOp::Plan(PlanRow {
                        session_id: "s1".into(),
                        revision: 1,
                        content: "# Plan".into(),
                        updated_at: 20_000,
                    })],
                    ..Batch::default()
                })
                .unwrap();
            h.absorb();
        }
        let sink = RecordingSink::default();
        let frames = sink.frames.clone();
        let state = h.state.clone();
        let task = tokio::spawn(async move {
            run_session_stream(state, "s1".into(), Some(resume), &mut sink.clone()).await;
        });
        wait_for_frames(&frames, if with_metadata { 3 } else { 2 }).await;
        let seen = frames.lock().unwrap();
        assert!(matches!(seen.last(), Some(ServerFrame::CaughtUp { .. })));
        if with_metadata {
            assert!(
                matches!(&seen[1], ServerFrame::TimelineMetaSnapshot { stamp: None, timeline_meta } if timeline_meta.plans.len() == 1)
            );
        } else {
            assert_eq!(seen[1], ServerFrame::CaughtUp { stamp: resume });
        }
        task.abort();
    }
}

/// A lock refusal on the first snapshot (during a cold build) keeps its
/// retryable `not_ready` code and message, so the client reconnects
/// quietly; every other failure is still one opaque internal error.
#[test]
fn a_failed_first_snapshot_passes_only_not_ready_through() {
    use rosetta_protocol::{ApiError, ErrorCode};
    let locked = "the canonical RAM view is momentarily locked; retry";
    assert_eq!(
        snapshot_failure(Failure::not_ready(locked)),
        ServerFrame::Error {
            error: ApiError {
                details: None,
                code: ErrorCode::NotReady,
                message: locked.into(),
            },
        }
    );
    assert_eq!(
        snapshot_failure(Failure::internal("disk I/O error")),
        ServerFrame::Error {
            error: ApiError {
                details: None,
                code: ErrorCode::Internal,
                message: "snapshot read failed".into(),
            },
        }
    );
}

#[tokio::test]
async fn snapshot_cursor_continues_above_the_window_in_the_same_generation() {
    let mut h = harness();
    for i in 0..205 {
        h.append(&format!("m{i}"));
    }
    h.absorb();
    let (_sub, stamp) = h.state.hub.subscribe_session("s1", now_ms());
    let frame = timeline_snapshot(h.state.projection.clone(), "s1".into(), stamp)
        .await
        .ok()
        .unwrap();
    let ServerFrame::TimelineSnapshot {
        entries,
        cursor,
        watermark,
        ..
    } = frame
    else {
        panic!("snapshot")
    };
    assert_eq!(entries.len(), 200);
    let page = with_read(h.state.projection.clone(), move |conn| {
        read_timeline_page(conn, "s1", 200, cursor.as_deref(), false)
    })
    .await
    .ok()
    .unwrap();
    assert_eq!(page.watermark, watermark);
    assert_eq!(page.entries.len(), 5);
    assert!(page.entries.last().unwrap().ordinal < entries[0].ordinal);
    assert!(page.cursor.is_none());
}

#[tokio::test]
async fn collaboration_stream_sends_only_boundaries_and_runtime_observations() {
    use rosetta_core::timeline::{
        CollaborationChannel, CollaborationEvent, CollaborationEventKind, GroupDerivation,
        ResponseGroup, TimelineBody,
    };
    let mut h = harness();
    h.append("private");
    let mut private = queries::timeline_entry(h.store.conn(), "s1", "private")
        .unwrap()
        .unwrap();
    private.response = Some(ResponseGroup {
        id: "r1".into(),
        derivation: GroupDerivation::Native,
    });
    private.block_index = Some(0);
    private.model = Some("model-1".into());
    let mut boundary = private.clone();
    boundary.timeline_id = "boundary".into();
    boundary.ordinal = private.ordinal + 1;
    boundary.response = None;
    boundary.block_index = None;
    boundary.model = None;
    boundary.body = TimelineBody::Collaboration {
        event: Box::new(CollaborationEvent {
            attachments: None,
            kind: CollaborationEventKind::Message,
            channel: CollaborationChannel::Team,
            sender: None,
            recipient: None,
            team: None,
            color: None,
            summary: Some("delivered boundary".into()),
            body: None,
            task_id: None,
            delivery_id: None,
            status: None,
            authored_at: None,
            source_session_id: None,
            source_response_id: None,
            work_start_timeline_id: None,
            work_end_timeline_id: None,
        }),
    };
    h.store
        .apply(&Batch {
            ops: vec![
                IngestOp::Message(Box::new(private.clone())),
                IngestOp::Message(Box::new(boundary.clone())),
            ],
            ..Batch::default()
        })
        .unwrap();
    h.absorb();
    let sink = RecordingSink::default();
    let frames = sink.frames.clone();
    let state = h.state.clone();
    let task = tokio::spawn(async move {
        run_collaboration_stream(state, "s1".into(), &mut sink.clone()).await;
    });
    wait_for_frames(&frames, 2).await;
    {
        let seen = frames.lock().unwrap();
        let ServerFrame::CollaborationSnapshot {
            entries,
            response_runtimes,
        } = &seen[1]
        else {
            panic!("boundary snapshot")
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].timeline_id, "boundary");
        assert_eq!(response_runtimes.len(), 1);
        assert_eq!(response_runtimes[0].model.as_deref(), Some("model-1"));
    }
    private.timeline_id = "private-live".into();
    private.model = Some("model-2".into());
    private.ordinal += 2;
    private.block_index = Some(1);
    boundary.timeline_id = "boundary-live".into();
    boundary.ordinal += 2;
    h.store
        .apply(&Batch {
            ops: vec![
                IngestOp::Message(Box::new(private)),
                IngestOp::Message(Box::new(boundary)),
            ],
            ..Batch::default()
        })
        .unwrap();
    h.absorb();
    wait_for_frames(&frames, 4).await;
    {
        let seen = frames.lock().unwrap();
        assert!(
            matches!(&seen[2], ServerFrame::ResponseRuntime { observation } if observation.model.as_deref() == Some("model-2"))
        );
        assert!(
            matches!(&seen[3], ServerFrame::Mutation { mutation: Mutation::Message(row), .. } if row.timeline_id == "boundary-live")
        );
        assert!(
            !serde_json::to_string(&*seen)
                .unwrap()
                .contains("content of private")
        );
    }
    h.state.hub.invalidate_sessions(["s1"], now_ms());
    wait_for_frames(&frames, 6).await;
    {
        let seen = frames.lock().unwrap();
        assert_eq!(seen[4], ServerFrame::Resync);
        assert!(
            matches!(&seen[5], ServerFrame::CollaborationSnapshot { entries, .. } if entries.len() == 2)
        );
    }
    h.store
        .apply(&Batch {
            ops: vec![IngestOp::Usage {
                identity: None,
                session_id: "s1".into(),
                response: "private-live".into(),
                ts: 3_600_100,
                model: Some("model-3".into()),
                tokens: rosetta_core::TokenSnapshot::default(),
            }],
            ..Batch::default()
        })
        .unwrap();
    h.absorb();
    wait_for_frames(&frames, 7).await;
    assert!(
        matches!(&frames.lock().unwrap()[6], ServerFrame::ResponseRuntime { observation }
        if observation.response_id == "r1" && observation.model.as_deref() == Some("model-3"))
    );
    task.abort();
}

#[tokio::test]
async fn meta_stream_serves_the_mirror_then_precise_diffs() {
    let mut h = harness();
    let sink = RecordingSink::default();
    let frames = sink.frames.clone();
    let hub = h.state.hub.clone();
    let enrolled = h.state.enrolled.clone();
    let task = tokio::spawn(async move {
        let mut sink = sink;
        run_meta_stream(hub, enrolled, &mut sink).await;
    });
    wait_for_frames(&frames, 2).await;
    {
        let seen = frames.lock().unwrap();
        match &seen[1] {
            ServerFrame::MetaSnapshot {
                runtimes,
                projects,
                sessions,
                artifacts_revision,
            } => {
                assert_eq!(runtimes.len(), 1);
                assert_eq!(projects.len(), 1);
                assert_eq!(sessions.len(), 1);
                // The warmed mirror's library revision (RO-35).
                assert_eq!(*artifacts_revision, Some(0));
            }
            other => panic!("expected meta snapshot, got {other:?}"),
        }
    }

    // A title change reaches meta subscribers as one precise diff.
    let mut titled = h.state.hub.session("s1").unwrap();
    titled.title = Some("Named".into());
    h.store
        .apply(&Batch {
            ops: vec![IngestOp::SessionMeta(titled)],
            checkpoints: vec![],
            source: None,
        })
        .unwrap();
    h.absorb();
    wait_for_frames(&frames, 3).await;
    {
        let seen = frames.lock().unwrap();
        match &seen[2] {
            ServerFrame::Mutation {
                stamp: None,
                mutation: Mutation::Session(row),
            } => assert_eq!(row.title.as_deref(), Some("Named")),
            other => panic!("expected session diff, got {other:?}"),
        }
    }
    task.abort();
}

/// A store deleted while a meta socket is open: the socket hears one resync,
/// then a fresh snapshot whose library revision is the sum over the stores
/// left, so a library reader re-reads without a frame of its own.
#[tokio::test]
async fn a_removed_store_resyncs_the_meta_stream_with_the_librarys_new_revision() {
    let alpha = harness();
    let mut beta = harness();
    beta.store
        .apply(&Batch {
            ops: vec![IngestOp::HtmlArtifact(
                rosetta_core::html_artifacts::HtmlArtifactPublication {
                    id: rosetta_core::html_artifacts::identity(&["publication", "s1", "review"]),
                    artifact_id: rosetta_core::html_artifacts::identity(&[
                        "artifact", "s1", "review",
                    ]),
                    session_id: "s1".into(),
                    timeline_id: "t1".into(),
                    title: "review".into(),
                    filename: "review.html".into(),
                    path: Some("/w/rosetta/review.html".into()),
                    url: None,
                    native_id: None,
                    version: None,
                    published_at: Some(5),
                    source_offset: 10,
                    description: None,
                    dropped_files: Some(0),
                    icon: None,
                },
            )],
            ..Batch::default()
        })
        .unwrap();
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    hub.set_stores(vec!["alpha".into(), "beta".into()]);
    hub.warm_store("alpha", alpha.store.conn()).unwrap();
    hub.warm_store("beta", beta.store.conn()).unwrap();
    assert_eq!(hub.library_revision(), Some(3), "(0 + 1) + (1 + 1)");

    let sink = RecordingSink::default();
    let frames = sink.frames.clone();
    let task = tokio::spawn({
        let hub = hub.clone();
        let enrolled = alpha.state.enrolled.clone();
        async move {
            let mut sink = sink;
            run_meta_stream(hub, enrolled, &mut sink).await;
        }
    });
    wait_for_frames(&frames, 2).await;
    hub.remove_store("beta", now_ms());
    wait_for_frames(&frames, 5).await;
    {
        let seen = frames.lock().unwrap();
        let revision = |frame: &ServerFrame| match frame {
            ServerFrame::MetaSnapshot {
                artifacts_revision, ..
            } => *artifacts_revision,
            other => panic!("expected a meta snapshot, got {other:?}"),
        };
        assert_eq!(revision(&seen[1]), Some(3));
        assert!(matches!(seen[2], ServerFrame::Resync), "{:?}", seen[2]);
        assert_eq!(revision(&seen[3]), Some(0), "alpha's own revision");
        // A snapshot carries no usage, and moves queued before the barrier
        // are gone: any session's may be another now.
        assert_eq!(
            seen[4],
            ServerFrame::Mutation {
                stamp: None,
                mutation: moved(None)
            }
        );
        assert_eq!(seen.len(), 5, "no other frame beyond the snapshot");
    }
    task.abort();
}

fn moved(root: Option<&str>) -> Mutation {
    Mutation::UsageMoved {
        root_session_id: root.map(str::to_owned),
    }
}

/// The first move is said at once, the next ones together half a second later,
/// and the last one always.
#[test]
fn usage_moves_are_said_at_most_twice_a_second() {
    let mut usage = UsageMoves::default();
    let start = Instant::now();
    let after = |ms| start + Duration::from_millis(ms);
    assert!(usage.due(start).is_empty());

    usage.waiting.insert(Some("s1".into()));
    assert_eq!(usage.due(start), [moved(Some("s1"))]);
    assert!(usage.due(after(1)).is_empty(), "said once");

    for ms in 1..500 {
        usage.waiting.insert(Some("s1".into()));
        assert!(usage.due(after(ms)).is_empty());
    }
    usage.waiting.insert(Some("s2".into()));
    assert_eq!(
        usage.due(after(500)),
        [moved(Some("s1")), moved(Some("s2"))]
    );
    assert!(usage.due(after(9_000)).is_empty());

    // After a quiet time a move is said at once again. All is every root.
    usage.waiting.insert(Some("s1".into()));
    usage.waiting.insert(None);
    assert_eq!(usage.due(after(9_000)), [moved(None)]);
}

/// A burst of moves waits its turn without holding back any other frame.
#[tokio::test]
async fn the_meta_stream_paces_usage_moves() {
    let mut h = harness();
    let sink = RecordingSink::default();
    let frames = sink.frames.clone();
    let hub = h.state.hub.clone();
    let enrolled = h.state.enrolled.clone();
    let task = tokio::spawn(async move {
        let mut sink = sink;
        run_meta_stream(hub, enrolled, &mut sink).await;
    });
    wait_for_frames(&frames, 2).await;
    let usage = |frames: &Arc<Mutex<Vec<ServerFrame>>>| {
        let seen = frames.lock().unwrap();
        let said = seen.iter().filter_map(|frame| match frame {
            ServerFrame::Mutation {
                stamp: None,
                mutation: mutation @ Mutation::UsageMoved { .. },
            } => Some(mutation.clone()),
            _ => None,
        });
        said.collect::<Vec<_>>()
    };

    let started = std::time::Instant::now();
    for _ in 0..50 {
        h.state.hub.usage_moved_all();
    }
    let mut titled = h.state.hub.session("s1").unwrap();
    titled.title = Some("Named".into());
    h.store
        .apply(&Batch {
            ops: vec![IngestOp::SessionMeta(titled)],
            ..Batch::default()
        })
        .unwrap();
    h.absorb();
    wait_for_frames(&frames, 4).await;
    if started.elapsed() < USAGE_PACE {
        assert_eq!(usage(&frames), [moved(None)], "the burst waits");
        assert!(matches!(
            &frames.lock().unwrap()[3],
            ServerFrame::Mutation {
                mutation: Mutation::Session(_),
                ..
            }
        ));
    }
    wait_for_frames(&frames, 5).await;
    assert!(started.elapsed() >= USAGE_PACE);
    assert_eq!(usage(&frames), [moved(None), moved(None)]);
    task.abort();
}

#[tokio::test]
async fn idle_streams_ping_and_stay_deliverable() {
    let mut h = harness();
    h.append("m1");
    h.absorb();

    let sink = RecordingSink::default();
    let frames = sink.frames.clone();
    let pings = sink.pings.clone();
    let state = h.state.clone();
    let task = tokio::spawn(async move {
        let mut sink = sink;
        run_session_stream(state, "s1".into(), None, &mut sink).await;
    });
    wait_for_frames(&frames, 2).await;

    // Idle past the (test-scaled) keepalive: pings flow.
    tokio::time::timeout(Duration::from_secs(5), async {
        while pings.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("an idle stream must ping");

    // The stream is still live after pinging.
    h.append("m2");
    h.absorb();
    wait_for_frames(&frames, 3).await;
    task.abort();
}
