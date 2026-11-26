//! The live lane: keep the projection current while agents are running.
//!
//! Deliberately built ON TOP of the two existing phases instead of beside
//! them — a change hint re-runs `meta_ingest` (idempotent, state-preserving)
//! when a NEW file appears, and `stream_backfill` over just the changed
//! subset otherwise. Growing the topology must never change semantics: every
//! generation, audit, health, and crash rule the batch phases enforce applies
//! verbatim to live ticks, because live ticks ARE those phases.
//!
//! Recovery rules (capture::watch): events are hints that nominate paths;
//! the tailer's checkpoint decides what actually happened. A quiet or lying
//! watcher degrades to the stat poll, never to wrong data.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rosetta_adapter_support::AgentAdapter;
use rosetta_capture::{Ledger, SourceEvent, SourceEvents};
use rosetta_core::rows::RuntimeRow;
use rosetta_store::{Store, queries};

use crate::checkpoint::PipeCheckpoint;
use crate::instrument::{Instrument, Metric};
use crate::meta::{AdmissionSources, SessionFile, meta_ingest_into};
use crate::stream::{Readiness, StreamReport, stream_backfill_inner};
use crate::{IngestOptions, PipelineError};

#[derive(Debug, Clone)]
pub struct LiveOptions {
    /// How long one tick waits for a first event before going quiet.
    pub tick: Duration,
    /// Stat-scan fallback cadence — the watcher is never trusted to be the
    /// only signal. Poll passes also carry the rotating audit lane.
    pub poll_interval: Duration,
    /// Bounded coalescing: at most this many further events drain per tick.
    pub max_coalesced: usize,
}

impl Default for LiveOptions {
    fn default() -> Self {
        Self {
            tick: Duration::from_millis(250),
            poll_interval: Duration::from_secs(30),
            max_coalesced: 256,
        }
    }
}

#[derive(Debug, Default)]
pub struct LiveReport {
    pub ticks: u64,
    pub events: u64,
    /// Hints for paths no layout stream claims — watcher noise, dropped.
    pub hints_ignored: u64,
    pub rescans: u64,
    pub polls: u64,
    /// Meta re-runs triggered by a previously unknown file appearing.
    pub admissions: u64,
    pub stream: StreamReport,
}

/// One watcher hint mapped against an admitted roster — the single truth
/// table shared by the live runner's ticks and the cold scheduler's
/// mid-backfill drain, so the two lanes can never disagree about what a
/// path means.
#[derive(Debug, Default)]
pub struct HintMapping {
    /// Relative paths of admitted sources this hint nominates for streaming
    /// (the path itself, or a snapshot's virtual members).
    pub nominated: Vec<String>,
    /// Bounded meta must re-admit before streaming settles this: a claimed
    /// path no roster entry covers appeared, or a snapshot-backed physical
    /// source changed and its membership may have moved.
    pub needs_admission: bool,
}

/// Map one changed-path hint against the roster. Hints are nominations, not
/// facts: the tailer's checkpoint (or the snapshot revision) decides what
/// actually happened.
pub fn map_hint(
    adapter: &dyn AgentAdapter,
    files: &[SessionFile],
    relative_path: &str,
) -> HintMapping {
    // `-shm` is SQLite's shared-memory index, written by every reader — the
    // daemon's own snapshot open included — and says nothing about content.
    // Admitting it as a hint fed the watcher the daemon's own footsteps:
    // each snapshot pass touched `-shm`, which nominated the database again
    // and re-ran bounded meta, which opened the database again, forever —
    // starving every other cold source behind the live lane.
    if relative_path.ends_with("-shm") {
        return HintMapping {
            nominated: Vec::new(),
            needs_admission: false,
        };
    }
    let snapshot = snapshot_alias(adapter, relative_path);
    let hinted = snapshot.as_deref().unwrap_or(relative_path);
    let descendant_prefix = format!("{hinted}/");
    let nominated: Vec<String> = files
        .iter()
        .filter(|file| {
            file.input.as_ref().is_some_and(|input| input.claims(hinted))
                || file.relative_path == hinted
                // macOS FSEvents commonly reports only the containing
                // directory. An ancestor hint nominates its admitted children;
                // their cursor anchors still decide whether any source work is
                // actually needed.
                || file.relative_path.starts_with(&descendant_prefix)
                || physical_snapshot_path(file) == Some(hinted)
        })
        .map(|file| file.relative_path.clone())
        .collect();
    if !nominated.is_empty() {
        return HintMapping {
            needs_admission: snapshot.is_some()
                || files.iter().any(|file| {
                    nominated.contains(&file.relative_path)
                        && file
                            .input
                            .as_ref()
                            .is_some_and(|input| input.segments.is_empty())
                }),
            nominated,
        };
    }
    HintMapping {
        nominated,
        needs_admission: hint_claimed(adapter, relative_path),
    }
}

/// Coalesced directory hints nominate many quiet transcripts. Stat those
/// nominations before reading metadata; explicit file and snapshot hints
/// remain unconditional. A stamp-preserving rewrite hidden in a directory
/// hint stays the rotating audit's responsibility, as with a dropped hint.
pub fn map_changed_hint(
    adapter: &dyn AgentAdapter,
    files: &[SessionFile],
    root: &std::path::Path,
    relative_path: &str,
) -> HintMapping {
    let mut mapping = map_hint(adapter, files, relative_path);
    if mapping.nominated.is_empty()
        || mapping.needs_admission
        || mapping.nominated.iter().any(|path| path == relative_path)
    {
        return mapping;
    }
    let by_path: HashMap<_, _> = files
        .iter()
        .map(|file| (file.relative_path.as_str(), file))
        .collect();
    mapping.nominated.retain(|path| {
        let Some(file) = by_path.get(path.as_str()) else {
            return true;
        };
        if file.driver != rosetta_adapter_support::StreamDriver::JsonLines {
            return true;
        }
        let Ok(stat) = std::fs::metadata(root.join(path)) else {
            return true;
        };
        stat.len() != file.size
            || stat
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .is_none_or(|time| time.as_millis() as i64 != file.modified_ms)
    });
    mapping
}

/// What the stat poll compares a walked file against, taken from its cursor's
/// committed checkpoint: the normalizer that wrote it and the byte length its
/// tail observed. A runner keeps these in RAM, because reading and decoding
/// every checkpoint on every poll re-parses tens of megabytes of adapter state
/// for a large root only to recover two numbers the daemon itself wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollEvidence {
    /// `None` when the source has no cursor row or its checkpoint is expired.
    normalizer_version: Option<u32>,
    /// `None` before the first framed batch, and without a usable checkpoint.
    observed_len: Option<u64>,
    /// The previous batch stopped before the end of the readable records.
    /// A lone unterminated suffix can safely wait for another change.
    has_backlog: bool,
    input_stamp: Option<[u8; 32]>,
}

impl PollEvidence {
    fn stamp(text: Option<&str>) -> Option<[u8; 32]> {
        text.and_then(|text| blake3::Hash::from_hex(text).ok())
            .map(|hash| *hash.as_bytes())
    }

    /// The evidence of one cursor checkpoint as [`PipeCheckpoint::decode`]
    /// yields it; `None` is an absent or expired checkpoint.
    pub fn of(checkpoint: Option<&PipeCheckpoint>) -> Self {
        let tail = checkpoint.and_then(PipeCheckpoint::tail_checkpoint);
        Self {
            input_stamp: Self::stamp(
                checkpoint.and_then(|checkpoint| checkpoint.snapshot_stamp.as_deref()),
            ),
            normalizer_version: checkpoint.map(|checkpoint| checkpoint.normalizer_version),
            has_backlog: tail
                .as_ref()
                .is_some_and(|tail| tail.unread_len > tail.incomplete_suffix_len),
            observed_len: tail.map(|tail| tail.observed_len),
        }
    }

    /// Read one source's evidence from its committed cursor row.
    pub fn read(store: &Store, runtime_id: &str, path: &str) -> Result<Self, PipelineError> {
        let checkpoint = rosetta_store::queries::cursor_state(store.conn(), runtime_id, path)?
            .and_then(|cursor| PipeCheckpoint::decode(&cursor.checkpoint));
        Ok(Self::of(checkpoint.as_ref()))
    }

    /// Is a file of `size` bytes behind this evidence? An adapter semantic
    /// change counts too: quiet files must replay under a new normalizer, or
    /// an installed projection would keep the old interpretation until the
    /// source happened to grow or the rotating audit eventually reached it.
    fn behind(&self, normalizer_version: u32, size: u64) -> bool {
        self.normalizer_version
            .is_some_and(|written| written != normalizer_version)
            || self.observed_len != Some(size)
    }
}

/// Does any layout stream with a driver claim this path?
fn hint_claimed(adapter: &dyn AgentAdapter, relative_path: &str) -> bool {
    adapter
        .layout()
        .matching_stream(relative_path)
        .is_some_and(|stream| adapter.stream_driver(&stream.id).is_some())
}

/// Normalize a physical document/database hint to the source path whose
/// virtual membership and content must be reconciled. `-shm` never reaches
/// here — [`map_hint`] drops it before aliasing.
fn snapshot_alias(adapter: &dyn AgentAdapter, relative_path: &str) -> Option<String> {
    let base = ["-wal", "-journal"]
        .iter()
        .find_map(|suffix| relative_path.strip_suffix(suffix))
        .unwrap_or(relative_path);
    let stream = adapter
        .layout()
        .matching_stream(relative_path)
        .or_else(|| adapter.layout().matching_stream(base))?;
    match adapter.stream_driver(&stream.id)? {
        rosetta_adapter_support::StreamDriver::SqliteSnapshot => Some(base.to_string()),
        rosetta_adapter_support::StreamDriver::DocumentSnapshot => Some(relative_path.to_string()),
        rosetta_adapter_support::StreamDriver::JsonLines => None,
    }
}

/// One runtime's live loop, driven a tick at a time so a caller can
/// round-robin several runtimes over one store without threads.
pub struct LiveRunner<'a> {
    adapter: &'a dyn AgentAdapter,
    runtime: RuntimeRow,
    root: PathBuf,
    events: Box<dyn SourceEvents>,
    opts: IngestOptions,
    live: LiveOptions,
    files: Vec<SessionFile>,
    admission_sources: AdmissionSources,
    ledger: Option<Ledger>,
    last_poll: Instant,
    report: LiveReport,
    /// Physical paths that back virtual sources (databases, documents), by
    /// the (size, modified) the last poll saw. A physical file's PRESENCE is
    /// not admission evidence — meta already settled its membership — so the
    /// poll admits and nominates it only when these stats move.
    physical_seen: BTreeMap<String, (u64, i64)>,
    /// Each source's committed cursor evidence, by relative path. Only this
    /// runner writes its runtime's cursors, so an entry stays exact until the
    /// runner streams that source; it is forgotten just before, and the next
    /// poll reads whatever actually committed.
    evidence: HashMap<String, PollEvidence>,
    unfinished_sources: BTreeMap<String, BTreeSet<String>>,
    /// Tree roots [`LiveRunner::first_reading_step`] has offered once.
    first_reading_offered: BTreeSet<String>,
    /// The roster is only the sources the projection already held
    /// ([`LiveRunner::from_known_sources`]); no inventory has been taken yet.
    known_only: bool,
}

mod known;

impl<'a> LiveRunner<'a> {
    /// Index the root and become tickable. Watch-before-scan: construct the
    /// event source BEFORE calling this, so a write landing during the
    /// initial scan still produces a hint afterwards.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        adapter: &'a dyn AgentAdapter,
        runtime: RuntimeRow,
        root: PathBuf,
        events: Box<dyn SourceEvents>,
        store: &mut Store,
        opts: IngestOptions,
        live: LiveOptions,
        instrument: &Instrument,
    ) -> Result<Self, PipelineError> {
        Self::start_with_ledger(
            adapter, runtime, root, events, store, opts, live, None, instrument,
        )
    }

    /// [`LiveRunner::start`] with a raw ledger the runner owns: every meta
    /// batch and framed record from live ticks lands there first.
    #[allow(clippy::too_many_arguments)]
    pub fn start_with_ledger(
        adapter: &'a dyn AgentAdapter,
        runtime: RuntimeRow,
        root: PathBuf,
        events: Box<dyn SourceEvents>,
        store: &mut Store,
        opts: IngestOptions,
        live: LiveOptions,
        mut ledger: Option<Ledger>,
        instrument: &Instrument,
    ) -> Result<Self, PipelineError> {
        let (meta, files) = meta_ingest_into(
            adapter,
            &runtime,
            &root,
            store,
            &opts,
            instrument,
            ledger.as_mut(),
        )?;
        Ok(
            Self::resume_from_roster(adapter, runtime, root, events, files, opts, live, ledger)
                .with_admission_sources(meta.admission_sources),
        )
    }

    /// Enter the live lane from a roster skimmed by the immediately preceding
    /// backfill. The watcher must already be armed: queued hints cover changes
    /// since that skim, and the ordinary stat poll remains the recovery lane.
    /// This avoids re-reading every metadata source at the cold/live boundary.
    #[allow(clippy::too_many_arguments)]
    pub fn resume_from_roster(
        adapter: &'a dyn AgentAdapter,
        runtime: RuntimeRow,
        root: PathBuf,
        events: Box<dyn SourceEvents>,
        files: Vec<SessionFile>,
        opts: IngestOptions,
        live: LiveOptions,
        ledger: Option<Ledger>,
    ) -> Self {
        Self {
            adapter,
            runtime,
            root,
            events,
            opts,
            live,
            files,
            admission_sources: AdmissionSources::default(),
            ledger,
            last_poll: Instant::now(),
            report: LiveReport::default(),
            physical_seen: BTreeMap::new(),
            evidence: HashMap::new(),
            unfinished_sources: BTreeMap::new(),
            first_reading_offered: BTreeSet::new(),
            known_only: false,
        }
    }

    /// Enter the live lane from the sources this runtime's projection already
    /// holds, before any inventory is taken, so that a restart tails what it
    /// knows before it reads the head and tail of every file it has.
    ///
    /// `known` is the store's [`rosetta_store::queries::known_sources`] of
    /// the paths [`LiveRunner::first_tail_paths`] names, and `census` the
    /// file names and stats discovery already took. Nothing is read to decide
    /// what to tail. A source is kept only when the census names its file,
    /// its stream is a plain transcript read by lines, its session is read
    /// whole (indexed) and has no other source among `known`, its checkpoint
    /// was written by this normalizer, and the folder policy keeps its
    /// session; a kept source is streamed only when it projected a row, whose
    /// writer version stands in for the one a skim reads from the file's head.
    /// Every other source waits for the inventory's roster, which
    /// [`LiveRunner::take_inventory`] hands over. Every checkpoint read is
    /// kept as poll evidence, so no catch-up of this runner reads a cursor
    /// row the statement already returned; the catch-up after the inventory
    /// reads every other source's from its cursor row once, as before.
    ///
    /// Until that hand-over, [`LiveRunner::catch_up`] tails only this roster
    /// and admits nothing (see [`LiveRunner::catch_up`]).
    #[allow(clippy::too_many_arguments)]
    pub fn from_known_sources(
        adapter: &'a dyn AgentAdapter,
        runtime: RuntimeRow,
        root: PathBuf,
        events: Box<dyn SourceEvents>,
        known: Vec<rosetta_store::queries::KnownSource>,
        census: &[rosetta_capture::ScannedFile],
        opts: IngestOptions,
        live: LiveOptions,
        ledger: Option<Ledger>,
        instrument: &Instrument,
    ) -> Result<Self, PipelineError> {
        let (files, evidence) = instrument.time(Metric::LivePollCheckpointNanos, || {
            known::roster(adapter, &known, census, &opts)
        })?;
        let mut runner =
            Self::resume_from_roster(adapter, runtime, root, events, files, opts, live, ledger)
                .with_poll_evidence(evidence);
        runner.known_only = true;
        Ok(runner)
    }

    /// Hand a runner built by [`LiveRunner::from_known_sources`] the roster
    /// and dependency index of the inventory taken after its first tail, in
    /// place of its own. Its watcher, ledger, poll evidence and readiness
    /// bookkeeping carry over: the cursors decide what is new, so nothing
    /// the first tail read is streamed again. The first poll that follows
    /// sees every path outside the roster afresh, as it does after
    /// [`LiveRunner::resume_from_roster`].
    pub fn take_inventory(&mut self, files: Vec<SessionFile>, admission_sources: AdmissionSources) {
        self.files = files;
        self.admission_sources = admission_sources;
        self.physical_seen.clear();
        self.known_only = false;
    }

    /// The runner's raw ledger, lent to an inventory taken while the runner
    /// waits for its roster: the ledger keeps one owner.
    pub fn ledger_mut(&mut self) -> Option<&mut Ledger> {
        self.ledger.as_mut()
    }

    /// Hand the stat poll the evidence of checkpoints a cold writer has just
    /// committed for this roster, so the startup catch-up decodes none of
    /// them. Committed values only: the poll trusts an entry exactly as if it
    /// had read that cursor row itself.
    pub fn with_poll_evidence(mut self, evidence: HashMap<String, PollEvidence>) -> Self {
        self.evidence = evidence;
        self
    }

    /// Carry the full skim's dependency index across the cold/live handoff,
    /// including withheld sources that still govern sibling/child policy.
    pub fn with_admission_sources(mut self, sources: AdmissionSources) -> Self {
        self.admission_sources = sources;
        self
    }

    pub fn report(&self) -> &LiveReport {
        &self.report
    }

    /// Immutable ledger segments eligible for concurrent container maintenance.
    /// The owner must retain its projection lock while using this snapshot.
    pub fn closed_ledger_segments(&self) -> Result<Vec<PathBuf>, PipelineError> {
        self.ledger.as_ref().map_or_else(
            || Ok(Vec::new()),
            |ledger| ledger.closed_segment_paths().map_err(PipelineError::from),
        )
    }

    pub fn into_report(self) -> LiveReport {
        self.report
    }

    /// One tick: wait for hints, coalesce, fall back to the stat poll when
    /// due, admit new files via meta, and stream exactly the changed subset.
    pub fn tick(
        &mut self,
        store: &mut Store,
        instrument: &Instrument,
    ) -> Result<(), PipelineError> {
        self.tick_inner(store, instrument, self.live.tick, false, true)
            .map(|_| ())
    }

    // @atlas step live.map
    /// Drain ready hints and run due recovery work without waiting on this
    /// runtime. A shared writer waits once on `rosetta_capture::SourceWake`
    /// between passes, and publishes committed effects after each runner.
    /// Returns true when the coalescing budget was exhausted: more hints may
    /// remain, so make another fair pass before waiting again.
    pub fn tick_ready(
        &mut self,
        store: &mut Store,
        instrument: &Instrument,
    ) -> Result<bool, PipelineError> {
        self.tick_inner(store, instrument, Duration::ZERO, false, true)
    }

    /// Perform the process-start handoff without sleeping: drain every queued
    /// watcher hint and force the stat-poll recovery lane once. This closes the
    /// gap between the preceding bounded skim/backfill and the ordinary live
    /// cadence, including writes that landed while the daemon was offline or
    /// while a private cold projection was being published. Rotating audits
    /// remain on normal poll ticks; startup catch-up considers changed evidence
    /// and sessions whose readiness still needs settling.
    ///
    /// A runner that holds only its projection's known sources
    /// ([`LiveRunner::from_known_sources`]) catches up those alone: it stats
    /// each one, streams the ones behind their committed evidence, and leaves
    /// its watcher's hints queued, every path outside its roster unvisited
    /// and every admission to the catch-up that follows the inventory.
    pub fn catch_up(
        &mut self,
        store: &mut Store,
        instrument: &Instrument,
    ) -> Result<(), PipelineError> {
        if self.known_only {
            return self.tail_known(store, instrument);
        }
        self.tick_inner(store, instrument, Duration::ZERO, true, false)
            .map(|_| ())
    }

    /// One bounded piece of a first reading: the sources of sessions nothing
    /// has read yet (`pending`), whole trees at a time, newest first, until
    /// `budget_bytes` of them are nominated. Each call commits and settles
    /// what it read, so those conversations open before the next piece starts
    /// and no call holds more than its budget's worth of a history.
    ///
    /// Returns whether it read anything. A tree is offered once per runner:
    /// one whose readiness waits on something outside its own sources is left
    /// to [`LiveRunner::catch_up`], which the caller runs when this answers
    /// false and which re-evaluates every unfinished session as before.
    pub fn first_reading_step(
        &mut self,
        store: &mut Store,
        instrument: &Instrument,
        budget_bytes: u64,
    ) -> Result<bool, PipelineError> {
        self.opts.check_cancelled()?;
        let pending = queries::pending_runtime_sessions(store.conn(), &self.runtime.id)?;
        if pending.is_empty() {
            return Ok(false);
        }
        // A tree is its root's sources and every session filed under it.
        let mut trees: BTreeMap<&str, (i64, u64, Vec<&SessionFile>)> = BTreeMap::new();
        // A ledger-only source (it admits no session of its own) rides with
        // the parent it names.
        for file in &self.files {
            let root = file.tree_parent.as_deref().unwrap_or(&file.session_id);
            let tree = trees.entry(root).or_default();
            tree.0 = tree.0.max(file.modified_ms);
            tree.1 = tree.1.saturating_add(file.read_len());
            tree.2.push(file);
        }
        let mut owed: Vec<(&str, i64, u64, Vec<&SessionFile>)> = trees
            .into_iter()
            .filter(|(root, (_, _, files))| {
                !self.first_reading_offered.contains(*root)
                    && files.iter().any(|file| pending.contains(&file.session_id))
            })
            .map(|(root, (newest, bytes, files))| (root, newest, bytes, files))
            .collect();
        if owed.is_empty() {
            return Ok(false);
        }
        owed.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        let mut changed = BTreeSet::new();
        let mut offered = Vec::new();
        let mut taken = 0u64;
        for (root, _, bytes, files) in owed {
            if !changed.is_empty() && taken.saturating_add(bytes) > budget_bytes {
                break;
            }
            taken = taken.saturating_add(bytes);
            offered.push(root.to_owned());
            changed.extend(files.iter().map(|file| file.relative_path.clone()));
        }
        self.first_reading_offered.extend(offered);
        self.report.ticks += 1;
        self.settle(store, changed, false, false, instrument)?;
        Ok(true)
    }

    fn tick_inner(
        &mut self,
        store: &mut Store,
        instrument: &Instrument,
        initial_wait: Duration,
        force_poll: bool,
        run_audit: bool,
    ) -> Result<bool, PipelineError> {
        self.report.ticks += 1;
        self.opts.check_cancelled()?;
        let mut changed: BTreeSet<String> = BTreeSet::new();
        if force_poll {
            // A live batch commits its file checkpoints before it settles
            // session readiness. A killed worker may leave a fully consumed
            // file Pending, with no stat change to nominate it next time.
            // Re-evaluate all admitted sibling sources from their cursors so
            // an incomplete tail can still keep the session Streaming.
            let unfinished = queries::unfinished_runtime_sessions(store.conn(), &self.runtime.id)?;
            if !unfinished.is_empty() {
                changed.extend(
                    self.files
                        .iter()
                        .filter(|file| unfinished.contains(&file.session_id))
                        .map(|file| file.relative_path.clone()),
                );
                for (session, path) in
                    queries::unfinished_session_sources(store.conn(), &self.runtime.id)?
                {
                    self.opts.check_cancelled()?;
                    if changed.contains(&path) {
                        continue;
                    }
                    // A complete archived source can stay offline. A partial
                    // or unbound cursor still owns a share of readiness until
                    // that source returns and an ordinary pass completes it.
                    let Some(cursor) =
                        queries::cursor_state(store.conn(), &self.runtime.id, &path)?
                    else {
                        continue;
                    };
                    let complete =
                        PipeCheckpoint::decode(&cursor.checkpoint).is_some_and(|checkpoint| {
                            cursor.active_generation > 0
                                && cursor.active_generation == cursor.highest_generation
                                && checkpoint.source_generation == cursor.active_generation
                                && checkpoint.generation_clean
                                && (checkpoint.snapshot_revision.is_some()
                                    || checkpoint
                                        .tail_checkpoint()
                                        .is_some_and(|tail| tail.unread_len == 0))
                        });
                    if !complete {
                        self.unfinished_sources
                            .entry(session)
                            .or_default()
                            .insert(path);
                    }
                }
            }
        }
        // Older callers can hand over only the admitted roster. Bootstrap
        // its withheld dependencies once before any policy-protected capture.
        let mut needs_admission =
            !self.opts.exclude_cwds.is_empty() && !self.admission_sources.is_complete();
        let mut poll_due = force_poll || self.last_poll.elapsed() >= self.live.poll_interval;

        let mut budget = self.live.max_coalesced;
        let mut wait = initial_wait;
        while budget > 0 {
            let Some(event) = self.events.next_event(wait) else {
                break;
            };
            // Only the first receive blocks; the rest is a bounded drain.
            wait = Duration::ZERO;
            budget -= 1;
            self.report.events += 1;
            match event {
                SourceEvent::Changed(path) => {
                    let mapping = instrument.time(Metric::LiveHintNanos, || {
                        if self.opts.exclude_cwds.is_empty() {
                            map_hint(self.adapter, &self.files, &path)
                        } else {
                            map_changed_hint(self.adapter, &self.files, &self.root, &path)
                        }
                    });
                    if mapping.nominated.is_empty() && !mapping.needs_admission {
                        self.report.hints_ignored += 1;
                    }
                    changed.extend(mapping.nominated);
                    needs_admission |= mapping.needs_admission;
                }
                SourceEvent::Rescan => {
                    self.report.rescans += 1;
                    poll_due = true;
                }
            }
        }

        if poll_due && !force_poll && (!changed.is_empty() || needs_admission) {
            // The stat poll walks and stats every source of the root. What
            // the watcher nominated commits first, so a hinted line never
            // waits for that walk; the poll then judges those sources
            // against the cursors this pass committed, as a later tick's
            // poll would. Catch-up keeps one pass: it is not a hinted write.
            self.settle(
                store,
                std::mem::take(&mut changed),
                std::mem::take(&mut needs_admission),
                false,
                instrument,
            )?;
        }
        if poll_due {
            instrument.time(Metric::LivePollNanos, || {
                self.poll(store, &mut changed, &mut needs_admission, instrument)
            })?;
        }
        self.settle(
            store,
            changed,
            needs_admission,
            run_audit && poll_due,
            instrument,
        )?;
        Ok(budget == 0 && self.live.max_coalesced > 0)
    }

    /// Act on one tick's nominations: admit or restat, stream exactly the
    /// changed subset, then carry the rotating audit when the tick polled.
    fn settle(
        &mut self,
        store: &mut Store,
        mut changed: BTreeSet<String>,
        mut needs_admission: bool,
        audit: bool,
        instrument: &Instrument,
    ) -> Result<(), PipelineError> {
        if !needs_admission {
            for file in self
                .files
                .iter()
                .filter(|file| changed.contains(&file.relative_path))
            {
                if let Some(input) = &file.input {
                    match input.headers_match(&self.root) {
                        Ok(true) => {}
                        Ok(false) => {
                            needs_admission = true;
                            break;
                        }
                        Err(error) if error.incomplete_input() => {
                            needs_admission = true;
                            break;
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }
        if needs_admission {
            instrument.time(Metric::LiveAdmitNanos, || {
                self.admit(store, &mut changed, instrument)
            })?;
        } else if !changed.is_empty() {
            self.restat(&changed);
        }

        if !changed.is_empty() {
            let mut subset: Vec<SessionFile> = self
                .files
                .iter()
                .filter(|file| changed.contains(&file.relative_path))
                .cloned()
                .collect();
            if !needs_admission {
                subset = self.recheck(store, subset, instrument)?;
            }
            // Catch-up never audits: forcing a replay of exactly the files
            // that are actively growing would be the worst possible pick.
            let mut opts = self.opts.clone();
            opts.audit_files_per_run = 0;
            self.stream(store, &subset, &opts, instrument)?;
        }

        // The rotating audit rides poll ticks and sweeps ALL known files —
        // its duty cycle is poll_interval × (files ÷ audit_files_per_run).
        // The picks come from the store's own rotation state, so restarting
        // the process never restarts the sweep.
        if audit && self.opts.audit_files_per_run > 0 {
            let audit_candidates: Vec<&SessionFile> = self
                .files
                .iter()
                .filter(|file| file.driver == rosetta_adapter_support::StreamDriver::JsonLines)
                .collect();
            let picks = crate::stream::rotating_audit_paths(
                store,
                &self.runtime.id,
                &audit_candidates,
                self.opts.audit_files_per_run,
            )?;
            let audit_subset: Vec<SessionFile> = self
                .files
                .iter()
                .filter(|file| picks.contains(&file.relative_path))
                .cloned()
                .collect();
            let audit_subset = self.recheck(store, audit_subset, instrument)?;
            if !audit_subset.is_empty() {
                let opts = self.opts.clone();
                self.stream(store, &audit_subset, &opts, instrument)?;
            }
        }
        Ok(())
    }

    /// Hints and audits use the same session-wide gate. Reading metadata
    /// here does not append another metadata batch on every transcript write.
    fn recheck(
        &mut self,
        store: &mut Store,
        files: Vec<SessionFile>,
        instrument: &Instrument,
    ) -> Result<Vec<SessionFile>, PipelineError> {
        if self.opts.exclude_cwds.is_empty() || files.is_empty() {
            return Ok(files);
        }
        let check = self.admission_sources.recheck(
            self.adapter,
            &self.runtime,
            &self.root,
            store,
            &files,
            &self.opts,
            instrument,
        )?;
        if !check.excluded_sessions.is_empty() {
            self.files.retain(|file| {
                if !check.excluded_sessions.contains(&file.session_id) {
                    return true;
                }
                if file.driver == rosetta_adapter_support::StreamDriver::JsonLines {
                    // Retirement is already an admission decision. A quiet
                    // retired file must not look newly discovered on the next poll.
                    self.physical_seen
                        .insert(file.relative_path.clone(), (file.size, file.modified_ms));
                }
                false
            });
        }
        if check.requires_admission {
            let mut changed = files
                .iter()
                .map(|file| file.relative_path.clone())
                .collect();
            self.admit(store, &mut changed, instrument)?;
            return Ok(self
                .files
                .iter()
                .filter(|file| changed.contains(&file.relative_path))
                .cloned()
                .collect());
        }
        Ok(check.files)
    }

    /// Stream `files` through the ordinary backfill phase. Any of them may
    /// commit a new checkpoint — or roll one back — so their poll evidence is
    /// forgotten first, whatever the outcome, and the next poll reads what
    /// actually committed.
    fn stream(
        &mut self,
        store: &mut Store,
        files: &[SessionFile],
        opts: &IngestOptions,
        instrument: &Instrument,
    ) -> Result<(), PipelineError> {
        for file in files {
            self.evidence.remove(&file.relative_path);
        }
        let outcome = instrument.time(Metric::LiveStreamNanos, || {
            stream_backfill_inner(
                self.adapter,
                &self.runtime,
                &self.root,
                store,
                files,
                opts,
                instrument,
                self.ledger.as_mut(),
                Readiness::Live(&mut self.unfinished_sources),
            )
        })?;
        self.report.stream.merge_from(&outcome);
        Ok(())
    }

    /// One roster source's committed evidence: from RAM when this runner
    /// holds it, otherwise read from its cursor row once and kept.
    fn committed_evidence(
        &mut self,
        store: &Store,
        path: &str,
        instrument: &Instrument,
    ) -> Result<PollEvidence, PipelineError> {
        if let Some(evidence) = self.evidence.get(path).copied() {
            // Debug builds (every test) re-derive each entry from its cursor
            // row: the RAM copy is exact only while no one else writes it.
            debug_assert_eq!(
                PollEvidence::read(store, &self.runtime.id, path).ok(),
                Some(evidence),
                "poll evidence for {path} diverged from its committed cursor"
            );
            return Ok(evidence);
        }
        instrument.add(Metric::LivePollCursorReads, 1);
        let evidence = PollEvidence::read(store, &self.runtime.id, path)?;
        self.evidence.insert(path.to_owned(), evidence);
        Ok(evidence)
    }

    /// Stat scan: the fallback signal, and it must be self-healing — it
    /// compares each file against its CURSOR's observed length, not against
    /// whatever this process last saw. Any growth the watcher missed (before
    /// this process even started, or during a dropped event) is caught here;
    /// a touched mtime at the same size is offered to the stream too, where
    /// the checkpoint anchor decides. Same-size same-mtime rewrites remain
    /// the rotating audit's job, which rides along on poll passes.
    fn poll(
        &mut self,
        store: &mut Store,
        changed: &mut BTreeSet<String>,
        needs_admission: &mut bool,
        instrument: &Instrument,
    ) -> Result<(), PipelineError> {
        self.report.polls += 1;
        self.last_poll = Instant::now();
        let layout = self.adapter.layout();
        // Inventory-only streams cannot nominate a source or trigger
        // admission. Keep them out of the stat work and the file cap, and
        // never read a directory only they could claim.
        let driven = |stream: &rosetta_adapter_support::StreamSpec| {
            self.adapter.stream_driver(&stream.id).is_some()
        };
        let walk = instrument.time(Metric::LivePollWalkNanos, || {
            rosetta_capture::walk_pruned(
                &self.root,
                self.opts.max_files,
                |dir| layout.may_claim_below(dir, driven),
                |path| layout.matching_stream(path).is_some_and(driven),
            )
        })?;
        let mut walk = walk;
        let mut seen = BTreeSet::new();
        walk.files.retain_mut(|file| {
            if let Some(location) = self.adapter.transcript_location(&file.relative_path) {
                file.relative_path = location.logical_path;
            }
            seen.insert(file.relative_path.clone())
        });
        instrument.add(Metric::LivePollFiles, walk.files.len() as u64);
        // Index once per poll instead of scanning the whole admitted roster
        // for every physical file. Preserve the old first-match behavior if
        // a roster ever contains duplicate paths.
        let mut by_path = BTreeMap::new();
        for (index, file) in self.files.iter().enumerate() {
            by_path.entry(file.relative_path.clone()).or_insert(index);
        }
        let normalizer_version = self.adapter.normalizer_version();
        for walked in &walk.files {
            self.opts.check_cancelled()?;
            match by_path.get(&walked.relative_path).copied() {
                Some(index) => {
                    let evidence = instrument.time(Metric::LivePollCheckpointNanos, || {
                        self.committed_evidence(store, &walked.relative_path, instrument)
                    })?;
                    let known = &mut self.files[index];
                    let touched = known.modified_ms != walked.modified_ms;
                    let behind = evidence.has_backlog
                        || if let Some(input) = &known.input {
                            if input.segments.is_empty() && (touched || known.size != walked.size) {
                                *needs_admission = true;
                            }
                            evidence.normalizer_version != Some(normalizer_version)
                                || evidence.input_stamp
                                    != PollEvidence::stamp(input.stamp(&self.root)?.as_deref())
                        } else {
                            evidence.behind(normalizer_version, walked.size) || touched
                        };
                    if behind {
                        known.size = walked.size;
                        known.modified_ms = walked.modified_ms;
                        changed.insert(known.relative_path.clone());
                    }
                }
                None => {
                    // A path outside the roster: a database or document
                    // backing virtual sources, a file meta judged and
                    // withheld (unidentified), or a genuinely new claim the
                    // watcher missed. PRESENCE is not evidence for any of
                    // them — treating it as such re-ran bounded meta and
                    // ledgered a full meta batch on every poll, forever, on
                    // an idle machine. Evidence is a FIRST sighting (the
                    // missed-creation recovery lane — once) or MOVEMENT
                    // since the last poll (content changed: re-check
                    // membership, retry identification).
                    let stats = (walked.size, walked.modified_ms);
                    let seen = self.physical_seen.get(&walked.relative_path);
                    let moved = seen.is_some_and(|seen| *seen != stats);
                    let first = seen.is_none();
                    self.physical_seen
                        .insert(walked.relative_path.clone(), stats);
                    if !(first || moved) {
                        continue;
                    }
                    let mapping = map_hint(self.adapter, &self.files, &walked.relative_path);
                    if moved {
                        changed.extend(mapping.nominated);
                        *needs_admission |= mapping.needs_admission;
                    } else if mapping.nominated.is_empty() {
                        // First sighting of a path meta yielded no source
                        // for: the one-shot recovery admission. A first
                        // sighting with KNOWN membership seeds silently —
                        // meta ran strictly before this runner existed.
                        *needs_admission |= mapping.needs_admission;
                    }
                }
            }
        }
        let present: BTreeSet<&str> = walk
            .files
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect();
        let missing_snapshots: BTreeSet<String> = self
            .files
            .iter()
            .filter_map(physical_snapshot_path)
            .filter(|path| !present.contains(path))
            .map(str::to_owned)
            .collect();
        for physical in missing_snapshots {
            changed.extend(
                self.files
                    .iter()
                    .filter(|file| physical_snapshot_path(file) == Some(physical.as_str()))
                    .map(|file| file.relative_path.clone()),
            );
            *needs_admission = true;
        }
        Ok(())
    }

    /// A previously unknown claimed file appeared: re-run the meta phase (it
    /// is idempotent and preserves stream state) and stream whatever is new.
    fn admit(
        &mut self,
        store: &mut Store,
        changed: &mut BTreeSet<String>,
        instrument: &Instrument,
    ) -> Result<(), PipelineError> {
        self.report.admissions += 1;
        let (meta, fresh) = meta_ingest_into(
            self.adapter,
            &self.runtime,
            &self.root,
            store,
            &self.opts,
            instrument,
            self.ledger.as_mut(),
        )?;
        self.admission_sources = meta.admission_sources;
        // An admission is a whole inventory: the roster is no longer only
        // what the projection held.
        self.known_only = false;
        for file in &fresh {
            self.opts.check_cancelled()?;
            let known = self
                .files
                .iter()
                .any(|old| old.relative_path == file.relative_path && old.input == file.input);
            if !known {
                changed.insert(file.relative_path.clone());
            }
        }
        self.files = fresh;
        Ok(())
    }

    /// Refresh the stats of hinted files so cursor timestamps and queue order
    /// reflect the present, and deletions surface as Missing in the tailer.
    fn restat(&mut self, changed: &BTreeSet<String>) {
        for file in &mut self.files {
            if !changed.contains(&file.relative_path) {
                continue;
            }
            if let Ok(metadata) = std::fs::metadata(self.root.join(&file.relative_path)) {
                file.size = metadata.len();
                file.modified_ms = rosetta_capture::discovery::modified_ms(&metadata);
            }
        }
    }
}

fn physical_snapshot_path(file: &SessionFile) -> Option<&str> {
    match file.driver {
        rosetta_adapter_support::StreamDriver::DocumentSnapshot => {
            crate::document::virtual_document_path(&file.relative_path)
        }
        rosetta_adapter_support::StreamDriver::SqliteSnapshot => {
            crate::snapshot::virtual_db_path(&file.relative_path)
        }
        rosetta_adapter_support::StreamDriver::JsonLines => None,
    }
}

/// Run one runtime's live loop for a bounded number of ticks (tests, smoke
/// runs) or forever (`None`) until the process ends — the crash protocol
/// makes a hard kill safe by construction.
#[allow(clippy::too_many_arguments)]
pub fn stream_live(
    adapter: &dyn AgentAdapter,
    runtime: RuntimeRow,
    root: PathBuf,
    events: Box<dyn SourceEvents>,
    store: &mut Store,
    opts: IngestOptions,
    live: LiveOptions,
    max_ticks: Option<u64>,
    instrument: &Instrument,
) -> Result<LiveReport, PipelineError> {
    let mut runner = LiveRunner::start(
        adapter, runtime, root, events, store, opts, live, instrument,
    )?;
    let mut remaining = max_ticks;
    loop {
        match &mut remaining {
            Some(0) => break,
            Some(count) => *count -= 1,
            None => {}
        }
        runner.tick(store, instrument)?;
    }
    Ok(runner.into_report())
}

#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;
