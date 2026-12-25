//! One runtime's home, index and ledger, for the tests of files nobody could
//! read: its files are written, locked and opened, and it is ingested whole
//! or followed by a runner.
//!
//! A test that takes a file's or a folder's permissions away is skipped where
//! that stops nobody (root).

// Each test binary uses its own part of it.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rosetta_adapter_support::AgentAdapter;
use rosetta_capture::{Ledger, LedgerEntry, SourceEvent, SourceEvents, scan_ledger, walk_pruned};
use rosetta_core::ids;
use rosetta_core::rows::{RuntimeRow, StreamState};
use rosetta_pipeline::{
    CwdExclusions, EffectiveSelection, FilterSet, IngestOptions, Instrument, LiveOptions,
    LiveRunner, MetaReport, Selections, SessionFile, SourceFilters, meta_ingest_into,
    stream_backfill_into,
};
use rosetta_store::{Store, queries};
use serde_json::json;
use tempfile::TempDir;

pub fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Take the permissions of `path` away; false, and said, where this process
/// reads it all the same.
pub fn lock(path: &Path) -> bool {
    set_mode(path, 0o000);
    let locked = std::fs::File::open(path).is_err();
    if !locked {
        eprintln!("skipped: this process reads a file of mode 000 (it runs as root)");
    }
    locked
}

pub fn unlock(path: &Path) {
    set_mode(path, 0o600);
}

/// Watcher hints a test raises while its runner holds the other end.
#[derive(Debug, Clone, Default)]
pub struct Hints(pub Arc<Mutex<VecDeque<String>>>);

impl SourceEvents for Hints {
    fn next_event(&mut self, _timeout: Duration) -> Option<SourceEvent> {
        self.0.lock().unwrap().pop_front().map(SourceEvent::Changed)
    }
}

pub struct World {
    _dir: TempDir,
    pub adapter: &'static dyn AgentAdapter,
    pub root: PathBuf,
    pub archive: PathBuf,
    pub runtime: RuntimeRow,
    pub store: Store,
    pub opts: IngestOptions,
    pub instrument: Instrument,
    /// What the last [`World::ingest`] rostered.
    pub roster: Vec<SessionFile>,
}

impl World {
    pub fn new(adapter: &'static dyn AgentAdapter) -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("native");
        std::fs::create_dir_all(&root).unwrap();
        let data_root = adapter.layout().data_root.clone();
        Self {
            root,
            archive: dir.path().join("ledger"),
            _dir: dir,
            adapter,
            runtime: RuntimeRow {
                id: ids::runtime_id(adapter.kind(), &data_root),
                kind: adapter.kind().into(),
                data_root,
                enabled: true,
                account: None,
                config: None,
                skills: None,
                versions_seen: None,
                discovered_at: 0,
                label: None,
                provenance: Default::default(),
            },
            store: Store::open_in_memory().unwrap(),
            opts: IngestOptions {
                audit_files_per_run: 0,
                ..IngestOptions::default()
            },
            instrument: Instrument::new(),
            roster: Vec::new(),
        }
    }

    pub fn write(&self, relative: &str, bytes: &[u8]) -> PathBuf {
        let path = self.root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        path
    }

    /// The metadata phase alone.
    pub fn skim(&mut self) -> (MetaReport, Vec<SessionFile>) {
        let mut ledger = Ledger::open(&self.archive).unwrap();
        let skimmed = meta_ingest_into(
            self.adapter,
            &self.runtime,
            &self.root,
            &mut self.store,
            &self.opts,
            &self.instrument,
            Some(&mut ledger),
        )
        .unwrap();
        ledger.flush().unwrap();
        skimmed
    }

    /// The metadata phase, then every source it rostered read to its end.
    pub fn ingest(&mut self) -> MetaReport {
        let (meta, files) = self.skim();
        let mut ledger = Ledger::open(&self.archive).unwrap();
        stream_backfill_into(
            self.adapter,
            &self.runtime,
            &self.root,
            &mut self.store,
            &files,
            &self.opts,
            &self.instrument,
            Some(&mut ledger),
        )
        .unwrap();
        ledger.flush().unwrap();
        self.roster = files;
        meta
    }

    /// A daemon's runner, its inventory taken now.
    pub fn runner(&mut self, polls: bool, hints: &Hints) -> LiveRunner<'static> {
        LiveRunner::start_with_ledger(
            self.adapter,
            self.runtime.clone(),
            self.root.clone(),
            Box::new(hints.clone()),
            &mut self.store,
            self.opts.clone(),
            LiveOptions {
                tick: Duration::ZERO,
                poll_interval: Duration::from_secs(if polls { 0 } else { 3_600 }),
                max_coalesced: 16,
            },
            Some(Ledger::open(&self.archive).unwrap()),
            &self.instrument,
        )
        .unwrap()
    }

    pub fn catch_up(&mut self, runner: &mut LiveRunner<'_>) {
        runner.catch_up(&mut self.store, &self.instrument).unwrap();
    }

    pub fn tick(&mut self, runner: &mut LiveRunner<'_>) {
        runner.tick(&mut self.store, &self.instrument).unwrap();
    }

    pub fn state(&self, native: &str) -> Option<StreamState> {
        let id = ids::session_id(&self.runtime.id, native);
        queries::session(self.store.conn(), &id)
            .unwrap()
            .map(|session| session.stream_state)
    }

    pub fn cwd(&self, native: &str) -> Option<String> {
        let id = ids::session_id(&self.runtime.id, native);
        let session = queries::session(self.store.conn(), &id).unwrap();
        session.and_then(|session| session.cwd)
    }

    /// A second start of the daemon: what it catches up of the sources it
    /// knows, before it takes any inventory.
    pub fn first_tail(&mut self) {
        let layout = self.adapter.layout();
        let census = walk_pruned(
            &self.root,
            1_000,
            |_| true,
            |path| layout.matching_stream(path).is_some(),
        )
        .unwrap()
        .files;
        let paths = LiveRunner::first_tail_paths(self.adapter, &census, 16);
        let known =
            queries::known_sources(self.store.conn(), &self.runtime.id, &paths, false).unwrap();
        LiveRunner::from_known_sources(
            self.adapter,
            self.runtime.clone(),
            self.root.clone(),
            Box::new(Hints::default()),
            known,
            &census,
            self.opts.clone(),
            LiveOptions::default(),
            Some(Ledger::open(&self.archive).unwrap()),
            &self.instrument,
        )
        .unwrap()
        .catch_up(&mut self.store, &self.instrument)
        .unwrap();
    }

    pub fn texts(&self, native: &str) -> Vec<String> {
        self.store
            .conn()
            .prepare(
                "SELECT COALESCE(content, '') FROM message WHERE session_id = ?1 ORDER BY ordinal",
            )
            .unwrap()
            .query_map([ids::session_id(&self.runtime.id, native)], |row| {
                row.get(0)
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// Every raw record the ledger holds.
    pub fn ledgered(&self) -> Vec<String> {
        scan_ledger(&self.archive)
            .unwrap()
            .entries
            .into_iter()
            .filter_map(|entry| match entry {
                LedgerEntry::Raw { payload, .. } => Some(String::from_utf8(payload).unwrap()),
                _ => None,
            })
            .collect()
    }

    pub fn ledger_says(&self, words: &str) -> bool {
        self.ledgered().iter().any(|record| record.contains(words))
    }

    /// `threads` rows, as a state database holds them, that name each
    /// thread's transcript.
    pub fn select(&self, threads: &[(&str, &Path)]) {
        let db = rusqlite::Connection::open(self.root.join("state_5.sqlite")).unwrap();
        db.execute_batch(THREADS).unwrap();
        for (id, path) in threads {
            db.execute(
                "INSERT INTO threads VALUES (?1, ?2, '/w/app', '0.167.2', 1, 2, 'paginated')",
                [*id, path.to_str().unwrap()],
            )
            .unwrap();
        }
    }
}

pub const THREADS: &str = "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, cwd TEXT, \
     cli_version TEXT, created_at INTEGER, updated_at INTEGER, history_mode TEXT);";

pub fn line(value: serde_json::Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(&value).unwrap();
    bytes.push(b'\n');
    bytes
}

pub fn rollout_path(thread: &str) -> String {
    format!("sessions/2026/11/01/rollout-2026-11-01T12-00-00-{thread}.jsonl")
}

/// A Codex rollout's opening record: the folder it ran in, the thread that
/// spawned it, and the rollout it continues with the record index and the
/// byte offset it continues it from.
pub fn header(
    thread: &str,
    cwd: &str,
    parent: Option<&str>,
    base: Option<(&str, u64, usize)>,
) -> Vec<u8> {
    let mut payload = json!({
        "id": thread, "timestamp": "2026-11-01T12:00:00Z", "cwd": cwd,
        "originator": "codex_cli", "cli_version": "0.167.2", "source": "cli",
        "model_provider": "openai", "history_mode": "paginated"});
    if let Some(parent) = parent {
        payload["parent_thread_id"] = json!(parent);
    }
    if let Some((thread, end, offset)) = base {
        payload["history_base"] = json!({
            "thread_id": thread, "end_ordinal_exclusive": end, "end_byte_offset": offset});
    }
    line(json!({
        "timestamp": "2026-11-01T12:00:00Z", "ordinal": base.map_or(0, |base| base.1),
        "type": "session_meta", "payload": payload}))
}

pub fn message(ordinal: u64, text: &str) -> Vec<u8> {
    line(json!({
        "timestamp": "2026-11-01T12:00:01Z", "ordinal": ordinal, "type": "response_item",
        "payload": {"type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": text}]}}))
}

/// `child` continues the whole of `base`. Returns the two paths.
pub fn continued(world: &World) -> (PathBuf, PathBuf) {
    let words = [
        header("base", "/w/app", None, None),
        message(1, "first"),
        message(2, "second"),
    ]
    .concat();
    let base = world.write(&rollout_path("base"), &words);
    let child = [
        header("child", "/w/app", None, Some(("base", 3, words.len()))),
        message(4, "child own"),
    ]
    .concat();
    (base, world.write(&rollout_path("child"), &child))
}

pub const CONTINUED: [&str; 3] = ["first", "second", "child own"];

/// One runtime's selection: `native` alone, or everything but `folder`.
pub fn selecting(world: &World, own: SourceFilters) -> Arc<Selections> {
    let selection = EffectiveSelection {
        own,
        shadowed_by: Vec::new(),
        root_read_whole: false,
    };
    Arc::new(
        [(world.runtime.id.clone(), Arc::new(selection))]
            .into_iter()
            .collect(),
    )
}

pub fn taking_in(world: &World, native: &str) -> Arc<Selections> {
    let include = Some(FilterSet {
        projects: CwdExclusions::default(),
        sessions: [native.to_owned()].into_iter().collect(),
    });
    let exclude = FilterSet::default();
    selecting(world, SourceFilters { include, exclude })
}

pub const GROK_SESSION: &str = "01a03752-db6d-7210-a3d4-672b775ae289";
pub const GROK_FOLDER: &str = "%2Fprivate%2Ftmp%2Frosetta-farm%2Ftool-use%2Fproject";

/// The ground-truth Grok conversation: its transcript and its summary.
pub fn grok(world: &World) -> [PathBuf; 2] {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
        "../../groundtruth/grok/fixtures/1.0.5/tool-use/grok-home/sessions/\
         {GROK_FOLDER}/{GROK_SESSION}"
    ));
    ["updates.jsonl", "summary.json"].map(|file| {
        world.write(
            &format!("sessions/{GROK_FOLDER}/{GROK_SESSION}/{file}"),
            &std::fs::read(fixture.join(file)).unwrap(),
        )
    })
}

/// A database `name` as a writer that was killed leaves it: its rollback
/// journal holds a change nobody finished, which only a writer takes back.
/// It opens, and cannot be read, for root as well.
pub fn left_mid_change(world: &World, name: &str) {
    let scratch = TempDir::new().unwrap();
    let writer = rusqlite::Connection::open(scratch.path().join("live.db")).unwrap();
    writer
        .execute_batch("PRAGMA cache_size = 1; CREATE TABLE more (text TEXT); BEGIN;")
        .unwrap();
    for _ in 0..64 {
        let page = "x".repeat(4_000);
        writer
            .execute("INSERT INTO more VALUES (?1)", [page])
            .unwrap();
    }
    for of in ["", "-journal"] {
        let from = scratch.path().join(format!("live.db{of}"));
        std::fs::copy(from, world.root.join(format!("{name}{of}"))).unwrap();
    }
}

pub fn append(path: &Path, bytes: &[u8]) {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(bytes).unwrap();
}

/// One record of a Claude Code conversation, or of its subagent `agent`.
pub fn claude(session: &str, agent: Option<&str>, minute: u32, cwd: &str, text: &str) -> Vec<u8> {
    let mut record = json!({
        "type": "user", "sessionId": session, "isSidechain": agent.is_some(),
        "uuid": format!("{session}-{}-{minute}", agent.unwrap_or("main")), "parentUuid": null,
        "timestamp": format!("2026-12-20T10:{minute:02}:00.000Z"), "cwd": cwd,
        "version": "2.1.350", "gitBranch": "main", "userType": "external",
        "message": {"role": "user", "content": text}});
    if let Some(agent) = agent {
        record["agentId"] = json!(agent);
    }
    line(record)
}

/// `origin` ran a subagent `a1`, and `fork`, a fork of it, went on with that
/// subagent: the fork's transcript of `a1` is a part of its own ([`OWN_PART`])
/// that opens with the origin's records. Returns its path.
pub fn forked(world: &World) -> PathBuf {
    let of = |session: &str, file: &str| format!("projects/-w-app/{session}/subagents/{file}");
    for (minute, session) in [(1, "origin"), (11, "fork")] {
        let words = claude(session, None, minute, "/w/app", &format!("{session} main"));
        world.write(&format!("projects/-w-app/{session}.jsonl"), &words);
        world.write(
            &of(session, "agent-a1.meta.json"),
            &line(json!({"agentType": "Explore", "description": "look"})),
        );
    }
    let before = claude("origin", Some("a1"), 2, "/w/app", "origin agent");
    let after = claude("fork", Some("a1"), 12, "/w/app", "fork agent");
    world.write(&of("origin", "agent-a1.jsonl"), &before);
    world.write(&of("fork", "agent-a1.jsonl"), &[before, after].concat())
}

/// The native id the fork's own part of `a1` is told apart by.
pub const OWN_PART: &str = "fork/a1";
