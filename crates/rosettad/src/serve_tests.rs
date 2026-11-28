use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;

use rosetta_adapter_claude_code::ClaudeCodeAdapter;
use rosetta_capture::{SourceEvent, SourceEvents};
use rosetta_server::{HubItem, Subscription};
use rosetta_store::hot::Mutation;

use super::*;

fn append(path: &Path, uuid: &str) {
    let line = serde_json::json!({
        "type": "user", "sessionId": "live-session", "uuid": uuid,
        "parentUuid": null, "isSidechain": false, "userType": "external",
        "timestamp": "2026-05-01T00:00:00.000Z", "cwd": "/tmp/live-project",
        "gitBranch": "main", "version": "2.1.240",
        "message": {"role": "user", "content": uuid},
    });
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    writeln!(file, "{line}").unwrap();
}

struct AppendAfterCatchUp {
    path: PathBuf,
    relative: String,
    calls: usize,
}

impl SourceEvents for AppendAfterCatchUp {
    fn next_event(&mut self, timeout: Duration) -> Option<SourceEvent> {
        assert_eq!(timeout, Duration::ZERO);
        self.calls += 1;
        if self.calls == 2 {
            append(&self.path, "live-append");
            Some(SourceEvent::Changed(self.relative.clone()))
        } else {
            None
        }
    }
}

struct QuietSubscriber {
    subscription: Subscription,
    checked: Arc<AtomicUsize>,
    calls: usize,
}

impl SourceEvents for QuietSubscriber {
    fn next_event(&mut self, timeout: Duration) -> Option<SourceEvent> {
        assert_eq!(timeout, Duration::ZERO, "quiet runtimes must not wait");
        self.calls += 1;
        if self.calls == 2 {
            let mut delivered = false;
            while let Some(item) = self.subscription.try_recv() {
                if let HubItem::Mutation { mutation, .. } = item
                    && let Mutation::Message(row) = &*mutation
                    && row.native_id.as_deref() == Some("live-append")
                {
                    delivered = true;
                }
            }
            assert!(
                delivered,
                "preceding runtime's commit must already be published"
            );
            self.checked.fetch_add(1, Ordering::SeqCst);
        }
        None
    }
}

#[test]
fn live_commit_reaches_subscribers_before_eight_quiet_runtimes_are_polled() {
    let home = tempfile::TempDir::new().unwrap();
    let root = home.path().join(".claude");
    let relative = "projects/live/live-session.jsonl";
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, []).unwrap();
    append(&path, "initial");
    let quiet_root = home.path().join("quiet");
    std::fs::create_dir(&quiet_root).unwrap();
    let instrument = Instrument::new();
    let opts = IngestOptions {
        audit_files_per_run: 0,
        ..IngestOptions::default()
    };
    let discovery =
        rosetta_pipeline::discover(&[&ClaudeCodeAdapter], home.path(), &opts, &instrument)
            .unwrap()
            .remove(0);
    let runtime = discovery.runtime;
    let db = home.path().join("projection.sqlite");
    let mut store = Store::open(&db).unwrap();
    let (_, files) = rosetta_pipeline::meta_ingest(
        &ClaudeCodeAdapter,
        &runtime,
        &root,
        &mut store,
        &opts,
        &instrument,
    )
    .unwrap();
    rosetta_pipeline::stream_backfill(
        &ClaudeCodeAdapter,
        &runtime,
        &root,
        &mut store,
        &files,
        &opts,
        &instrument,
    )
    .unwrap();
    assert_eq!(files.len(), 1);
    let hub = Hub::new(HubConfig::default(), 1);
    hub.warm(store.conn()).unwrap();
    let live = LiveOptions {
        tick: Duration::from_secs(60),
        poll_interval: Duration::from_secs(3600),
        ..LiveOptions::default()
    };
    let active = LiveRunner::resume_from_roster(
        &ClaudeCodeAdapter,
        runtime.clone(),
        root,
        Box::new(AppendAfterCatchUp {
            path,
            relative: relative.into(),
            calls: 0,
        }),
        files.clone(),
        opts.clone(),
        live.clone(),
        None,
    );
    let mut runners = vec![(
        RuntimeIdentity::new(runtime.id.clone(), "claude-code", None),
        active,
    )];
    let checked = Arc::new(AtomicUsize::new(0));
    for index in 0..8 {
        let (subscription, _) = hub.subscribe_session(&files[0].session_id, now_ms());
        let quiet = LiveRunner::resume_from_roster(
            &ClaudeCodeAdapter,
            runtime.clone(),
            quiet_root.clone(),
            Box::new(QuietSubscriber {
                subscription,
                checked: checked.clone(),
                calls: 0,
            }),
            vec![],
            opts.clone(),
            live.clone(),
            None,
        );
        runners.push((
            RuntimeIdentity::new(format!("quiet-{index}"), "quiet", None),
            quiet,
        ));
    }
    let search = Fts5SidecarSearch::new(db);
    let worker = Fts5SearchWorker::start(search.clone());
    let flags = parse_flags(&["--ticks".into(), "1".into()]).unwrap();
    let result = drive_live_runners(
        &flags,
        &mut store,
        &mut runners,
        &SourceWake::default(),
        Duration::ZERO,
        &instrument,
        &DaemonHealth::new(now_ms()),
        &hub,
        &worker,
        &search,
        &AtomicBool::new(false),
        None,
    );
    worker.stop();
    result.unwrap();
    assert_eq!(checked.load(Ordering::SeqCst), 8);
    assert_eq!(runners[0].1.report().stream.stats.messages_inserted, 1);
}

thread_local! {
    /// Armed by a test: the first pass raises the stop once the first
    /// runtime's tail is done, before the next runtime's starts.
    static STOP_AFTER_FIRST_TAIL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Called by [`run_warm_live_serve`] after each runtime's first tail.
pub(super) fn after_first_tail(stop: &AtomicBool) {
    if STOP_AFTER_FIRST_TAIL.with(std::cell::Cell::get) {
        stop.store(true, Ordering::SeqCst);
    }
}

/// A stop raised between two runtimes' first tails is honoured: the second
/// runtime is never tailed (its ledger is never opened) and no inventory
/// runs. The first pass checks the stop before each runtime's tail.
#[test]
fn a_stop_raised_between_two_runtimes_first_tails_is_honoured() {
    let temp = tempfile::TempDir::new().unwrap();
    let roots: Vec<PathBuf> = ["one", "two"]
        .iter()
        .map(|name| {
            let root = temp.path().join(name);
            std::fs::create_dir_all(root.join("projects/p")).unwrap();
            root
        })
        .collect();
    let instrument = Arc::new(Instrument::new());
    let opts = IngestOptions::default();
    let specs: Vec<crate::stores::spec::SourceSpec> = roots
        .iter()
        .map(|root| {
            let spelled = root.to_string_lossy().into_owned();
            crate::stores::spec::SourceSpec {
                adapter: &ClaudeCodeAdapter,
                runtime_id: rosetta_core::ids::runtime_id("claude-code", &spelled),
                root: Some(spelled),
                walk_root: root.clone(),
                label: None,
                filters: rosetta_pipeline::SourceFilters::default(),
                missing: false,
            }
        })
        .collect();
    let targets = crate::stores::sources::Census::Sources(&specs)
        .targets(temp.path(), &opts, &instrument)
        .unwrap();
    assert_eq!(targets.len(), 2);
    let consented: BTreeSet<String> = targets.iter().map(|t| t.id().to_string()).collect();
    let db = temp.path().join("projection.sqlite");
    let store = Store::open(&db).unwrap();
    let ledgers = temp.path().join("projection.ledger");
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    let search = Fts5SidecarSearch::new(db);
    let worker = Fts5SearchWorker::start(search.clone());
    let stop = Arc::new(AtomicBool::new(false));
    STOP_AFTER_FIRST_TAIL.with(|armed| armed.set(true));
    let outcome = run_warm_live_serve(
        &parse_flags(&[]).unwrap(),
        &targets,
        &consented,
        &opts,
        &LiveOptions::default(),
        &instrument,
        store,
        &ledgers,
        &Arc::new(DaemonHealth::new(now_ms())),
        &hub,
        &worker,
        &search,
        &stop,
        None,
    );
    STOP_AFTER_FIRST_TAIL.with(|armed| armed.set(false));
    worker.stop();
    let (_, absorbed) = outcome.unwrap();
    assert_eq!(absorbed, 0);
    assert!(stop.load(Ordering::SeqCst));
    assert!(
        ledger_dir(&ledgers, &targets[0].runtime).is_dir(),
        "the first runtime was tailed"
    );
    assert!(
        !ledger_dir(&ledgers, &targets[1].runtime).exists(),
        "the second runtime's tail must not start once the stop is raised"
    );
}

/// One store's projection holding one root session `id` of runtime
/// `runtime`, with one source cursor, read by `hub`'s partition `name`.
fn store_of_one_session(id: &str, runtime: &str) -> Store {
    use rosetta_core::IngestOp;
    use rosetta_core::rows::{ProjectRow, RuntimeRow, SessionRole, SessionRow, StreamState};
    let mut store = Store::open_in_memory().unwrap();
    store
        .apply(&rosetta_store::Batch {
            ops: vec![
                IngestOp::Runtime(RuntimeRow {
                    id: runtime.into(),
                    kind: "claude-code".into(),
                    data_root: format!("/w/{runtime}"),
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
                    id: format!("p-{id}"),
                    name: "p".into(),
                    root_paths: vec![format!("/w/p-{id}")],
                    git_repo: None,
                }),
                IngestOp::SessionMeta(SessionRow {
                    id: id.into(),
                    native_session_id: format!("native-{id}"),
                    runtime_id: runtime.into(),
                    project_id: Some(format!("p-{id}")),
                    cwd: Some(format!("/w/p-{id}")),
                    parent_session_id: None,
                    delegation: None,
                    root_session_id: id.into(),
                    role: SessionRole::Main,
                    title: Some("t".into()),
                    summary: None,
                    started_at: 10,
                    updated_at: 10,
                    activity: None,
                    stream_state: StreamState::Indexed,
                }),
            ],
            checkpoints: vec![rosetta_store::CheckpointUpdate {
                runtime_id: runtime.into(),
                stream: "transcript".into(),
                path: format!("p/{id}.jsonl"),
                session_id: Some(id.into()),
                expected: None,
                next: "blob-v0".into(),
                updated_at: Some(1),
            }],
            source: None,
        })
        .unwrap();
    store
}

/// Land one message row of session `id` with row effects armed, as the live
/// loop lands an appended line.
fn land_live_row(store: &mut Store, id: &str, runtime: &str) {
    use rosetta_core::IngestOp;
    use rosetta_core::rows::{MessageKind, MessageRow};
    store.observe_effects();
    let cursor = queries::cursor_state(store.conn(), runtime, &format!("p/{id}.jsonl"))
        .unwrap()
        .unwrap()
        .id;
    let row = MessageRow {
        timeline_id: format!("m-{id}"),
        session_id: id.into(),
        ordinal: 0,
        kind: MessageKind::User,
        subtype: None,
        uuid: None,
        parent_uuid: None,
        ts: Some(20),
        model: None,
        effort: None,
        content: Some("hello".into()),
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
    };
    store
        .apply(&rosetta_store::Batch {
            ops: IngestOp::project_message(row),
            checkpoints: vec![],
            source: Some(rosetta_store::SourceWrite {
                cursor_id: cursor,
                session_id: id.into(),
                generation: 0,
                first_sequence: 0,
                mode: rosetta_store::SourceMode::Append,
            }),
        })
        .unwrap();
}

/// Two stores, each on its own writer: the second store's live row reaches
/// the reader of its session, its barrier too, and nothing makes a partition
/// of the home store, so the library counts each store once. Every hub call
/// an engine reaches (the warm passes, the live absorb, the flips' absorb and
/// their invalidation) is made in the store's own name.
#[test]
fn a_second_store_live_row_reaches_its_reader_and_the_library_counts_each_store_once() {
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    hub.set_stores(vec!["alpha".into(), "beta".into()]);
    // Each store warms on a writer thread of its own, before the transport.
    let warmed = |name: &'static str, id: &'static str, runtime: &'static str| {
        let hub = hub.clone();
        std::thread::spawn(move || {
            let _serving = named::serve_as(name);
            let mut store = store_of_one_session(id, runtime);
            named::warm(&hub, store.conn()).unwrap();
            store.drain_effects();
            store.drain_meta_effects();
            store
        })
    };
    let (alpha, beta) = (warmed("alpha", "a1", "rt-a"), warmed("beta", "b1", "rt-b"));
    let (_alpha, mut beta) = (alpha.join().unwrap(), beta.join().unwrap());
    let library = hub.library_revision();
    assert!(library.is_some());
    let (reader, _) = hub.subscribe_session("b1", now_ms());
    let delivered = {
        let hub = hub.clone();
        std::thread::spawn(move || {
            let _beta = named::serve_as("beta");
            land_live_row(&mut beta, "b1", "rt-b");
            let fanned = absorb_effects(&mut beta, &hub).unwrap();
            let mut seen = Vec::new();
            while let Some(item) = reader.try_recv() {
                seen.push(matches!(item, HubItem::Mutation { .. }));
            }
            // The flips' absorb: the hub as their fanout, with the session's
            // barrier raised in beta's name.
            crate::engine::absorb_around(&mut beta, hub.as_ref(), &["b1".to_string()], now_ms())
                .unwrap();
            named::rewarm(&hub, beta.conn()).unwrap();
            while let Some(item) = reader.try_recv() {
                seen.push(matches!(item, HubItem::Mutation { .. }));
            }
            (fanned, seen)
        })
        .join()
        .unwrap()
    };
    let (fanned, seen) = delivered;
    assert!(fanned > 0, "the live row fans out");
    assert_eq!(
        seen.first(),
        Some(&true),
        "the reader is delivered its row: {seen:?}"
    );
    assert!(
        seen.contains(&false),
        "the barrier reaches the reader: {seen:?}"
    );
    assert_eq!(hub.owner("a1").as_deref(), Some("alpha"));
    assert_eq!(hub.owner("b1").as_deref(), Some("beta"));
    assert_eq!(hub.owned_count(rosetta_server::HOME_STORE), 0);
    let listed = hub.sessions();
    assert_eq!(
        listed.iter().filter(|session| session.id == "b1").count(),
        1
    );
    assert_eq!(listed.len(), 2);
    assert_eq!(
        hub.library_revision(),
        library,
        "a live row and a rewarm in the store's own partition leave the library's sum as it was"
    );
}
