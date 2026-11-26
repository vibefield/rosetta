//! The first tail of a warm start: the sources a runtime's projection already
//! holds, caught up before the runtime's inventory is taken.
//!
//! An inventory reads the head and tail of every file of the runtime, so on
//! a large history a line appended while the daemon was down would otherwise
//! wait for all of them. This roster comes from the store's cursor rows and
//! the census discovery already took: no file is read to decide what to
//! tail, no source is admitted and no session is created. Anything this
//! roster leaves out is read exactly as before, by the catch-up that follows
//! the inventory.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};

use rosetta_adapter_support::{AgentAdapter, FileDiscipline, FileFormat, StreamDriver};
use rosetta_capture::ScannedFile;
use rosetta_core::rows::StreamState;
use rosetta_store::Store;
use rosetta_store::queries::KnownSource;

use super::{LiveRunner, PollEvidence};
use crate::checkpoint::PipeCheckpoint;
use crate::instrument::{Instrument, Metric};
use crate::meta::SessionFile;
use crate::{IngestOptions, PipelineError};

/// The roster of the sources this runner may tail before its inventory, and
/// the poll evidence of every known source's committed checkpoint, each
/// decoded once here.
pub(super) fn roster(
    adapter: &dyn AgentAdapter,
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
            opts,
        ) {
            files.push(file);
        }
    }
    // Newest first, as the inventory hands its roster over.
    files.sort_by_key(|file| Reverse(file.modified_ms));
    Ok((files, evidence))
}

/// One known source as the first tail may read it, or `None` when it waits
/// for the inventory.
fn early_source(
    adapter: &dyn AgentAdapter,
    source: &KnownSource,
    census: &HashMap<&str, &ScannedFile>,
    sole_source: bool,
    current_normalizer: bool,
    opts: &IngestOptions,
) -> Option<SessionFile> {
    // A session nothing has read is a first reading's, and one with several
    // sources settles its readiness across all of them: a pass over one of
    // them alone could mark it read while another is still unfinished.
    if source.stream_state == StreamState::Pending || !sole_source {
        return None;
    }
    // A replay under another normalizer, or of an expired checkpoint, reads
    // the whole file again: the inventory's runner does that, as before.
    if !current_normalizer {
        return None;
    }
    // Folder policy, by its own rule on the recorded working folder. A child
    // is also left out when an ancestor's folder is, which this row cannot
    // say, so under a policy only a session with no parent is tailed early.
    let policy = &opts.exclude_cwds;
    if !policy.is_empty()
        && (source.parent_session_id.is_some()
            || source
                .cwd
                .as_deref()
                .is_some_and(|cwd| policy.excludes(cwd)))
    {
        return None;
    }
    // A file the census names, read by lines as it is on disk. A transcript
    // whose bytes the adapter locates elsewhere needs the input plan only an
    // inventory composes.
    let scanned = census.get(source.path.as_str())?;
    if adapter.transcript_location(&source.path).is_some() {
        return None;
    }
    let stream = crate::discover::inventory_stream(adapter.layout(), scanned)?;
    if stream.id != source.stream
        || adapter.stream_driver(&stream.id) != Some(StreamDriver::JsonLines)
        || stream.file_format != FileFormat::Jsonl
        || stream.discipline != FileDiscipline::AppendOnly
    {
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

impl LiveRunner<'_> {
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
            rosetta_store::queries::known_sources(store.conn(), &self.runtime.id, Some(&named))?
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
