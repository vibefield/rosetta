//! Source filters in the live lane: after its inventory a runner opens only
//! what its selection's pick named, its first tail at a warm start reads
//! only the sessions a pass under the selection would open, and a new
//! selection is taken in without a restart.
//!
//! The agent here is written in the test. A session is one transcript,
//! `sessions/<dir>/<id>.jsonl`, where `<dir>` is its working folder with `/`
//! written `+`; a child's transcript sits in its parent's folder,
//! `sessions/<dir>/<parent>/<child>.jsonl`. Every transcript opens with a
//! record that names its session and its working folder. One variant of the
//! agent says which working folder a path is in, so a source can take in a
//! project by name; the other cannot.
//!
//! "Never opened" is held by file modes: a file the runner must not open is
//! mode 000 while it runs, so any open of it fails the step. A superuser
//! opens such files, and there those cases hold only what the store shows.
#![cfg(unix)]

mod locked;

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rosetta_adapter_support::{
    AgentAdapter, FileStat, FolderIndex, GroundTruthDoc, LineOutcome, NamedPath, NormalizeCtx,
    ProjectTakeIn, SkimResult, StreamDriver,
};
use rosetta_capture::{Ledger, ScannedFile, ScriptedEvents, SourceEvent, scan_ledger};
use rosetta_core::rows::{MessageKind, MessageRow, RuntimeRow, StreamState};
use rosetta_core::{IngestOp, ids};
use rosetta_pipeline::live::Reselect;
use rosetta_pipeline::{
    CwdExclusions, EffectiveSelection, FilterSet, IngestOptions, Instrument, LiveOptions,
    LiveRunner, Metric, Selections, SessionFile, SourceFilters, discover, meta_ingest_into,
    meta_ingest_inventory_into, stream_backfill,
};
use rosetta_store::{Store, queries};
use serde_json::{Value, json};

const KIND: &str = "named";
const DATA_ROOT: &str = "~/.named";

fn layout() -> &'static GroundTruthDoc {
    static LAYOUT: OnceLock<GroundTruthDoc> = OnceLock::new();
    LAYOUT.get_or_init(|| {
        GroundTruthDoc::parse(
            r#"{"agent":"named","data_root":"~/.named","streams":[
                {"id":"main","glob":"sessions/*/*.jsonl","file_format":"jsonl",
                 "discipline":"append_only","evidence":"fixture"},
                {"id":"child","glob":"sessions/*/*/*.jsonl","file_format":"jsonl",
                 "discipline":"append_only","evidence":"fixture"}]}"#,
        )
        .unwrap()
    })
}

/// The agent whose paths name their sessions and, where `folders` holds, by
/// their folder the working folder each session ran in.
struct Named {
    folders: bool,
}

/// The agent that names its folders.
static NAMED: Named = Named { folders: true };

impl AgentAdapter for Named {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn layout(&self) -> &GroundTruthDoc {
        layout()
    }

    fn stream_driver(&self, stream_id: &str) -> Option<StreamDriver> {
        matches!(stream_id, "main" | "child").then_some(StreamDriver::JsonLines)
    }

    fn normalizer_version(&self) -> u32 {
        1
    }

    /// The last `meta` record the head holds says what the session is: a
    /// transcript can append one that names another working folder.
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
            parent_session_id: text("parent"),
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
        let parts: Vec<&str> = relative_path.split('/').collect();
        let (owner, session) = match parts.as_slice() {
            ["sessions", _, file] => {
                let id = file.strip_suffix(".jsonl")?;
                (id, id)
            }
            ["sessions", _, parent, file] => (*parent, file.strip_suffix(".jsonl")?),
            _ => return None,
        };
        Some(NamedPath {
            owner: owner.to_owned(),
            session: Some(session.to_owned()),
            confirm: false,
        })
    }

    fn project_take_in(&self) -> ProjectTakeIn {
        if self.folders {
            ProjectTakeIn::Names
        } else {
            ProjectTakeIn::None
        }
    }

    fn folder_of_path(&self, relative_path: &str, _index: &FolderIndex) -> Option<String> {
        if !self.folders {
            return None;
        }
        let dir = relative_path.strip_prefix("sessions/")?.split('/').next()?;
        Some(dir.replace('+', "/"))
    }
}

fn dir(cwd: &str) -> String {
    cwd.replace('/', "+")
}

/// One data root, written by the test, and one projection reading it.
struct World {
    adapter: &'static Named,
    home: tempfile::TempDir,
    root: PathBuf,
    runtime: RuntimeRow,
    store: Store,
    instrument: Instrument,
}

impl World {
    fn new() -> Self {
        Self::of(&NAMED)
    }

    fn of(adapter: &'static Named) -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".named");
        std::fs::create_dir_all(&root).unwrap();
        Self {
            adapter,
            home,
            root,
            runtime: RuntimeRow {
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
            },
            store: Store::open_in_memory().unwrap(),
            instrument: Instrument::new(),
        }
    }

    fn id(&self, native: &str) -> String {
        ids::session_id(&self.runtime.id, native)
    }

    /// A session's transcript, at the path its id and working folder name,
    /// with one message `<native>-1`.
    fn session(&self, native: &str, cwd: &str) -> String {
        let relative = format!("sessions/{}/{native}.jsonl", dir(cwd));
        self.write_new(
            &relative,
            &[
                json!({"type": "meta", "session": native, "cwd": cwd}),
                message(native, 1),
            ],
        );
        relative
    }

    /// A child's transcript, in its parent's folder.
    fn child(&self, native: &str, parent: &str, cwd: &str) -> String {
        let relative = format!("sessions/{}/{parent}/{native}.jsonl", dir(cwd));
        self.write_new(
            &relative,
            &[
                json!({"type": "meta", "session": native, "parent": parent}),
                message(native, 1),
            ],
        );
        relative
    }

    fn write_new(&self, relative: &str, records: &[Value]) {
        let path = self.root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, lines(records)).unwrap();
    }

    /// Append message `<native>-<n>` to a transcript, whatever its mode, and
    /// leave its mode as it was.
    fn append(&self, relative: &str, native: &str, n: u32) {
        let path = self.root.join(relative);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        set_mode(&path, 0o644);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend(lines(&[message(native, n)]));
        std::fs::write(&path, bytes).unwrap();
        set_mode(&path, mode);
    }

    /// Make a file unreadable: any open of it fails.
    fn lock(&self, relative: &str) {
        set_mode(&self.root.join(relative), 0o000);
    }

    /// The file can be read again. No pass so far met one that could not be.
    fn unlock(&self, relative: &str) {
        locked::none_met(&self.instrument).unwrap();
        set_mode(&self.root.join(relative), 0o644);
    }

    fn options(&self, selection: EffectiveSelection) -> IngestOptions {
        IngestOptions {
            audit_files_per_run: 0,
            selections: Some(Arc::new(
                [(self.runtime.id.clone(), Arc::new(selection))]
                    .into_iter()
                    .collect::<Selections>(),
            )),
            ..IngestOptions::default()
        }
    }

    /// A runner after a whole inventory under `opts`, watching `events`.
    fn runner(&mut self, opts: IngestOptions, events: ScriptedEvents) -> LiveRunner<'static> {
        LiveRunner::start(
            self.adapter,
            self.runtime.clone(),
            self.root.clone(),
            Box::new(events),
            &mut self.store,
            opts,
            quiet(),
            &self.instrument,
        )
        .unwrap()
    }

    /// The metadata phase and every source read to its end, with no
    /// selection: the state a daemon left behind when it stopped.
    fn import(&mut self) -> Vec<SessionFile> {
        let opts = plain();
        let (_, files) = meta_ingest_into(
            self.adapter,
            &self.runtime,
            &self.root,
            &mut self.store,
            &opts,
            &self.instrument,
            None,
        )
        .unwrap();
        stream_backfill(
            self.adapter,
            &self.runtime,
            &self.root,
            &mut self.store,
            &files,
            &opts,
            &self.instrument,
        )
        .unwrap();
        files
    }

    /// The names and stats discovery takes at a start.
    fn census(&self) -> Vec<ScannedFile> {
        discover(
            &[self.adapter],
            self.home.path(),
            &plain(),
            &Instrument::new(),
        )
        .unwrap()
        .remove(0)
        .inventory
    }

    /// A runner over the sources the projection holds among `paths`, before
    /// any inventory, as a warm start builds it, watching `events`.
    fn known_runner(
        &self,
        paths: &[&str],
        census: &[ScannedFile],
        opts: IngestOptions,
        events: ScriptedEvents,
    ) -> LiveRunner<'static> {
        let known =
            queries::known_sources(self.store.conn(), &self.runtime.id, paths, false).unwrap();
        assert_eq!(known.len(), paths.len(), "every path is known: {known:?}");
        LiveRunner::from_known_sources(
            self.adapter,
            self.runtime.clone(),
            self.root.clone(),
            Box::new(events),
            known,
            census,
            opts,
            quiet(),
            None,
            &self.instrument,
        )
        .unwrap()
    }

    /// Take the inventory as a warm start does after its first tail, hand
    /// it to the runner, and catch up.
    fn inventory_and_catch_up(
        &mut self,
        runner: &mut LiveRunner<'_>,
        census: &[ScannedFile],
        opts: &IngestOptions,
    ) {
        let (meta, roster) = meta_ingest_inventory_into(
            self.adapter,
            &self.runtime,
            &self.root,
            &mut self.store,
            census,
            false,
            opts,
            &self.instrument,
            runner.ledger_mut(),
        )
        .unwrap();
        runner.take_inventory(roster, meta.admission_sources);
        runner.catch_up(&mut self.store, &self.instrument).unwrap();
    }

    fn natives(&self) -> BTreeSet<String> {
        queries::all_sessions(self.store.conn())
            .unwrap()
            .into_iter()
            .map(|row| row.native_session_id)
            .collect()
    }

    /// The native ids of `native`'s messages, in order.
    fn messages(&self, native: &str) -> Vec<String> {
        self.store
            .conn()
            .prepare("SELECT uuid FROM message WHERE session_id = ?1 ORDER BY ordinal")
            .unwrap()
            .query_map([self.id(native)], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn checkpoint(&self, relative: &str) -> Option<String> {
        queries::cursor_state(self.store.conn(), &self.runtime.id, relative)
            .unwrap()
            .map(|cursor| cursor.checkpoint)
    }

    fn readiness(&self, native: &str) -> StreamState {
        queries::session(self.store.conn(), &self.id(native))
            .unwrap()
            .unwrap()
            .stream_state
    }
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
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

fn quiet() -> LiveOptions {
    LiveOptions {
        tick: Duration::ZERO,
        poll_interval: Duration::from_secs(3600),
        max_coalesced: 16,
    }
}

fn plain() -> IngestOptions {
    IngestOptions {
        audit_files_per_run: 0,
        ..IngestOptions::default()
    }
}

fn filter(projects: &[&str], sessions: &[&str]) -> FilterSet {
    FilterSet {
        projects: CwdExclusions::new(projects.iter().map(|path| (*path).to_owned())).unwrap(),
        sessions: sessions.iter().map(|id| (*id).to_owned()).collect(),
    }
}

fn source(include: Option<FilterSet>, exclude: FilterSet) -> EffectiveSelection {
    EffectiveSelection {
        own: SourceFilters { include, exclude },
        shadowed_by: Vec::new(),
        root_read_whole: false,
    }
}

fn taking_in(projects: &[&str], sessions: &[&str]) -> EffectiveSelection {
    source(Some(filter(projects, sessions)), FilterSet::default())
}

fn changed(paths: &[&str]) -> ScriptedEvents {
    ScriptedEvents::new(
        paths
            .iter()
            .map(|path| Some(SourceEvent::Changed((*path).to_owned()))),
    )
}

fn natives(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

/// A selected runner keeps a hint for a path no roster entry covers only
/// when its names admit the path. A hint on another session's transcript,
/// or on a new file of a session the source does not name, is ignored: it
/// opens nothing and starts no inventory.
#[test]
fn a_hint_on_a_path_the_pick_did_not_name_opens_nothing() {
    let mut w = World::new();
    w.session("keep", "/w/a");
    let other = w.session("other", "/w/b");
    w.lock(&other);
    let fresh = format!("sessions/{}/fresh.jsonl", dir("/w/b"));
    let mut runner = w.runner(
        w.options(taking_in(&[], &["keep"])),
        changed(&[other.as_str(), fresh.as_str()]),
    );
    assert_eq!(w.natives(), natives(&["keep"]));

    w.append(&other, "other", 2);
    w.write_new(
        &fresh,
        &[json!({"type": "meta", "session": "fresh", "cwd": "/w/b"})],
    );
    w.lock(&fresh);
    runner.tick(&mut w.store, &w.instrument).unwrap();

    let report = runner.report();
    assert_eq!(report.events, 2);
    assert_eq!(report.hints_ignored, 2, "both hints are ignored");
    assert_eq!(report.admissions, 0, "no inventory is taken for them");
    assert_eq!(w.natives(), natives(&["keep"]));
    w.unlock(&other);
    w.unlock(&fresh);
}

/// The stat poll of a selected runner looks only at what the pick named:
/// the other session's file and a new one beside it are not counted, not
/// compared with a cursor and not admitted.
#[test]
fn the_stat_poll_looks_only_at_what_the_pick_named() {
    let mut w = World::new();
    let keep = w.session("keep", "/w/a");
    let other = w.session("other", "/w/b");
    w.lock(&other);
    let mut runner = w.runner(
        w.options(taking_in(&[], &["keep"])),
        ScriptedEvents::default(),
    );
    let fresh = format!("sessions/{}/fresh.jsonl", dir("/w/b"));
    w.write_new(
        &fresh,
        &[json!({"type": "meta", "session": "fresh", "cwd": "/w/b"})],
    );
    w.lock(&fresh);
    w.append(&keep, "keep", 2);

    let before = w.instrument.snapshot();
    runner.catch_up(&mut w.store, &w.instrument).unwrap();
    let moved = w.instrument.snapshot().delta_since(&before);
    assert_eq!(moved.get(Metric::LivePollFiles), 1, "keep's file alone");
    assert_eq!(runner.report().admissions, 0);
    assert_eq!(w.messages("keep"), ["keep-1", "keep-2"]);
    assert_eq!(w.natives(), natives(&["keep"]));
    w.unlock(&other);
    w.unlock(&fresh);
}

/// A file that appears after the start, of a session the source names or in
/// a chosen session's tree, is admitted by its hint and read; the other
/// session's file is still never opened.
#[test]
fn a_new_file_of_a_chosen_session_is_admitted_and_read() {
    let mut w = World::new();
    w.session("keep", "/w/a");
    let other = w.session("other", "/w/b");
    w.lock(&other);
    let later = format!("sessions/{}/later.jsonl", dir("/w/c"));
    let kid = format!("sessions/{}/keep/kid.jsonl", dir("/w/a"));
    let mut runner = w.runner(
        w.options(taking_in(&[], &["keep", "later"])),
        changed(&[&later, &kid]),
    );
    assert_eq!(w.natives(), natives(&["keep"]), "later has no file yet");

    w.session("later", "/w/c");
    w.child("kid", "keep", "/w/a");
    runner.tick(&mut w.store, &w.instrument).unwrap();

    assert_eq!(runner.report().admissions, 1, "both hints, one inventory");
    assert_eq!(runner.report().hints_ignored, 0);
    assert_eq!(w.natives(), natives(&["keep", "kid", "later"]));
    assert_eq!(w.messages("later"), ["later-1"]);
    assert_eq!(w.messages("kid"), ["kid-1"]);
    w.unlock(&other);
}

/// A runtime the record does not name reads nothing live either: its hints
/// are ignored, its poll looks at nothing, and no inventory is taken.
#[test]
fn a_runtime_with_no_selection_opens_nothing_live() {
    let mut w = World::new();
    let keep = w.session("keep", "/w/a");
    w.lock(&keep);
    let mut opts = w.options(taking_in(&[], &["keep"]));
    let elsewhere: Selections = [(
        "another-runtime".to_owned(),
        Arc::new(taking_in(&[], &["keep"])),
    )]
    .into_iter()
    .collect();
    opts.selections = Some(Arc::new(elsewhere));
    let mut runner = w.runner(opts, changed(&[&keep]));

    let before = w.instrument.snapshot();
    runner.tick(&mut w.store, &w.instrument).unwrap();
    runner.catch_up(&mut w.store, &w.instrument).unwrap();
    let moved = w.instrument.snapshot().delta_since(&before);
    assert_eq!(runner.report().hints_ignored, 1);
    assert_eq!(runner.report().admissions, 0);
    assert_eq!(moved.get(Metric::LivePollFiles), 0);
    assert!(w.natives().is_empty());
    w.unlock(&keep);
}

/// A selection read whole, with no folder left out by the daemon's own
/// list, still rechecks a source a hint names before it is read: a
/// transcript whose new lines say it now runs in a folder the source leaves
/// out is not read further.
#[test]
fn a_source_whose_new_lines_leave_the_selection_is_not_read_further() {
    let mut w = World::new();
    let keep = w.session("keep", "/w/a");
    w.import();
    let opts = w.options(source(None, filter(&["/w/b"], &[])));
    assert!(opts.exclude_cwds.is_empty());
    let mut runner = w.runner(opts, changed(&[&keep]));
    assert_eq!(w.messages("keep"), ["keep-1"]);
    let read = runner.report().stream.files;
    let untouched = w.checkpoint(&keep);

    let mut bytes = std::fs::read(w.root.join(&keep)).unwrap();
    bytes.extend(lines(&[
        json!({"type": "meta", "session": "keep", "cwd": "/w/b"}),
        message("keep", 2),
    ]));
    std::fs::write(w.root.join(&keep), bytes).unwrap();
    runner.tick(&mut w.store, &w.instrument).unwrap();
    assert_eq!(
        runner.report().stream.files,
        read,
        "the moved source is not streamed"
    );
    assert_eq!(w.checkpoint(&keep), untouched);
    assert_eq!(w.messages("keep"), ["keep-1"]);
}

/// A write to a session a selection read whole leaves out by its id streams
/// nothing of it: the store keeps what it held, and reads it no further.
#[test]
fn a_write_to_a_session_a_whole_selection_leaves_out_streams_nothing() {
    let mut w = World::new();
    w.session("keep", "/w/a");
    let other = w.session("other", "/w/a");
    w.import();
    let opts = w.options(source(None, filter(&[], &["other"])));
    let mut runner = w.runner(opts, changed(&[&other]));
    w.append(&other, "other", 2);
    runner.tick(&mut w.store, &w.instrument).unwrap();
    assert_eq!(w.messages("other"), ["other-1"]);
    assert_eq!(w.natives(), natives(&["keep", "other"]));
}

/// A runner handed only an admitted roster takes one inventory before it
/// reads anything under a selection read whole, as under a folder list: the
/// roster of a pass with no selection still holds the session the selection
/// leaves out, and the inventory withholds it.
#[test]
fn a_runner_handed_a_roster_takes_one_inventory_before_reading_under_a_selection() {
    let mut w = World::new();
    let keep = w.session("keep", "/w/a");
    let other = w.session("other", "/w/a");
    let roster = w.import();
    w.append(&keep, "keep", 2);
    w.append(&other, "other", 2);
    let opts = w.options(source(None, filter(&[], &["other"])));
    assert!(opts.exclude_cwds.is_empty());
    let mut runner = LiveRunner::resume_from_roster(
        w.adapter,
        w.runtime.clone(),
        w.root.clone(),
        Box::new(changed(&[&keep, &other])),
        roster,
        opts,
        quiet(),
        None,
    );
    runner.tick(&mut w.store, &w.instrument).unwrap();
    assert_eq!(runner.report().admissions, 1, "the one inventory");
    assert_eq!(w.messages("keep"), ["keep-1", "keep-2"]);
    assert_eq!(
        w.messages("other"),
        ["other-1"],
        "withheld before it is read"
    );
}

/// A directory hint under a selection read whole goes through the mapping
/// that compares each source it covers with what the roster recorded, as
/// under a folder list: a hint whose sources did not change nominates
/// nothing, and nothing is read. With no selection, the same hint nominates
/// every source below, and they are read.
#[test]
fn a_directory_hint_under_a_selection_nominates_only_what_changed() {
    for whole in [false, true] {
        let mut w = World::new();
        w.session("keep", "/w/a");
        w.session("near", "/w/a");
        let opts = if whole {
            w.options(source(None, filter(&[], &["other"])))
        } else {
            plain()
        };
        let folder = format!("sessions/{}", dir("/w/a"));
        let mut runner = w.runner(opts, changed(&[&folder]));
        runner.tick(&mut w.store, &w.instrument).unwrap();
        let ignored = runner.report().hints_ignored;
        assert_eq!(ignored, u64::from(whole), "whole: {whole}");
        let read: &[&str] = if whole { &[] } else { &["keep-1"] };
        assert_eq!(w.messages("keep"), read, "whole: {whole}");
        assert_eq!(w.messages("near").len(), read.len(), "whole: {whole}");
    }
}

/// Before its inventory hands over, a warm runner under a selection has no
/// names, so it keeps no hint for a path no roster entry covers.
#[test]
fn a_selected_warm_runner_ignores_a_hint_before_its_inventory() {
    let mut w = World::new();
    let keep = w.session("keep", "/w/a");
    let other = w.session("other", "/w/b");
    w.import();
    let census = w.census();
    let opts = w.options(taking_in(&[], &["keep"]));
    let mut runner = w.known_runner(&[&keep], &census, opts, changed(&[&other]));
    w.append(&other, "other", 2);
    w.lock(&other);
    runner.tick(&mut w.store, &w.instrument).unwrap();
    w.unlock(&other);
    assert_eq!(runner.report().events, 1);
    assert_eq!(runner.report().hints_ignored, 1);
    assert_eq!(w.messages("other"), ["other-1"]);
}

/// One working copy of the store and its ledger for a run of a runner.
struct Run {
    _dir: tempfile::TempDir,
    ledger_dir: PathBuf,
    store: Store,
    instrument: Instrument,
}

impl Run {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self {
            ledger_dir: dir.path().join("ledger"),
            _dir: dir,
            store: Store::open_in_memory().unwrap(),
            instrument: Instrument::new(),
        }
    }

    /// Everything the projection holds that a run writes.
    fn projection(&self) -> String {
        let conn = self.store.conn();
        let messages: Vec<(String, String, i64, Option<String>)> = conn
            .prepare("SELECT timeline_id, session_id, ordinal, content FROM message ORDER BY 1")
            .unwrap()
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let runtime = ids::runtime_id(KIND, DATA_ROOT);
        let cursors: Vec<_> = queries::cursor_sources_with_prefix(conn, &runtime, "")
            .unwrap()
            .into_iter()
            .map(|(path, stream, session)| {
                let cursor = queries::cursor_state(conn, &runtime, &path)
                    .unwrap()
                    .unwrap();
                (path, stream, session, cursor.checkpoint)
            })
            .collect();
        format!(
            "{:#?}\n{messages:#?}\n{cursors:#?}",
            queries::all_sessions(conn).unwrap()
        )
    }
}

/// A runner with no selections and one whose selection reads its whole
/// root with nothing left out journal the same bytes and write the same
/// rows over one scripted run: the second is the first's path.
#[test]
fn no_selections_and_a_plain_selection_run_live_the_same() {
    let w = World::new();
    let keep = w.session("keep", "/w/a");
    w.child("kid", "keep", "/w/a");
    let other = w.session("other", "/w/b");
    let fresh = format!("sessions/{}/fresh.jsonl", dir("/w/c"));
    let whole = w.options(EffectiveSelection::default());
    assert!(whole.folder_policy_is_empty(&w.runtime.id));

    let mut runs = [Run::new(), Run::new()];
    let mut runners: Vec<LiveRunner<'static>> = runs
        .iter_mut()
        .zip([plain(), whole])
        .map(|(run, opts)| {
            LiveRunner::start_with_ledger(
                w.adapter,
                w.runtime.clone(),
                w.root.clone(),
                Box::new(changed(&[&keep, &other, &fresh])),
                &mut run.store,
                opts,
                quiet(),
                Some(Ledger::open(&run.ledger_dir).unwrap()),
                &run.instrument,
            )
            .unwrap()
        })
        .collect();
    w.append(&keep, "keep", 2);
    w.append(&other, "other", 2);
    w.session("fresh", "/w/c");
    for (runner, run) in runners.iter_mut().zip(&mut runs) {
        runner.tick(&mut run.store, &run.instrument).unwrap();
        runner.catch_up(&mut run.store, &run.instrument).unwrap();
    }
    let reports: Vec<_> = runners
        .into_iter()
        .map(|runner| {
            let report = runner.into_report();
            (
                report.events,
                report.hints_ignored,
                report.admissions,
                report.stream.files,
            )
        })
        .collect();
    assert_eq!(reports[0], reports[1]);
    assert_eq!(reports[0].2, 1, "the new file is admitted");

    let [none, plain] = &runs;
    let entries = scan_ledger(&none.ledger_dir).unwrap().entries;
    assert!(entries.len() > 4, "{}", entries.len());
    assert_eq!(entries, scan_ledger(&plain.ledger_dir).unwrap().entries);
    assert_eq!(none.projection(), plain.projection());
    assert!(none.projection().contains("fresh says 1"));
}

/// A warm start's first tail reads only the sessions the selection keeps and
/// a pass would open: one taken in by its id, and one taken in by a folder
/// the agent names. One the source does not take in is read by nobody,
/// before or after the inventory.
#[test]
fn the_first_tail_reads_only_what_a_pass_would_open() {
    let mut w = World::new();
    let keep = w.session("keep", "/w/a");
    let other = w.session("other", "/w/b");
    let near = w.session("near", "/w/c");
    w.import();
    for (path, native) in [(&keep, "keep"), (&other, "other"), (&near, "near")] {
        w.append(path, native, 2);
    }
    let untouched = w.checkpoint(&other);
    let census = w.census();
    let opts = w.options(taking_in(&["/w/c"], &["keep"]));
    let mut runner = w.known_runner(
        &[&keep, &other, &near],
        &census,
        opts.clone(),
        ScriptedEvents::default(),
    );
    w.lock(&other);
    runner.catch_up(&mut w.store, &w.instrument).unwrap();

    assert_eq!(w.messages("keep"), ["keep-1", "keep-2"]);
    assert_eq!(w.messages("near"), ["near-1", "near-2"]);
    assert_eq!(w.messages("other"), ["other-1"]);
    assert_eq!(w.checkpoint(&other), untouched, "nothing of it was read");

    w.inventory_and_catch_up(&mut runner, &census, &opts);
    assert_eq!(w.messages("other"), ["other-1"]);
    assert_eq!(w.checkpoint(&other), untouched);
    w.unlock(&other);
}

/// The agent that cannot say which folder a path is in.
static UNFOLDERED: Named = Named { folders: false };

/// A session the selection keeps but a pass does not open (its project
/// clause cannot be applied, and its id is not named) is not tailed early,
/// and is read no further after the inventory: the store keeps what it held.
#[test]
fn a_session_whose_project_clause_is_skipped_is_not_tailed_early() {
    let mut w = World::of(&UNFOLDERED);
    let keep = w.session("keep", "/w/a");
    let near = w.session("near", "/w/c");
    w.import();
    w.append(&keep, "keep", 2);
    w.append(&near, "near", 2);
    let census = w.census();
    let opts = w.options(taking_in(&["/w/c"], &["keep"]));
    let mut runner = w.known_runner(
        &[&keep, &near],
        &census,
        opts.clone(),
        ScriptedEvents::default(),
    );
    w.lock(&near);
    runner.catch_up(&mut w.store, &w.instrument).unwrap();
    assert_eq!(w.messages("keep"), ["keep-1", "keep-2"]);
    assert_eq!(w.messages("near"), ["near-1"]);

    w.inventory_and_catch_up(&mut runner, &census, &opts);
    w.unlock(&near);
    assert_eq!(w.messages("near"), ["near-1"]);
    assert_eq!(w.natives(), natives(&["keep", "near"]));
}

/// A known child is not tailed early under a selection: whether its root is
/// taken in is not in its row. The inventory reads it with its root.
#[test]
fn a_known_child_waits_for_the_inventory_under_a_selection() {
    let mut w = World::new();
    let keep = w.session("keep", "/w/a");
    let kid = w.child("kid", "keep", "/w/a");
    w.import();
    w.append(&keep, "keep", 2);
    w.append(&kid, "kid", 2);
    let census = w.census();
    let opts = w.options(taking_in(&[], &["keep"]));
    let mut runner = w.known_runner(
        &[&keep, &kid],
        &census,
        opts.clone(),
        ScriptedEvents::default(),
    );
    w.lock(&kid);
    runner.catch_up(&mut w.store, &w.instrument).unwrap();
    w.unlock(&kid);
    assert_eq!(w.messages("keep"), ["keep-1", "keep-2"]);
    assert_eq!(w.messages("kid"), ["kid-1"]);

    w.inventory_and_catch_up(&mut runner, &census, &opts);
    assert_eq!(w.messages("kid"), ["kid-1", "kid-2"]);
}

/// The first tail of a runtime the record does not name reads nothing, and
/// one read whole leaves out what the source leaves out.
#[test]
fn the_first_tail_reads_nothing_unselected() {
    for whole in [false, true] {
        let mut w = World::new();
        let keep = w.session("keep", "/w/a");
        let other = w.session("other", "/w/b");
        w.import();
        w.append(&keep, "keep", 2);
        w.append(&other, "other", 2);
        let census = w.census();
        let opts = if whole {
            w.options(source(None, filter(&[], &["other"])))
        } else {
            let mut opts = w.options(taking_in(&[], &["keep"]));
            opts.selections = Some(Arc::new(Selections::default()));
            opts
        };
        let mut runner = w.known_runner(&[&keep, &other], &census, opts, ScriptedEvents::default());
        w.lock(&other);
        runner.catch_up(&mut w.store, &w.instrument).unwrap();
        w.unlock(&other);
        assert_eq!(w.messages("other"), ["other-1"], "whole: {whole}");
        let kept: &[&str] = if whole {
            &["keep-1", "keep-2"]
        } else {
            &["keep-1"]
        };
        assert_eq!(w.messages("keep"), kept, "whole: {whole}");
    }
}

/// A new selection that names one more session takes it in at once: the
/// one call lists it and reads it, and says so; children go with their root
/// and are never listed. The same selection again takes in nothing.
#[test]
fn a_new_selection_takes_a_session_in_by_its_id_while_the_runner_runs() {
    let mut w = World::new();
    w.session("keep", "/w/a");
    let more = w.session("more", "/w/b");
    w.child("kid", "more", "/w/b");
    let mut runner = w.runner(
        w.options(taking_in(&[], &["keep"])),
        ScriptedEvents::default(),
    );
    assert_eq!(w.natives(), natives(&["keep"]));

    let wider = || taking_in(&[], &["keep", "more"]);
    let found = runner
        .reselect(wider(), &mut w.store, &w.instrument)
        .unwrap();
    assert_eq!(
        found,
        Reselect {
            admitted: vec![("more".to_owned(), w.id("more"))],
            unselected: Vec::new(),
            absent: Vec::new(),
        }
    );
    assert_eq!(runner.report().admissions, 1);
    assert_eq!(w.natives(), natives(&["keep", "kid", "more"]));
    assert_eq!(w.messages("more"), ["more-1"]);
    assert_eq!(w.messages("kid"), ["kid-1"]);

    let again = runner
        .reselect(wider(), &mut w.store, &w.instrument)
        .unwrap();
    assert_eq!(again, Reselect::default());

    // The runner reads under its new selection from then on.
    w.append(&more, "more", 2);
    runner.catch_up(&mut w.store, &w.instrument).unwrap();
    assert_eq!(w.messages("more"), ["more-1", "more-2"]);
}

/// A narrower selection names the root session it no longer selects, and
/// leaves it as it was: its rows, its cursor and its readiness. It is read no
/// further. A named session with no file is said to be absent.
#[test]
fn a_narrower_selection_names_what_it_leaves_and_keeps_it() {
    let mut w = World::new();
    w.session("keep", "/w/a");
    let more = w.session("more", "/w/b");
    w.child("kid", "more", "/w/b");
    let mut runner = w.runner(
        w.options(taking_in(&[], &["keep", "more"])),
        ScriptedEvents::default(),
    );
    assert_eq!(w.natives(), natives(&["keep", "kid", "more"]));
    let rows = w.messages("more");
    let cursor = w.checkpoint(&more);
    let readiness = w.readiness("more");

    let found = runner
        .reselect(
            taking_in(&[], &["keep", "ghost"]),
            &mut w.store,
            &w.instrument,
        )
        .unwrap();
    assert_eq!(
        found,
        Reselect {
            admitted: Vec::new(),
            unselected: vec![w.id("more")],
            absent: vec!["ghost".to_owned()],
        }
    );
    assert_eq!(w.natives(), natives(&["keep", "kid", "more"]));
    assert_eq!(w.messages("more"), rows);
    assert_eq!(w.checkpoint(&more), cursor);
    assert_eq!(w.readiness("more"), readiness);

    w.append(&more, "more", 2);
    w.lock(&more);
    runner.catch_up(&mut w.store, &w.instrument).unwrap();
    w.unlock(&more);
    assert_eq!(w.messages("more"), rows, "read no further");
}

/// A stop raised before a new selection is taken in is honoured: no
/// admission runs, nothing is read, and the store is as it was.
#[test]
fn a_stop_before_a_new_selection_reads_nothing() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let mut w = World::new();
    w.session("keep", "/w/a");
    let more = w.session("more", "/w/b");
    let stop = Arc::new(AtomicBool::new(false));
    let mut opts = w.options(taking_in(&[], &["keep"]));
    opts.cancel = Some(Arc::clone(&stop));
    let mut runner = w.runner(opts, ScriptedEvents::default());
    w.lock(&more);
    stop.store(true, Ordering::SeqCst);
    let result = runner.reselect(
        taking_in(&[], &["keep", "more"]),
        &mut w.store,
        &w.instrument,
    );
    w.unlock(&more);
    assert!(matches!(
        result,
        Err(rosetta_pipeline::PipelineError::Cancelled)
    ));
    assert_eq!(runner.report().admissions, 0);
    assert_eq!(w.natives(), natives(&["keep"]));
}
