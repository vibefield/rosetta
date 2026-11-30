//! The disk cold engine's watcher-hint drain under a selection: a hinted
//! known source is rechecked against its name and its selection before it is
//! streamed, a directory hint nominates only the sources below it that
//! changed, and a hint on a path no roster entry covers starts an inventory
//! only where the last inventory would read a source there.
//!
//! The agent here is written in the test. A session is one transcript,
//! `sessions/<dir>/<id>.jsonl`, where `<dir>` is its working folder with `/`
//! written `+`; every transcript opens with a record that names its session
//! and its working folder, and the last such record in its head is the one
//! that counts.

use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;

use super::*;

use rosetta_adapter_support::{
    FileStat, FolderIndex, GroundTruthDoc, LineOutcome, NamedPath, NormalizeCtx, ProjectTakeIn,
    SkimResult, StreamDriver,
};
use rosetta_capture::ScriptedEvents;
use rosetta_core::rows::{MessageKind, MessageRow};
use rosetta_core::{IngestOp, ids};
use rosetta_pipeline::{
    ColdLane, CwdExclusions, EffectiveSelection, FilterSet, Selections, SourceFilters,
};
use rosetta_search::Fts5SidecarSearch;
use rosetta_server::HubConfig;
use serde_json::{Value, json};

const KIND: &str = "named";
const DATA_ROOT: &str = "~/.named";

fn layout() -> &'static GroundTruthDoc {
    static LAYOUT: OnceLock<GroundTruthDoc> = OnceLock::new();
    LAYOUT.get_or_init(|| {
        GroundTruthDoc::parse(
            r#"{"agent":"named","data_root":"~/.named","streams":[
                {"id":"main","glob":"sessions/*/*.jsonl","file_format":"jsonl",
                 "discipline":"append_only","evidence":"fixture"}]}"#,
        )
        .unwrap()
    })
}

/// The agent whose paths name their sessions and, by their folder, the
/// working folder each session ran in.
struct Named;

static NAMED: Named = Named;

impl AgentAdapter for Named {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn layout(&self) -> &GroundTruthDoc {
        layout()
    }

    fn stream_driver(&self, stream_id: &str) -> Option<StreamDriver> {
        (stream_id == "main").then_some(StreamDriver::JsonLines)
    }

    fn normalizer_version(&self) -> u32 {
        1
    }

    fn skim(&self, _stream_id: &str, _stat: &FileStat, head: &[u8], _tail: &[u8]) -> SkimResult {
        let Some(record) = head
            .split(|byte| *byte == b'\n')
            .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
            .rfind(|record| record["type"] == "meta")
        else {
            return SkimResult::default();
        };
        let text = |key: &str| record[key].as_str().map(str::to_owned);
        SkimResult {
            session_id: text("session"),
            cwd: text("cwd"),
            started_at: Some(1_000),
            updated_at: Some(2_000),
            ..SkimResult::default()
        }
    }

    fn ingest_line(&self, ctx: &mut NormalizeCtx, _stream_id: &str, line: &[u8]) -> LineOutcome {
        let Ok(record) = serde_json::from_slice::<Value>(line) else {
            return LineOutcome::parsed(Vec::new());
        };
        if record["type"] != "message" {
            return LineOutcome::parsed(Vec::new());
        }
        let native = record["id"].as_str().unwrap_or_default().to_owned();
        LineOutcome::parsed(IngestOp::project_message(MessageRow {
            timeline_id: ids::timeline_id(&ctx.session_id, &native),
            session_id: ctx.session_id.clone(),
            ordinal: ctx.take_ordinal(),
            kind: MessageKind::User,
            subtype: None,
            uuid: Some(native),
            parent_uuid: None,
            ts: None,
            model: None,
            effort: None,
            content: record["body"].as_str().map(str::to_owned),
            tool: None,
            attachments: Vec::new(),
            citations: Vec::new(),
            group: None,
            response: None,
            block_index: None,
            branch_tool_id: None,
            usage: None,
            agent_version: None,
            src_cursor: ctx.src_cursor,
            src_offset: ctx.src_offset,
        }))
    }

    fn named_path(&self, relative_path: &str) -> Option<NamedPath> {
        let ["sessions", _, file] = relative_path.split('/').collect::<Vec<_>>()[..] else {
            return None;
        };
        let id = file.strip_suffix(".jsonl")?;
        Some(NamedPath {
            owner: id.to_owned(),
            session: Some(id.to_owned()),
            confirm: false,
        })
    }

    fn project_take_in(&self) -> ProjectTakeIn {
        ProjectTakeIn::Names
    }

    fn folder_of_path(&self, relative_path: &str, _index: &FolderIndex) -> Option<String> {
        let dir = relative_path.strip_prefix("sessions/")?.split('/').next()?;
        Some(dir.replace('+', "/"))
    }
}

fn dir(cwd: &str) -> String {
    cwd.replace('/', "+")
}

fn lines(records: &[Value]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for record in records {
        serde_json::to_writer(&mut bytes, record).unwrap();
        bytes.push(b'\n');
    }
    bytes
}

fn message(native: &str, n: u32) -> Value {
    json!({"type": "message", "id": format!("{native}-{n}"), "body": format!("{native} says {n}")})
}

fn filter(projects: &[&str], sessions: &[&str]) -> FilterSet {
    FilterSet {
        projects: CwdExclusions::new(projects.iter().map(|path| (*path).to_owned())).unwrap(),
        sessions: sessions.iter().map(|id| (*id).to_owned()).collect(),
    }
}

/// A source that takes in `sessions` by id and leaves out `left_out`
/// folders: a selection that opens only chosen sessions.
fn taking_in(sessions: &[&str], left_out: &[&str]) -> EffectiveSelection {
    EffectiveSelection {
        own: SourceFilters {
            include: Some(filter(&[], sessions)),
            exclude: filter(left_out, &[]),
        },
        shadowed_by: Vec::new(),
        root_read_whole: false,
    }
}

fn changed(paths: &[&str]) -> Box<dyn SourceEvents> {
    let mut events = ScriptedEvents::default();
    for relative in paths {
        events.push_changed(relative);
    }
    Box::new(events)
}

/// One data root written by the test, its store, and one runtime's backfill
/// entry after its inventory, as the disk cold engine holds it before its
/// loop: every rostered source is queued in the starter lane.
struct World {
    home: tempfile::TempDir,
    root: PathBuf,
    runtime: RuntimeRow,
    store: Store,
    instrument: Arc<Instrument>,
    opts: IngestOptions,
}

impl World {
    fn new(selection: EffectiveSelection) -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".named");
        std::fs::create_dir_all(&root).unwrap();
        let runtime = RuntimeRow {
            id: ids::runtime_id(KIND, DATA_ROOT),
            kind: KIND.into(),
            data_root: DATA_ROOT.into(),
            enabled: true,
            account: None,
            config: None,
            skills: None,
            versions_seen: None,
            discovered_at: 0,
            label: None,
            provenance: Default::default(),
        };
        let opts = IngestOptions {
            audit_files_per_run: 0,
            selections: Some(Arc::new(
                [(runtime.id.clone(), Arc::new(selection))]
                    .into_iter()
                    .collect::<Selections>(),
            )),
            ..IngestOptions::default()
        };
        assert!(
            opts.exclude_cwds.is_empty(),
            "no folder list of the daemon's own"
        );
        Self {
            home,
            root,
            runtime,
            store: Store::open_in_memory().unwrap(),
            instrument: Arc::new(Instrument::new()),
            opts,
        }
    }

    /// A session's transcript, at the path its id and working folder name.
    fn session(&self, native: &str, cwd: &str) -> String {
        let relative = format!("sessions/{}/{native}.jsonl", dir(cwd));
        let path = self.root.join(&relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            lines(&[
                json!({"type": "meta", "session": native, "cwd": cwd}),
                message(native, 1),
            ]),
        )
        .unwrap();
        relative
    }

    fn append(&self, relative: &str, records: &[Value]) {
        let path = self.root.join(relative);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend(lines(records));
        std::fs::write(path, bytes).unwrap();
    }

    fn id(&self, native: &str) -> String {
        ids::session_id(&self.runtime.id, native)
    }

    /// The inventory under the world's selection, and the engine and backfill
    /// entry a disk cold start builds from it.
    fn start(&mut self, events: Box<dyn SourceEvents>) -> (ColdEngine, Vec<BackfillRuntime>) {
        let (meta, roster) = rosetta_pipeline::meta_ingest_into(
            &NAMED,
            &self.runtime,
            &self.root,
            &mut self.store,
            &self.opts,
            &self.instrument,
            None,
        )
        .unwrap();
        assert!(!roster.is_empty(), "the inventory rostered a source");
        let engine = ColdEngine::new(vec![roster.clone()], &BTreeMap::new(), None, Instant::now());
        let entry = BackfillRuntime {
            adapter: &NAMED,
            runtime: self.runtime.clone(),
            name: KIND.into(),
            root: self.root.clone(),
            discovery_truncated: false,
            events,
            ledger: None,
            meta,
            roster,
            stream: rosetta_pipeline::StreamReport::default(),
            stream_meter: StreamMeter::new(&self.instrument),
        };
        (engine, vec![entry])
    }

    /// One drain of the hints, as the cold loop runs it between passes.
    /// Returns how many metadata batches it applied: one per inventory the
    /// drain took.
    fn drain(&mut self, engine: &mut ColdEngine, backfills: &mut Vec<BackfillRuntime>) -> u64 {
        let hub = Hub::new(HubConfig::default(), 1);
        let health = DaemonHealth::new(now_ms());
        let search = rosetta_search::Fts5SearchWorker::start_paused(Fts5SidecarSearch::new(
            self.home.path().join("projection.sqlite"),
        ));
        let boost = BoostLedger::new();
        let stop = AtomicBool::new(false);
        let before = self.instrument.snapshot();
        let mut cx = ColdCx {
            control: None,
            store: &mut self.store,
            hub: &hub,
            health: &health,
            search_worker: &search,
            instrument: &self.instrument,
            boost: &boost,
            stop: &stop,
            opts: &self.opts,
            sliced: &self.opts,
            audit_free: &self.opts,
            backfills,
        };
        let drained = engine.drain_hints(&mut cx, false);
        search.stop();
        drained.unwrap();
        self.instrument
            .snapshot()
            .delta_since(&before)
            .get(Metric::BatchesApplied)
    }
}

/// Every queued task, in the order the cold loop would pop it.
fn queued(engine: &mut ColdEngine) -> Vec<(ColdLane, String)> {
    std::iter::from_fn(|| engine.schedule.pop())
        .map(|(lane, _, file)| (lane, file.relative_path))
        .collect()
}

/// A selection that takes sessions in by id, with no folder list of the
/// daemon's own, still rechecks a known source a hint names before it is
/// streamed: a transcript whose new lines say it now runs in a folder the
/// source leaves out is retired, not moved to the live lane.
#[test]
fn a_hinted_known_source_is_rechecked_under_a_selection() {
    let mut w = World::new(taking_in(&["keep", "near"], &["/w/b"]));
    let keep = w.session("keep", "/w/a");
    let near = w.session("near", "/w/a");
    let (mut engine, mut backfills) = w.start(changed(&[&keep]));
    w.append(
        &keep,
        &[
            json!({"type": "meta", "session": "keep", "cwd": "/w/b"}),
            message("keep", 2),
        ],
    );

    let inventories = w.drain(&mut engine, &mut backfills);

    assert_eq!(inventories, 0, "the recheck takes no inventory");
    assert!(
        backfills[0]
            .roster
            .iter()
            .all(|file| file.session_id != w.id("keep")),
        "the moved source leaves the roster"
    );
    assert_eq!(
        queued(&mut engine),
        [(ColdLane::Starter, near)],
        "the moved source is not streamed"
    );
}

/// A directory hint under a selection goes through the mapping that compares
/// each source below it with what the roster recorded: a hint whose sources
/// did not change nominates nothing, so nothing jumps to the live lane.
#[test]
fn a_directory_hint_under_a_selection_nominates_only_what_changed() {
    let mut w = World::new(taking_in(&["keep", "near"], &[]));
    let keep = w.session("keep", "/w/a");
    let near = w.session("near", "/w/a");
    let folder = format!("sessions/{}", dir("/w/a"));
    let (mut engine, mut backfills) = w.start(changed(&[&folder]));

    let inventories = w.drain(&mut engine, &mut backfills);

    assert_eq!(inventories, 0);
    let mut queued = queued(&mut engine);
    queued.sort_by(|left, right| left.1.cmp(&right.1));
    assert_eq!(
        queued,
        [(ColdLane::Starter, keep), (ColdLane::Starter, near)],
        "unchanged sources stay where they were queued"
    );
}

/// A hint on a path no roster entry covers starts an inventory only where
/// the last inventory would read a source there. A new transcript of a
/// session the source does not name starts none; one of a session it names
/// does, and is queued live.
#[test]
fn a_hint_on_an_unrostered_path_starts_an_inventory_only_where_one_would_read() {
    let mut w = World::new(taking_in(&["keep", "later"], &[]));
    let keep = w.session("keep", "/w/a");
    let fresh = format!("sessions/{}/fresh.jsonl", dir("/w/b"));
    let (mut engine, mut backfills) = w.start(changed(&[&fresh]));
    assert_eq!(w.session("fresh", "/w/b"), fresh);

    let inventories = w.drain(&mut engine, &mut backfills);
    assert_eq!(
        inventories, 0,
        "a path the names do not admit starts no inventory"
    );

    let later = w.session("later", "/w/c");
    backfills[0].events = changed(&[&later]);
    let inventories = w.drain(&mut engine, &mut backfills);
    assert_eq!(inventories, 1, "a path the names admit starts one");
    assert_eq!(
        queued(&mut engine),
        [(ColdLane::Live, later), (ColdLane::Starter, keep)],
    );
}
