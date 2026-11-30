//! A runner built from the sources a projection already holds, before any
//! inventory is taken: what one catch-up reads, what it leaves for the
//! inventory, and that the inventory's roster, handed over afterwards,
//! streams nothing a second time. A bench-corpus history imported in memory;
//! scripted watchers, so nothing here depends on file-system events.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rosetta_adapter_claude_code::ClaudeCodeAdapter;
use rosetta_adapter_support::AgentAdapter;
use rosetta_bench_corpus::{Agent, CorpusSpec, generate};
use rosetta_capture::{ScannedFile, ScriptedEvents};
use rosetta_core::rows::{RuntimeRow, StreamState};
use rosetta_pipeline::{
    CwdExclusions, IngestOptions, Instrument, LiveOptions, LiveRunner, Metric, PipeCheckpoint,
    SessionFile, discover, expand_data_root, meta_ingest, meta_ingest_inventory_into,
    stream_backfill,
};
use rosetta_store::{Store, queries};
use tempfile::TempDir;

struct Harness {
    home: TempDir,
    root: PathBuf,
    runtime: RuntimeRow,
    store: Store,
    instrument: Instrument,
    files: Vec<SessionFile>,
}

/// Nine conversations over three project folders, read whole: the state a
/// daemon left behind when it stopped.
fn imported() -> Harness {
    let adapter = &ClaudeCodeAdapter;
    let home = TempDir::new().unwrap();
    let root = expand_data_root(&adapter.layout().data_root, home.path());
    std::fs::create_dir_all(&root).unwrap();
    generate(&CorpusSpec::new(Agent::ClaudeCode, 9, 270, 7), &root).unwrap();

    let opts = IngestOptions::default();
    let setup = Instrument::new();
    let mut runtime = discover(&[adapter], home.path(), &opts, &setup).unwrap()[0]
        .runtime
        .clone();
    runtime.enabled = true;
    let mut store = Store::open_in_memory().unwrap();
    let (_, files) = meta_ingest(adapter, &runtime, &root, &mut store, &opts, &setup).unwrap();
    stream_backfill(adapter, &runtime, &root, &mut store, &files, &opts, &setup).unwrap();
    Harness {
        home,
        root,
        runtime,
        store,
        instrument: Instrument::new(),
        files,
    }
}

/// The names and stats discovery takes at a start, before any runner exists.
fn census(h: &Harness) -> Vec<ScannedFile> {
    discover(
        &[&ClaudeCodeAdapter],
        h.home.path(),
        &IngestOptions::default(),
        &Instrument::new(),
    )
    .unwrap()
    .remove(0)
    .inventory
}

fn quiet() -> LiveOptions {
    LiveOptions {
        tick: Duration::ZERO,
        poll_interval: Duration::from_secs(3600),
        max_coalesced: 16,
    }
}

/// Every source the import read, by path.
fn all_paths(h: &Harness) -> Vec<&str> {
    h.files
        .iter()
        .map(|file| file.relative_path.as_str())
        .collect()
}

/// A runner over every source the projection holds.
fn known_runner<'a>(
    h: &Harness,
    adapter: &'a ClaudeCodeAdapter,
    census: &[ScannedFile],
    opts: IngestOptions,
) -> LiveRunner<'a> {
    let known =
        queries::known_sources(h.store.conn(), &h.runtime.id, &all_paths(h), false).unwrap();
    assert_eq!(
        known.len(),
        h.files.len(),
        "every source is known: {known:?}"
    );
    runner_over(h, adapter, census, opts, known)
}

fn runner_over<'a>(
    h: &Harness,
    adapter: &'a ClaudeCodeAdapter,
    census: &[ScannedFile],
    opts: IngestOptions,
    known: Vec<queries::KnownSource>,
) -> LiveRunner<'a> {
    LiveRunner::from_known_sources(
        adapter,
        h.runtime.clone(),
        h.root.clone(),
        Box::new(ScriptedEvents::default()),
        known,
        census,
        opts,
        quiet(),
        None,
        &h.instrument,
    )
    .unwrap()
}

fn append_user_line(path: &Path, native_session_id: &str, cwd: &str, content: &str) {
    // A record id of its own for every distinct line.
    let tag = content
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
        & 0xffff_ffff_ffff;
    let line = serde_json::json!({
        "type": "user",
        "sessionId": native_session_id,
        "uuid": format!("00000000-0000-4000-8000-{tag:012x}"),
        "parentUuid": null,
        "isSidechain": false,
        "userType": "external",
        "timestamp": "2026-05-01T00:00:00.000Z",
        "cwd": cwd,
        "gitBranch": "main",
        "version": "2.1.240",
        "message": {"role": "user", "content": content},
    });
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(file, "{line}").unwrap();
}

/// Rows of `session_id` whose text holds `word`.
fn rows_holding(store: &Store, session_id: &str, word: &str) -> i64 {
    store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM message WHERE session_id = ?1 AND content LIKE ?2",
            rusqlite::params![session_id, format!("%{word}%")],
            |row| row.get(0),
        )
        .unwrap()
}

fn cwd_of(store: &Store, session_id: &str) -> String {
    queries::session(store.conn(), session_id)
        .unwrap()
        .unwrap()
        .cwd
        .unwrap()
}

fn checkpoint_of(h: &Harness, path: &str) -> String {
    queries::cursor_state(h.store.conn(), &h.runtime.id, path)
        .unwrap()
        .unwrap()
        .checkpoint
}

/// Set a file's modification time and leave its bytes alone.
fn set_modified(path: &Path, at: SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(at)
        .unwrap();
}

/// Take the inventory as a warm start does after its first tail, hand it to
/// the runner, and catch up.
fn inventory_and_catch_up(h: &mut Harness, runner: &mut LiveRunner<'_>, census: &[ScannedFile]) {
    let (meta, roster) = meta_ingest_inventory_into(
        &ClaudeCodeAdapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        census,
        false,
        &IngestOptions::default(),
        &h.instrument,
        runner.ledger_mut(),
    )
    .unwrap();
    runner.take_inventory(roster, meta.admission_sources);
    runner.catch_up(&mut h.store, &h.instrument).unwrap();
}

#[test]
fn a_line_appended_to_a_known_session_is_read_by_one_catch_up_without_an_inventory() {
    let mut h = imported();
    let target = h.files[0].clone();
    let cwd = cwd_of(&h.store, &target.session_id);
    append_user_line(
        &h.root.join(&target.relative_path),
        &target.native_session_id,
        &cwd,
        "ometeotl appended while the daemon was down",
    );
    let census = census(&h);
    let before = h.instrument.snapshot();
    let mut runner = known_runner(&h, &ClaudeCodeAdapter, &census, IngestOptions::default());
    runner.catch_up(&mut h.store, &h.instrument).unwrap();

    assert_eq!(rows_holding(&h.store, &target.session_id, "ometeotl"), 1);
    let report = runner.report();
    assert_eq!(report.stream.files, 1, "only the source that grew is read");
    assert_eq!(report.stream.stats.messages_inserted, 1);
    assert_eq!(report.admissions, 0);
    let moved = h.instrument.snapshot().delta_since(&before);
    for (metric, what) in [
        (Metric::FilesSkimmed, "no file was skimmed"),
        (Metric::FilesWalked, "no root was walked"),
        (Metric::FilesMatched, "no inventory was matched"),
        (
            Metric::LivePollCursorReads,
            "every cursor came from the one read",
        ),
    ] {
        assert_eq!(moved.get(metric), 0, "{what}");
    }
    assert_eq!(
        moved.get(Metric::LivePollFiles),
        h.files.len() as u64,
        "each known source is stat'ed once"
    );
}

/// The one read of the named sources, with no row read, or with the writer
/// version of the first row each projected; an unknown path names nothing.
#[test]
fn the_known_sources_read_names_a_sources_first_row_only_when_asked() {
    let h = imported();
    let all = queries::known_sources(h.store.conn(), &h.runtime.id, &all_paths(&h), false).unwrap();
    assert_eq!(all.len(), h.files.len());
    assert!(all.iter().all(|source| source.first_row.is_none()));
    let first = all
        .iter()
        .find(|source| source.path == h.files[0].relative_path)
        .unwrap();
    assert_eq!(
        first.checkpoint,
        checkpoint_of(&h, &first.path),
        "the committed checkpoint, as written"
    );

    let target = h.files[0].relative_path.as_str();
    let named = queries::known_sources(
        h.store.conn(),
        &h.runtime.id,
        &[target, "no/such.jsonl"],
        true,
    )
    .unwrap();
    assert_eq!(named.len(), 1, "an unknown path names nothing: {named:?}");
    let recorded: Option<String> = h
        .store
        .conn()
        .query_row(
            "SELECT m.agent_version FROM message m JOIN ingest_cursor c ON c.id = m.src_cursor
              WHERE c.runtime_id = ?1 AND c.path = ?2 AND m.src_offset IS NOT NULL
              ORDER BY m.src_offset LIMIT 1",
            rusqlite::params![h.runtime.id, target],
            |row| row.get(0),
        )
        .unwrap();
    assert!(recorded.is_some(), "the corpus stamps a writer version");
    assert_eq!(
        named[0]
            .first_row
            .as_ref()
            .map(|row| row.agent_version.clone()),
        Some(recorded)
    );
}

/// The census is taken before the watcher is armed. A line appended after
/// it, before the catch-up, is still read: the first tail stats each source
/// itself.
#[test]
fn a_line_appended_after_the_census_is_read_by_the_first_tail() {
    let mut h = imported();
    let census = census(&h);
    let target = h.files[1].clone();
    let cwd = cwd_of(&h.store, &target.session_id);
    append_user_line(
        &h.root.join(&target.relative_path),
        &target.native_session_id,
        &cwd,
        "huitzilopochtli appended at the ready line",
    );
    let mut runner = known_runner(&h, &ClaudeCodeAdapter, &census, IngestOptions::default());
    runner.catch_up(&mut h.store, &h.instrument).unwrap();
    assert_eq!(
        rows_holding(&h.store, &target.session_id, "huitzilopochtli"),
        1
    );
}

#[test]
fn a_session_under_an_excluded_folder_is_not_read() {
    let mut h = imported();
    let excluded = h.files[0].clone();
    let folder = cwd_of(&h.store, &excluded.session_id);
    let kept = h
        .files
        .iter()
        .find(|file| cwd_of(&h.store, &file.session_id) != folder)
        .expect("the corpus spreads its sessions over several folders")
        .clone();
    for (file, word) in [(&excluded, "mictlantecuhtli"), (&kept, "chalchiuhtlicue")] {
        let cwd = cwd_of(&h.store, &file.session_id);
        append_user_line(
            &h.root.join(&file.relative_path),
            &file.native_session_id,
            &cwd,
            word,
        );
    }
    let untouched = checkpoint_of(&h, &excluded.relative_path);
    let census = census(&h);
    let opts = IngestOptions {
        exclude_cwds: CwdExclusions::new([folder]).unwrap(),
        ..IngestOptions::default()
    };
    let mut runner = known_runner(&h, &ClaudeCodeAdapter, &census, opts);
    runner.catch_up(&mut h.store, &h.instrument).unwrap();

    assert_eq!(
        rows_holding(&h.store, &excluded.session_id, "mictlantecuhtli"),
        0
    );
    assert_eq!(
        checkpoint_of(&h, &excluded.relative_path),
        untouched,
        "nothing of it was read"
    );
    assert_eq!(
        rows_holding(&h.store, &kept.session_id, "chalchiuhtlicue"),
        1
    );
}

#[test]
fn a_known_source_whose_file_is_gone_is_skipped_without_an_error() {
    let mut h = imported();
    // One file gone before the census, one after it.
    std::fs::remove_file(h.root.join(&h.files[0].relative_path)).unwrap();
    let census = census(&h);
    std::fs::remove_file(h.root.join(&h.files[1].relative_path)).unwrap();
    let target = h.files[2].clone();
    let cwd = cwd_of(&h.store, &target.session_id);
    append_user_line(
        &h.root.join(&target.relative_path),
        &target.native_session_id,
        &cwd,
        "coatlicue beside two vanished files",
    );
    let mut runner = known_runner(&h, &ClaudeCodeAdapter, &census, IngestOptions::default());
    runner.catch_up(&mut h.store, &h.instrument).unwrap();
    assert_eq!(rows_holding(&h.store, &target.session_id, "coatlicue"), 1);
    assert_eq!(runner.report().stream.files, 1);
}

/// What the first tail does not take is the inventory runner's, as before:
/// a session nothing has read yet, and a source whose checkpoint another
/// normalizer wrote. Both are read once the inventory is handed over.
#[test]
fn an_unread_session_and_a_stale_normalizer_wait_for_the_inventory() {
    let adapter = &ClaudeCodeAdapter;
    let mut h = imported();
    let unread = h.files[0].clone();
    let stale = h.files[1].clone();
    h.store
        .set_session_stream_state(&unread.session_id, StreamState::Pending)
        .unwrap();
    let cursor = queries::cursor_state(h.store.conn(), &h.runtime.id, &stale.relative_path)
        .unwrap()
        .unwrap();
    let mut checkpoint = PipeCheckpoint::decode(&cursor.checkpoint).unwrap();
    checkpoint.normalizer_version = adapter.normalizer_version() - 1;
    h.store
        .conn()
        .execute(
            "UPDATE ingest_cursor SET checkpoint = ?1 WHERE id = ?2",
            rusqlite::params![checkpoint.encode(), cursor.id],
        )
        .unwrap();
    for (file, word) in [(&unread, "itzpapalotl"), (&stale, "tezcatlipoca")] {
        let cwd = cwd_of(&h.store, &file.session_id);
        append_user_line(
            &h.root.join(&file.relative_path),
            &file.native_session_id,
            &cwd,
            word,
        );
    }
    let census = census(&h);
    let mut runner = known_runner(&h, adapter, &census, IngestOptions::default());
    runner.catch_up(&mut h.store, &h.instrument).unwrap();
    assert_eq!(runner.report().stream.files, 0, "neither is tailed early");
    assert_eq!(rows_holding(&h.store, &unread.session_id, "itzpapalotl"), 0);
    assert_eq!(rows_holding(&h.store, &stale.session_id, "tezcatlipoca"), 0);

    let (meta, roster) = meta_ingest_inventory_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &census,
        false,
        &IngestOptions::default(),
        &h.instrument,
        runner.ledger_mut(),
    )
    .unwrap();
    runner.take_inventory(roster, meta.admission_sources);
    runner.catch_up(&mut h.store, &h.instrument).unwrap();
    assert_eq!(rows_holding(&h.store, &unread.session_id, "itzpapalotl"), 1);
    assert_eq!(rows_holding(&h.store, &stale.session_id, "tezcatlipoca"), 1);
}

#[test]
fn handing_over_an_inventory_roster_streams_nothing_again() {
    let adapter = &ClaudeCodeAdapter;
    let mut h = imported();
    let target = h.files[0].clone();
    let cwd = cwd_of(&h.store, &target.session_id);
    append_user_line(
        &h.root.join(&target.relative_path),
        &target.native_session_id,
        &cwd,
        "quetzalcoatl read by the first tail",
    );
    // A conversation the projection has never seen.
    let fresh_native = "00000000-0000-4000-8000-00000000f00d";
    let fresh_path = Path::new(&target.relative_path)
        .with_file_name(format!("{fresh_native}.jsonl"))
        .to_string_lossy()
        .into_owned();
    append_user_line(
        &h.root.join(&fresh_path),
        fresh_native,
        &cwd,
        "xolotl in a new conversation",
    );
    let census = census(&h);
    let mut runner = known_runner(&h, adapter, &census, IngestOptions::default());
    runner.catch_up(&mut h.store, &h.instrument).unwrap();
    assert_eq!(
        rows_holding(&h.store, &target.session_id, "quetzalcoatl"),
        1
    );
    assert_eq!(runner.report().stream.files, 1);
    let fresh_id = rosetta_core::ids::session_id(&h.runtime.id, fresh_native);
    assert!(
        queries::session(h.store.conn(), &fresh_id)
            .unwrap()
            .is_none(),
        "the first tail creates no session"
    );
    let read_once = checkpoint_of(&h, &target.relative_path);

    let (meta, roster) = meta_ingest_inventory_into(
        adapter,
        &h.runtime,
        &h.root,
        &mut h.store,
        &census,
        false,
        &IngestOptions::default(),
        &h.instrument,
        runner.ledger_mut(),
    )
    .unwrap();
    runner.take_inventory(roster, meta.admission_sources);
    runner.catch_up(&mut h.store, &h.instrument).unwrap();

    assert_eq!(
        runner.report().stream.files,
        2,
        "after the hand-over only the new conversation is read"
    );
    assert_eq!(
        rows_holding(&h.store, &target.session_id, "quetzalcoatl"),
        1
    );
    assert_eq!(checkpoint_of(&h, &target.relative_path), read_once);
    assert_eq!(rows_holding(&h.store, &fresh_id, "xolotl"), 1);
    assert_eq!(runner.report().admissions, 0);
}

/// A stop is honoured by the first tail: a runner whose stop is raised before
/// its catch-up returns `Cancelled` and reads nothing, and the checkpoint
/// stands for the next start.
#[test]
fn a_stop_before_the_first_tail_reads_nothing() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let mut h = imported();
    let target = h.files[0].clone();
    let cwd = cwd_of(&h.store, &target.session_id);
    append_user_line(
        &h.root.join(&target.relative_path),
        &target.native_session_id,
        &cwd,
        "tlazolteotl appended before a stop",
    );
    let untouched = checkpoint_of(&h, &target.relative_path);
    let stop = Arc::new(AtomicBool::new(false));
    let opts = IngestOptions {
        cancel: Some(Arc::clone(&stop)),
        ..IngestOptions::default()
    };
    let census = census(&h);
    let mut runner = known_runner(&h, &ClaudeCodeAdapter, &census, opts);
    stop.store(true, Ordering::SeqCst);
    assert!(matches!(
        runner.catch_up(&mut h.store, &h.instrument),
        Err(rosetta_pipeline::PipelineError::Cancelled)
    ));
    assert_eq!(runner.report().stream.files, 0);
    assert_eq!(rows_holding(&h.store, &target.session_id, "tlazolteotl"), 0);
    assert_eq!(checkpoint_of(&h, &target.relative_path), untouched);
}

/// The paths the first tail asks the store about: the census's most recently
/// modified plain transcripts, newest first, at most the limit. A newer file
/// of a stream nothing reads by lines takes no place among them.
#[test]
fn the_first_tail_asks_for_the_newest_transcripts_only() {
    let h = imported();
    let now = SystemTime::now();
    // Every transcript an hour old, then three of them newer, one by one.
    for file in &h.files {
        set_modified(
            &h.root.join(&file.relative_path),
            now - Duration::from_secs(3600),
        );
    }
    let newer: Vec<&str> = [4, 7, 2]
        .iter()
        .map(|&index| h.files[index].relative_path.as_str())
        .collect();
    for (rank, path) in newer.iter().enumerate() {
        set_modified(
            &h.root.join(path),
            now - Duration::from_secs(60 * (3 - rank as u64)),
        );
    }
    // Newer still: a prompt history, lines appended to as a transcript is,
    // and a to-do list, neither of them a session's transcript.
    std::fs::write(h.root.join("history.jsonl"), "{}\n").unwrap();
    std::fs::create_dir_all(h.root.join("todos")).unwrap();
    std::fs::write(h.root.join("todos/newest.json"), "[]").unwrap();
    let census = census(&h);
    for other in ["history.jsonl", "todos/newest.json"] {
        assert!(
            census.iter().any(|file| file.relative_path == other),
            "the census names {other}"
        );
    }

    let adapter = &ClaudeCodeAdapter;
    assert_eq!(
        LiveRunner::first_tail_paths(adapter, &census, 2),
        vec![newer[2], newer[1]]
    );
    assert_eq!(
        LiveRunner::first_tail_paths(adapter, &census, 3),
        vec![newer[2], newer[1], newer[0]]
    );
    assert_eq!(
        LiveRunner::first_tail_paths(adapter, &census, 100).len(),
        h.files.len(),
        "every transcript, and nothing else"
    );
}

/// A known source that grew while its file kept an older time than the
/// newest transcripts is not among them: the first tail reads neither its
/// cursor nor its file, and the catch-up after the inventory reads both, as
/// before.
#[test]
fn a_source_outside_the_newest_is_read_after_the_inventory() {
    let adapter = &ClaudeCodeAdapter;
    let mut h = imported();
    let old = h.files[0].clone();
    let cwd = cwd_of(&h.store, &old.session_id);
    append_user_line(
        &h.root.join(&old.relative_path),
        &old.native_session_id,
        &cwd,
        "tlaloc in an older file",
    );
    let now = SystemTime::now();
    for file in &h.files {
        let ago = if file.relative_path == old.relative_path {
            3600
        } else {
            60
        };
        set_modified(
            &h.root.join(&file.relative_path),
            now - Duration::from_secs(ago),
        );
    }
    let census = census(&h);
    let limit = 3;
    let newest = LiveRunner::first_tail_paths(adapter, &census, limit);
    assert_eq!(newest.len(), limit);
    assert!(!newest.contains(&old.relative_path.as_str()));
    let known = queries::known_sources(h.store.conn(), &h.runtime.id, &newest, false).unwrap();
    assert_eq!(known.len(), limit, "{known:?}");

    let before = h.instrument.snapshot();
    let mut runner = runner_over(&h, adapter, &census, IngestOptions::default(), known);
    runner.catch_up(&mut h.store, &h.instrument).unwrap();
    let moved = h.instrument.snapshot().delta_since(&before);
    assert_eq!(
        moved.get(Metric::LivePollFiles),
        limit as u64,
        "only the newest are stat'ed"
    );
    assert_eq!(runner.report().stream.files, 0);
    assert_eq!(rows_holding(&h.store, &old.session_id, "tlaloc"), 0);

    let before = h.instrument.snapshot();
    inventory_and_catch_up(&mut h, &mut runner, &census);
    assert_eq!(rows_holding(&h.store, &old.session_id, "tlaloc"), 1);
    let moved = h.instrument.snapshot().delta_since(&before);
    assert_eq!(
        moved.get(Metric::LivePollCursorReads),
        (h.files.len() - limit) as u64,
        "every other source's evidence is read from its cursor row once"
    );
}

/// A session still streaming settles its readiness across all its sources,
/// and one of them may be unfinished outside the rows the first tail reads:
/// the first tail leaves it to the inventory's runner.
#[test]
fn a_session_still_streaming_waits_for_the_inventory() {
    let adapter = &ClaudeCodeAdapter;
    let mut h = imported();
    let streaming = h.files[0].clone();
    h.store
        .set_session_stream_state(&streaming.session_id, StreamState::Streaming)
        .unwrap();
    let cwd = cwd_of(&h.store, &streaming.session_id);
    append_user_line(
        &h.root.join(&streaming.relative_path),
        &streaming.native_session_id,
        &cwd,
        "tepeyollotl in a session still streaming",
    );
    let census = census(&h);
    let mut runner = known_runner(&h, adapter, &census, IngestOptions::default());
    runner.catch_up(&mut h.store, &h.instrument).unwrap();
    assert_eq!(runner.report().stream.files, 0, "it is not tailed early");
    assert_eq!(
        rows_holding(&h.store, &streaming.session_id, "tepeyollotl"),
        0
    );

    inventory_and_catch_up(&mut h, &mut runner, &census);
    assert_eq!(
        rows_holding(&h.store, &streaming.session_id, "tepeyollotl"),
        1
    );
}

/// A reader may hold a session open while a warm start runs. The row effects
/// are armed for the sessions readers watch before the first tail, as a
/// daemon arms them, and stay armed through the inventory: a line appended
/// to the watched session before the inventory reaches the effects with the
/// catch-up that follows the hand-over. A session nobody watches is read all
/// the same and collects no effect.
#[test]
fn a_session_a_reader_holds_open_receives_its_rows_through_a_warm_start_inventory() {
    use std::collections::BTreeSet;

    use rosetta_store::Mutation;

    let mut h = imported();
    let watched = h.files[0].clone();
    let unwatched = h
        .files
        .iter()
        .find(|file| file.session_id != watched.session_id)
        .unwrap()
        .clone();
    let census = census(&h);
    let mut runner = known_runner(&h, &ClaudeCodeAdapter, &census, IngestOptions::default());
    h.store
        .observe_effects_watched(BTreeSet::from([watched.session_id.clone()]));
    runner.catch_up(&mut h.store, &h.instrument).unwrap();
    h.store.drain_effects();

    for (file, word) in [
        (&watched, "chalchiuhtlicue"),
        (&unwatched, "mictlantecuhtli"),
    ] {
        let cwd = cwd_of(&h.store, &file.session_id);
        append_user_line(
            &h.root.join(&file.relative_path),
            &file.native_session_id,
            &cwd,
            &format!("{word} appended before the inventory"),
        );
    }
    inventory_and_catch_up(&mut h, &mut runner, &census);

    let effects = h.store.drain_effects();
    let appended: String = h
        .store
        .conn()
        .query_row(
            "SELECT timeline_id FROM message WHERE session_id = ?1 AND content LIKE ?2",
            rusqlite::params![watched.session_id, "%chalchiuhtlicue%"],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        effects.mutations.iter().any(|mutation| matches!(
            mutation,
            Mutation::Message(entry) if entry.timeline_id == appended
        )),
        "the watched session's new row reaches the effects"
    );
    assert_eq!(
        rows_holding(&h.store, &unwatched.session_id, "mictlantecuhtli"),
        1,
        "the unwatched session is read"
    );
    assert!(
        effects
            .mutations
            .iter()
            .all(|mutation| mutation.session_scope() != Some(unwatched.session_id.as_str())),
        "and collects nothing for nobody"
    );
}
