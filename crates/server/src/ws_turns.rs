//! The turns view of the session socket.

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    use rosetta_core::IngestOp;
    use rosetta_core::rows::{
        MessageKind, MessageRow, ProjectRow, RuntimeRow, SessionRole, SessionRow, StreamState,
    };
    use rosetta_protocol::ServerFrame;
    use rosetta_store::{Batch, CheckpointUpdate, SourceMode, SourceWrite, Store, queries};

    use crate::http::{AppState, router};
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
}
