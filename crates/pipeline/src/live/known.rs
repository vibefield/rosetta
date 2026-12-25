//! The first tail of a warm start: the sources a runtime's projection already
//! holds, caught up before the runtime's inventory is taken.
//!
//! An inventory reads the head and tail of every file of the runtime, so on
//! a large history a line appended while the daemon was down would otherwise
//! wait for all of them. This roster comes from the store's cursor rows of
//! the census's newest transcripts and the census discovery already took: no
//! file is read to decide what to tail, no source is admitted and no session
//! is created, and its work does not grow with the history. Anything this
//! roster leaves out is read exactly as before, by the catch-up that follows
//! the inventory.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};

use rosetta_adapter_support::{
    AgentAdapter, FileDiscipline, FileFormat, ProjectTakeIn, StreamDriver, StreamSpec,
};
use rosetta_capture::ScannedFile;
use rosetta_core::rows::StreamState;
use rosetta_store::Store;
use rosetta_store::queries::KnownSource;

use super::{LiveRunner, PollEvidence};
use crate::checkpoint::PipeCheckpoint;
use crate::instrument::{Instrument, Metric};
use crate::meta::SessionFile;
use crate::{CwdExclusions, IngestOptions, PipelineError, SelectionFor, TakeIn};

/// The roster of the sources this runner may tail before its inventory, and
/// the poll evidence of the committed checkpoint of every source `known`
/// holds, each decoded once here.
pub(super) fn roster(
    adapter: &dyn AgentAdapter,
    runtime_id: &str,
    known: &[KnownSource],
    census: &[ScannedFile],
    opts: &IngestOptions,
) -> Result<(Vec<SessionFile>, HashMap<String, PollEvidence>), PipelineError> {
    let census: HashMap<&str, &ScannedFile> = census
        .iter()
        .map(|file| (file.relative_path.as_str(), file))
        .collect();
    let mut sources_per_session: HashMap<&str, usize> = HashMap::new();
    for source in known {
        *sources_per_session
            .entry(source.session_id.as_str())
            .or_default() += 1;
    }
    let normalizer_version = adapter.normalizer_version();
    let policy = Policy {
        empty: opts.folder_policy_is_empty(runtime_id),
        exclude_cwds: &opts.exclude_cwds,
        selection: opts.selection(runtime_id),
    };
    let mut evidence = HashMap::with_capacity(known.len());
    let mut files = Vec::new();
    for source in known {
        opts.check_cancelled()?;
        let committed = PollEvidence::of(PipeCheckpoint::decode(&source.checkpoint).as_ref());
        evidence.insert(source.path.clone(), committed);
        let sole_source = sources_per_session.get(source.session_id.as_str()) == Some(&1);
        if let Some(file) = early_source(
            adapter,
            source,
            &census,
            sole_source,
            committed.normalizer_version == Some(normalizer_version),
            &policy,
        ) {
            files.push(file);
        }
    }
    // Newest first, as the inventory hands its roster over.
    files.sort_by_key(|file| Reverse(file.modified_ms));
    Ok((files, evidence))
}

/// What, beside the source itself, decides whether the first tail reads it:
/// the runtime's folder policy and its selection.
struct Policy<'a> {
    /// No folder or session policy applies to the runtime: every known
    /// session may be read early, as before selections existed.
    empty: bool,
    exclude_cwds: &'a CwdExclusions,
    selection: SelectionFor,
}

/// The stream of a census file the first tail may read: a transcript read by
/// lines as it is on disk. A transcript whose bytes the adapter locates
/// elsewhere needs the input plan only an inventory composes.
fn plain_transcript<'a>(
    adapter: &'a dyn AgentAdapter,
    scanned: &ScannedFile,
) -> Option<&'a StreamSpec> {
    if adapter
        .transcript_location(&scanned.relative_path)
        .is_some()
    {
        return None;
    }
    let stream = crate::discover::inventory_stream(adapter.layout(), scanned)?;
    (adapter.stream_driver(&stream.id) == Some(StreamDriver::JsonLines)
        && stream.file_format == FileFormat::Jsonl
        && stream.discipline == FileDiscipline::AppendOnly)
        .then_some(stream)
}

/// One known source as the first tail may read it, or `None` when it waits
/// for the inventory.
fn early_source(
    adapter: &dyn AgentAdapter,
    source: &KnownSource,
    census: &HashMap<&str, &ScannedFile>,
    sole_source: bool,
    current_normalizer: bool,
    policy: &Policy<'_>,
) -> Option<SessionFile> {
    // A session nothing has read is a first reading's. One still streaming
    // settles its readiness across all its sources, and one of them may be
    // unfinished outside the newest sources these rows hold: a pass over
    // this one alone could mark it read. Both wait, as does a session with
    // several sources among these rows.
    if source.stream_state != StreamState::Indexed || !sole_source {
        return None;
    }
    // A replay under another normalizer, or of an expired checkpoint, reads
    // the whole file again: the inventory's runner does that, as before.
    if !current_normalizer {
        return None;
    }
    // Folder policy and selection, each by its own rule on what the store
    // recorded. A child is also left out when an ancestor's folder is, or
    // when its root is not selected, which this row cannot say, so under
    // either only a session with no parent is tailed early. Nor can a row
    // with no folder say why it has none: it may have been written while the
    // file that tells its folder and its parent could not be read. The same
    // goes for a row with no parent where the transcript is not what tells
    // one: the file that does was unreadable then, or not written yet.
    if !policy.empty
        && (!adapter.tells_ownership(&source.stream)
            || source.parent_session_id.is_some()
            || source
                .cwd
                .as_deref()
                .is_none_or(|cwd| cwd.trim().is_empty() || policy.exclude_cwds.excludes(cwd))
            || !selected(adapter, source, &policy.selection))
    {
        return None;
    }
    // A file the census names, a plain transcript of the source's stream.
    let scanned = census.get(source.path.as_str())?;
    let stream = plain_transcript(adapter, scanned)?;
    if stream.id != source.stream {
        return None;
    }
    Some(SessionFile {
        input: None,
        ledger_only: false,
        relative_path: source.path.clone(),
        stream_id: source.stream.clone(),
        file_format: stream.file_format,
        discipline: stream.discipline,
        driver: StreamDriver::JsonLines,
        session_id: source.session_id.clone(),
        native_session_id: source.native_session_id.clone(),
        size: scanned.size,
        modified_ms: scanned.modified_ms,
        // Set from the source's first row before it is streamed.
        agent_version: None,
        source_missing: false,
        tree_parent: None,
        cut_len: None,
        cut_modified_ms: None,
    })
}

/// Whether a selection lets the first tail read `source`, a session with no
/// parent, judged on what the store recorded and on the source's name:
/// nothing is opened to decide.
///
/// The selection must select the session (on its native id and the working
/// folder the store recorded). A selection that opens only chosen sessions
/// keeps a session it selects and does not open as it is, and reads it no
/// further, so under one the source must also be what a pass would open: its
/// name gives this session, and the session is taken in by its id, or by its
/// folder where the agent names folders and the folder is not one the source
/// leaves out. A runtime with no selection tails nothing early.
fn selected(adapter: &dyn AgentAdapter, source: &KnownSource, selection: &SelectionFor) -> bool {
    let native = source.native_session_id.as_str();
    let cwd = source.cwd.as_deref();
    match selection {
        SelectionFor::Plain => true,
        SelectionFor::Nothing => false,
        SelectionFor::Whole(sel) => sel.selects(native, cwd),
        SelectionFor::Selected(sel) => {
            sel.selects(native, cwd)
                && sel
                    .take_in()
                    .is_some_and(|take_in| opened_by_pick(adapter, source, &take_in))
        }
    }
}

/// Whether a pass over `take_in` would open `source`'s file, by its name and
/// the folder the store recorded. A pass opens only what a name picks, and a
/// name that says nothing, says another session, or waits for a database to
/// confirm it opens nothing here.
fn opened_by_pick(adapter: &dyn AgentAdapter, source: &KnownSource, take_in: &TakeIn) -> bool {
    let native = source.native_session_id.as_str();
    let named = adapter.named_path(&source.path).is_some_and(|name| {
        !name.confirm
            && name.owner == native
            && name.session.as_deref().is_none_or(|id| id == native)
    });
    if !named {
        return false;
    }
    take_in.sessions.contains(native)
        || (adapter.project_take_in() != ProjectTakeIn::None
            && source.cwd.as_deref().is_some_and(|cwd| {
                take_in.projects.excludes(cwd) && !take_in.excluded_projects.excludes(cwd)
            }))
}

impl LiveRunner<'_> {
    /// How many of the census's newest transcripts a warm start's first tail
    /// asks the store about: a bound on the work before any inventory, so it
    /// does not grow with the history.
    pub const FIRST_TAIL_SOURCES: usize = 128;

    /// The paths a warm start's first tail asks the store about: the census's
    /// most recently modified plain transcripts, newest first, at most
    /// `limit`. A line appended while the daemon was down moved its file's
    /// time, so its file is among them unless more than `limit` transcripts
    /// changed; the rest, and whatever this misses, are read after the
    /// inventory, as before.
    pub fn first_tail_paths<'c>(
        adapter: &dyn AgentAdapter,
        census: &'c [ScannedFile],
        limit: usize,
    ) -> Vec<&'c str> {
        let mut newest: Vec<&ScannedFile> = census.iter().collect();
        newest.sort_by(|a, b| {
            b.modified_ms
                .cmp(&a.modified_ms)
                .then_with(|| a.relative_path.cmp(&b.relative_path))
        });
        newest
            .into_iter()
            .filter(|file| plain_transcript(adapter, file).is_some())
            .take(limit)
            .map(|file| file.relative_path.as_str())
            .collect()
    }

    /// The first tail: stat each roster source once (after the watcher was
    /// armed, so a write the census missed is either seen here or hinted),
    /// stream those behind their committed evidence, and leave everything
    /// else (hints, unknown paths, admissions, audits) to the catch-up that
    /// follows the inventory. A source whose file is gone is skipped.
    ///
    /// It is the runner's entry into the live lane, not one of its ticks: the
    /// report counts what it streams and no tick or poll, so the counters a
    /// host reads keep their meaning.
    pub(super) fn tail_known(
        &mut self,
        store: &mut Store,
        instrument: &Instrument,
    ) -> Result<(), PipelineError> {
        self.opts.check_cancelled()?;
        let normalizer_version = self.adapter.normalizer_version();
        let mut changed = BTreeSet::new();
        instrument.time(Metric::LivePollNanos, || -> Result<(), PipelineError> {
            for file in &mut self.files {
                self.opts.check_cancelled()?;
                let Ok(stat) = std::fs::metadata(self.root.join(&file.relative_path)) else {
                    continue;
                };
                instrument.add(Metric::LivePollFiles, 1);
                let Some(evidence) = self.evidence.get(&file.relative_path) else {
                    continue;
                };
                let size = stat.len();
                let modified_ms = rosetta_capture::discovery::modified_ms(&stat);
                let behind = evidence.has_backlog
                    || evidence.behind(normalizer_version, size)
                    || file.modified_ms != modified_ms;
                if behind {
                    file.size = size;
                    file.modified_ms = modified_ms;
                    changed.insert(file.relative_path.clone());
                }
            }
            Ok(())
        })?;
        if changed.is_empty() {
            return Ok(());
        }
        // The writer version a skim reads from a file's head is not kept. The
        // one the source's first row recorded stands in for it, read for the
        // sources about to be streamed alone; a source that projected no row
        // has none to offer and waits for the inventory.
        let named: Vec<&str> = changed.iter().map(String::as_str).collect();
        let first_rows: HashMap<String, Option<String>> =
            rosetta_store::queries::known_sources(store.conn(), &self.runtime.id, &named, true)?
                .into_iter()
                .filter_map(|source| source.first_row.map(|row| (source.path, row.agent_version)))
                .collect();
        let mut subset = Vec::with_capacity(first_rows.len());
        for file in &mut self.files {
            if let Some(agent_version) = first_rows.get(&file.relative_path) {
                file.agent_version = agent_version.clone();
                subset.push(file.clone());
            }
        }
        // Catch-up never audits.
        let mut opts = self.opts.clone();
        opts.audit_files_per_run = 0;
        self.stream(store, &subset, &opts, instrument)
    }
}
