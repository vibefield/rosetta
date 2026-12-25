//! One file that cannot be read costs a pass that file and nothing else: it
//! is counted apart from one that vanished and named with the system's error,
//! what the store holds of it stays, and it is read again once it can be.
//!
//! Most of these replace a transcript by a directory, which opens and refuses
//! every read whoever asks. The ones that need a listed file take its
//! permissions away, and are skipped where that stops nobody (root).
#![cfg(unix)]

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rosetta_adapter_claude_code::ClaudeCodeAdapter;
use rosetta_adapter_support::AgentAdapter;
use rosetta_capture::{Ledger, LedgerEntry, SourceEvent, SourceEvents, scan_ledger};
use rosetta_core::rows::{RuntimeRow, SessionRow, StreamState};
use rosetta_pipeline::progress::ColdProgressObserver;
use rosetta_pipeline::{
    IngestOptions, Instrument, LiveOptions, LiveRunner, MetaReport, Metric, SessionFile,
    StreamReport, discover, expand_data_root, meta_ingest_inventory_into, stream_backfill_into,
};
use rosetta_store::{Store, queries};
use tempfile::TempDir;

const ONE: &str = "11111111-1111-4111-8111-111111111111";
const TWO: &str = "22222222-2222-4222-8222-222222222222";
const THREE: &str = "33333333-3333-4333-8333-333333333333";

fn user(native: &str, index: usize, content: &str) -> String {
    serde_json::json!({
        "type": "user",
        "sessionId": native,
        "uuid": format!("{}-0000-4000-8000-{index:012}", &native[..8]),
        "parentUuid": null,
        "isSidechain": false,
        "userType": "external",
        "timestamp": "2026-08-31T20:00:00.000Z",
        "cwd": "/w/unreadable",
        "gitBranch": "main",
        "version": "2.1.241",
        "message": {"role": "user", "content": content},
    })
    .to_string()
        + "\n"
}

fn relative(native: &str) -> String {
    format!("projects/-w-unreadable/{native}.jsonl")
}

fn recorded(content: &str, count: usize) -> Vec<String> {
    (1..=count)
        .map(|index| format!("{content} {index}"))
        .collect()
}

fn write(root: &Path, native: &str, content: &str) {
    let path = root.join(relative(native));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let lines: String = recorded(content, 5)
        .iter()
        .enumerate()
        .map(|(index, content)| user(native, index + 1, content))
        .collect();
    std::fs::write(path, lines).unwrap();
}

fn append(path: &Path, native: &str, index: usize, content: &str) {
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(user(native, index, content).as_bytes())
        .unwrap();
}

/// Where the file itself waits while a directory has its name.
fn aside(path: &Path) -> PathBuf {
    path.with_extension("aside")
}

/// Every read of `path` fails from now on, for root as well.
fn spoil(path: &Path) {
    std::fs::rename(path, aside(path)).unwrap();
    std::fs::create_dir(path).unwrap();
}

/// The same file is back, its size and modification time what they were,
/// which is all that a file made readable shows a poll.
fn restore(path: &Path) {
    std::fs::remove_dir(path).unwrap();
    std::fs::rename(aside(path), path).unwrap();
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Take the permissions of `path` away; false, and said, where this process
/// reads it all the same.
fn lock(path: &Path) -> bool {
    set_mode(path, 0o000);
    let locked = std::fs::File::open(path).is_err();
    if !locked {
        eprintln!("skipped: this process reads a file of mode 000 (it runs as root)");
    }
    locked
}

struct Home {
    _temp: TempDir,
    root: PathBuf,
    runtime: RuntimeRow,
    store: Store,
    ledger: PathBuf,
    instrument: Instrument,
}

impl Home {
    /// `sessions`' transcripts of five records each, nothing read of them.
    fn new(sessions: &[&str]) -> Self {
        let temp = TempDir::new().unwrap();
        let root = expand_data_root(&ClaudeCodeAdapter.layout().data_root, temp.path());
        for native in sessions {
            write(&root, native, "recorded");
        }
        let mut runtime = discover(
            &[&ClaudeCodeAdapter],
            temp.path(),
            &IngestOptions::default(),
            &Instrument::new(),
        )
        .unwrap()
        .remove(0)
        .runtime;
        runtime.enabled = true;
        Self {
            ledger: temp.path().join("ledger"),
            _temp: temp,
            root,
            runtime,
            store: Store::open_in_memory().unwrap(),
            instrument: Instrument::new(),
        }
    }

    /// A home whose every session is read whole, and its roster.
    fn indexed(sessions: &[&str]) -> (Self, Vec<SessionFile>) {
        let mut home = Self::new(sessions);
        let (_, files) = home.meta(|_| {});
        let report = home.stream(&files, &IngestOptions::default());
        assert_eq!(report.sessions_indexed as usize, sessions.len());
        (home, files)
    }

    fn transcript(&self, native: &str) -> PathBuf {
        self.root.join(relative(native))
    }

    /// The metadata phase, over an inventory taken before `meanwhile` ran.
    fn meta(&mut self, meanwhile: impl FnOnce(&Self)) -> (MetaReport, Vec<SessionFile>) {
        let layout = ClaudeCodeAdapter.layout();
        let walk = rosetta_capture::walk_pruned(
            &self.root,
            1_000,
            |dir| layout.may_claim_below(dir, |_| true),
            |path| layout.matching_stream(path).is_some(),
        )
        .unwrap();
        meanwhile(self);
        meta_ingest_inventory_into(
            &ClaudeCodeAdapter,
            &self.runtime,
            &self.root,
            &mut self.store,
            &walk.files,
            walk.truncated,
            &IngestOptions::default(),
            &self.instrument,
            None,
        )
        .unwrap()
    }

    fn stream(&mut self, files: &[SessionFile], opts: &IngestOptions) -> StreamReport {
        let mut ledger = Ledger::open(&self.ledger).unwrap();
        let report = stream_backfill_into(
            &ClaudeCodeAdapter,
            &self.runtime,
            &self.root,
            &mut self.store,
            files,
            opts,
            &self.instrument,
            Some(&mut ledger),
        )
        .unwrap();
        ledger.flush().unwrap();
        report
    }

    fn session(&self, native: &str) -> SessionRow {
        queries::all_sessions(self.store.conn())
            .unwrap()
            .into_iter()
            .find(|row| row.native_session_id == native)
            .unwrap_or_else(|| panic!("{native} is a session"))
    }

    fn state(&self, native: &str) -> StreamState {
        self.session(native).stream_state
    }

    fn contents(&self, native: &str) -> Vec<String> {
        self.store
            .conn()
            .prepare("SELECT content FROM message WHERE session_id = ?1 ORDER BY ordinal")
            .unwrap()
            .query_map([self.session(native).id], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn cursor(&self, native: &str) -> queries::CursorState {
        queries::cursor_state(self.store.conn(), &self.runtime.id, &relative(native))
            .unwrap()
            .unwrap()
    }

    /// The generation of each raw record the ledger holds of a transcript.
    fn ledgered(&self, native: &str) -> Vec<u64> {
        scan_ledger(&self.ledger)
            .unwrap()
            .entries
            .into_iter()
            .filter_map(|entry| match entry {
                LedgerEntry::Raw {
                    source, generation, ..
                } if source.relative_path == relative(native) => Some(generation),
                _ => None,
            })
            .collect()
    }

    /// A live runner over `files`, polling at every tick or never.
    fn runner(
        &self,
        files: Vec<SessionFile>,
        polls: bool,
        audits: usize,
        hints: &Hints,
    ) -> LiveRunner<'static> {
        LiveRunner::resume_from_roster(
            &ClaudeCodeAdapter,
            self.runtime.clone(),
            self.root.clone(),
            Box::new(hints.clone()),
            files,
            IngestOptions {
                audit_files_per_run: audits,
                ..IngestOptions::default()
            },
            LiveOptions {
                tick: Duration::ZERO,
                poll_interval: Duration::from_secs(if polls { 0 } else { 3_600 }),
                max_coalesced: 16,
            },
            None,
        )
    }

    fn tick(&mut self, runner: &mut LiveRunner<'_>) {
        runner.tick(&mut self.store, &self.instrument).unwrap();
    }
}

/// Watcher hints a test raises while its runner holds the other end.
#[derive(Debug, Clone, Default)]
struct Hints(Arc<Mutex<VecDeque<String>>>);

impl Hints {
    fn push(&self, native: &str) {
        self.0.lock().unwrap().push_back(relative(native));
    }
}

impl SourceEvents for Hints {
    fn next_event(&mut self, _timeout: Duration) -> Option<SourceEvent> {
        self.0.lock().unwrap().pop_front().map(SourceEvent::Changed)
    }
}

/// Spoils one source the first time a pass reports bytes for it: after its
/// first batch was read, before the next.
#[derive(Debug)]
struct SpoilOnce {
    path: PathBuf,
    target: String,
    done: AtomicBool,
}

impl ColdProgressObserver for SpoilOnce {
    fn source_bytes(&self, file: &SessionFile, _bytes: u64) {
        if file.relative_path == self.target && !self.done.swap(true, Ordering::SeqCst) {
            spoil(&self.path);
        }
    }

    fn reading_finished(&self) {}
}

/// Two records a batch, `native`'s file spoiled after the first batch.
fn failing_mid_file(home: &Home, native: &str, private_build: bool) -> IngestOptions {
    let mut opts = IngestOptions {
        private_build,
        progress: Some(Arc::new(SpoilOnce {
            path: home.transcript(native),
            target: relative(native),
            done: AtomicBool::new(false),
        })),
        ..IngestOptions::default()
    };
    opts.tail.max_records_per_batch = 2;
    opts
}

#[test]
fn an_unreadable_file_costs_each_phase_only_itself() {
    for private_build in [false, true] {
        let mut home = Home::new(&[ONE, TWO, THREE]);
        // One cannot be read by the time its head is.
        let (meta, files) = home.meta(|home| spoil(&home.transcript(ONE)));
        assert_eq!((meta.files_unreadable, meta.files_vanished), (1, 0));
        assert_eq!(meta.unreadable.len(), 1);
        assert_eq!(meta.unreadable[0].relative_path, relative(ONE));
        let said = meta.unreadable[0].to_string();
        assert!(
            said.starts_with(home.transcript(ONE).to_str().unwrap()),
            "{said}"
        );
        assert!(said.contains("Is a directory"), "{said}");
        assert_eq!(files.len(), 2);

        // Another cannot by the time its records are.
        spoil(&home.transcript(TWO));
        let report = home.stream(
            &files,
            &IngestOptions {
                private_build,
                ..IngestOptions::default()
            },
        );
        assert_eq!(
            (
                report.files_unreadable,
                report.files_missing,
                report.files_incomplete,
                report.sessions_indexed,
            ),
            (1, 0, 1, 1),
            "private {private_build}"
        );
        assert_eq!(report.unreadable[0].relative_path, relative(TWO));
        assert_eq!(home.contents(THREE), recorded("recorded", 5));
        assert_eq!(home.state(THREE), StreamState::Indexed);
        assert!(home.contents(TWO).is_empty());
        assert_ne!(home.state(TWO), StreamState::Indexed);
        let counters = home.instrument.snapshot();
        assert_eq!(counters.get(Metric::FilesUnreadable), 1);
        assert_eq!(counters.get(Metric::SourcesUnreadable), 1);
    }
}

/// A first generation a read cut short shows what was read, in a private
/// build and in a live pass alike, and the pass that can read on again starts
/// where this one stopped: the ledger holds every record once.
#[test]
fn a_first_generation_ends_at_the_last_record_read() {
    for private_build in [false, true] {
        let mut home = Home::new(&[ONE]);
        let (_, files) = home.meta(|_| {});
        let opts = failing_mid_file(&home, ONE, private_build);
        let report = home.stream(&files, &opts);
        assert_eq!(
            (report.files_unreadable, report.files_incomplete),
            (1, 1),
            "private {private_build}"
        );
        assert_eq!(home.contents(ONE), recorded("recorded", 2));
        assert_eq!(home.state(ONE), StreamState::Streaming);
        assert_eq!(home.ledgered(ONE), [1; 2]);

        // Still unreadable: nothing moves, and nothing is ledgered again.
        let before = home.cursor(ONE);
        let report = home.stream(&files, &IngestOptions::default());
        assert_eq!(report.files_unreadable, 1);
        assert_eq!(home.cursor(ONE).checkpoint, before.checkpoint);
        assert_eq!(home.ledgered(ONE), [1; 2]);

        restore(&home.transcript(ONE));
        let report = home.stream(&files, &IngestOptions::default());
        assert_eq!((report.files_unreadable, report.files_incomplete), (0, 0));
        assert_eq!(home.contents(ONE), recorded("recorded", 5));
        assert_eq!(home.state(ONE), StreamState::Indexed);
        assert_eq!(home.ledgered(ONE), [1; 5]);
    }
}

/// A rewritten transcript whose new content cannot be read to its end does
/// not take the place of what the session shows.
#[test]
fn a_failed_read_never_replaces_the_generation_a_session_shows() {
    let (mut home, files) = Home::indexed(&[ONE]);
    write(&home.root, ONE, "rewritten");
    let opts = failing_mid_file(&home, ONE, false);
    let report = home.stream(&files, &opts);
    assert_eq!(report.files_unreadable, 1);
    assert_eq!(home.cursor(ONE).active_generation, 1);
    assert_eq!(home.contents(ONE).len(), 5);
    assert_eq!(home.state(ONE), StreamState::Streaming);

    restore(&home.transcript(ONE));
    home.stream(&files, &IngestOptions::default());
    assert_eq!(home.contents(ONE), recorded("rewritten", 5));
    assert_eq!(home.state(ONE), StreamState::Indexed);
}

/// The bytes a pass reads of `files`, which `content` is all there is of.
fn bytes_read(home: &mut Home, files: &[SessionFile], content: &str) -> u64 {
    let before = home.instrument.snapshot().get(Metric::BytesRead);
    home.stream(files, &IngestOptions::default());
    assert_eq!(home.contents(ONE), recorded(content, 5));
    assert_eq!(home.state(ONE), StreamState::Indexed);
    home.instrument.snapshot().get(Metric::BytesRead) - before
}

/// Every try of such a rewrite begins again at byte zero, and the ledger is
/// append-only. So after the first one the file is read to its end before a
/// record of it is ledgered: once more than a first reading of it takes.
#[test]
fn a_rewrite_that_failed_once_is_read_whole_before_it_is_ledgered() {
    let reads = |home: &mut Home, files: &[SessionFile]| bytes_read(home, files, "rewritten");
    let mut fresh = Home::new(&[ONE]);
    write(&fresh.root, ONE, "rewritten");
    let size = std::fs::metadata(fresh.transcript(ONE)).unwrap().len();
    let (_, files) = fresh.meta(|_| {});
    let first_reading = reads(&mut fresh, &files);

    let (mut home, files) = Home::indexed(&[ONE]);
    write(&home.root, ONE, "rewritten");
    let opts = failing_mid_file(&home, ONE, false);
    home.stream(&files, &opts);
    restore(&home.transcript(ONE));
    assert_eq!(reads(&mut home, &files), first_reading + size);
}

/// A first generation is not held to that. One that a stopped daemon left
/// staged shows nothing yet, so what can be read of its file is taken at
/// once: a bad sector further in must not hide the records before it.
#[test]
fn a_first_generation_left_staged_is_not_read_ahead() {
    let mut fresh = Home::new(&[ONE]);
    let (_, files) = fresh.meta(|_| {});
    let first_reading = bytes_read(&mut fresh, &files, "recorded");

    let mut home = Home::new(&[ONE]);
    let transcript = home.transcript(ONE);
    let whole = std::fs::read(&transcript).unwrap();
    // The first pass meets a record its writer is in the middle of.
    std::fs::write(&transcript, &whole[..whole.len() - 10]).unwrap();
    let (_, files) = home.meta(|_| {});
    home.stream(&files, &IngestOptions::default());
    let cursor = home.cursor(ONE);
    assert_eq!(
        (cursor.active_generation, cursor.highest_generation),
        (0, 1)
    );

    std::fs::write(&transcript, &whole).unwrap();
    assert_eq!(bytes_read(&mut home, &files, "recorded"), first_reading);
}

/// The live runner: named once however often it is met, the rows kept, and
/// read again when a poll finds the file open, with no hint and no movement
/// to say so.
#[test]
fn an_indexed_session_keeps_its_rows_and_catches_up_once_its_file_opens() {
    let (mut home, files) = Home::indexed(&[ONE, TWO]);
    let transcript = home.transcript(ONE);
    let hints = Hints::default();
    let mut runner = home.runner(files, true, 0, &hints);

    append(&transcript, ONE, 6, "written while shut");
    spoil(&transcript);
    let before = home.cursor(ONE);
    let mut named = Vec::new();
    for _ in 0..5 {
        hints.push(ONE);
        home.tick(&mut runner);
        named.extend(runner.take_unreadable());
    }
    assert_eq!(named.len(), 1, "{named:?}");
    assert_eq!(named[0].relative_path, relative(ONE));
    assert_eq!(runner.report().stream.files_unreadable, 1);
    assert_eq!(runner.report().admissions, 0);
    assert_eq!(home.contents(ONE), recorded("recorded", 5));
    assert_eq!(home.cursor(ONE).checkpoint, before.checkpoint);

    restore(&transcript);
    home.tick(&mut runner);
    assert_eq!(
        home.contents(ONE).last().map(String::as_str),
        Some("written while shut")
    );
    assert_eq!(home.state(ONE), StreamState::Indexed);
    assert!(runner.take_unreadable().is_empty());

    // Another appearance is said again.
    append(&transcript, ONE, 7, "written while shut again");
    spoil(&transcript);
    hints.push(ONE);
    home.tick(&mut runner);
    assert_eq!(runner.take_unreadable().len(), 1);
}

/// What takes the place of a shut file and is no file is news once. It is not
/// tried again at every poll for as long as it stays there.
#[test]
fn a_folder_in_the_place_of_a_shut_file_is_tried_once() {
    let (mut home, files) = Home::indexed(&[ONE]);
    let transcript = home.transcript(ONE);
    append(&transcript, ONE, 6, "written while shut");
    if !lock(&transcript) {
        return;
    }
    let mut runner = home.runner(files, true, 0, &Hints::default());
    for _ in 0..3 {
        home.tick(&mut runner);
    }
    assert_eq!(runner.report().stream.files_unreadable, 1);
    spoil(&transcript);
    for _ in 0..5 {
        home.tick(&mut runner);
    }
    assert_eq!(runner.report().stream.files_unreadable, 2);
    assert_eq!(home.contents(ONE), recorded("recorded", 5));
    restore(&transcript);
    set_mode(&transcript, 0o600);
    home.tick(&mut runner);
    assert_eq!(home.contents(ONE).len(), 6);
    assert_eq!(home.state(ONE), StreamState::Indexed);
}

/// The rotating audit passes over a file it cannot read: it would pick it
/// first for ever, and no other file would have a turn.
#[test]
fn an_unreadable_file_does_not_stop_the_audit_rotation() {
    let (mut home, files) = Home::indexed(&[ONE, TWO, THREE]);
    spoil(&home.transcript(ONE));
    let mut runner = home.runner(files, true, 1, &Hints::default());
    let mut named = 0;
    for _ in 0..8 {
        home.tick(&mut runner);
        named += runner.take_unreadable().len();
    }
    assert_eq!(named, 1);
    assert_eq!(runner.report().stream.files_unreadable, 1);
    assert_eq!(runner.report().stream.files_audited, 8);
}

/// A file nobody has read yet appears, and cannot be opened: one inventory
/// for it, none for its writes, and one more once a poll finds it open.
#[test]
fn a_live_runner_takes_in_a_new_file_once_it_opens() {
    let (mut home, files) = Home::indexed(&[ONE]);
    write(&home.root, TWO, "recorded");
    let transcript = home.transcript(TWO);
    if !lock(&transcript) {
        return;
    }
    let hints = Hints::default();
    let mut runner = home.runner(files, true, 0, &hints);
    let mut named = Vec::new();
    for _ in 0..5 {
        hints.push(TWO);
        hints.push(ONE);
        home.tick(&mut runner);
        named.extend(runner.take_unreadable());
    }
    assert_eq!(named.len(), 1, "{named:?}");
    assert!(
        named[0].to_string().contains("Permission denied"),
        "{named:?}"
    );
    assert_eq!(runner.report().admissions, 1);

    set_mode(&transcript, 0o600);
    home.tick(&mut runner);
    assert_eq!(runner.report().admissions, 2);
    assert_eq!(home.state(TWO), StreamState::Indexed);
    assert_eq!(home.contents(TWO), recorded("recorded", 5));
    assert!(runner.take_unreadable().is_empty());
}

/// Between two polls, the hint a change of mode raises is enough.
#[test]
fn a_hint_takes_in_a_file_that_opens() {
    let (mut home, files) = Home::indexed(&[ONE]);
    write(&home.root, TWO, "recorded");
    let transcript = home.transcript(TWO);
    if !lock(&transcript) {
        return;
    }
    let hints = Hints::default();
    let mut runner = home.runner(files, false, 0, &hints);
    hints.push(TWO);
    home.tick(&mut runner);
    assert_eq!(runner.take_unreadable().len(), 1);
    set_mode(&transcript, 0o600);
    hints.push(TWO);
    home.tick(&mut runner);
    assert_eq!(runner.report().polls, 0);
    assert_eq!(home.state(TWO), StreamState::Indexed);
}
