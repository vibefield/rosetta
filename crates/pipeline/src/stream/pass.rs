//! One pass over one JSONL source as a resumable state machine.
//!
//! [`IngestPass`] holds every local of a pass: the cursor's CAS expectation,
//! generations, the tail checkpoint, the ledger watermark, the adapter's
//! normalization context and the starter-budget arithmetic. [`IngestPass::begin`]
//! sets it up from the cursor row, [`IngestPass::step`] reads and normalizes
//! one tail batch into exactly what the pass hands the raw ledger and then the
//! planner ([`PassOutput`]), and [`IngestPass::committed`] advances it once the
//! planner accepted that batch. `step` touches neither the planner nor the
//! ledger, so everything upstream of the first ledger call can run away from
//! the thread that owns them; [`super::ingest_file`] is the serial driver.

use std::path::{Path, PathBuf};

use rosetta_adapter_support::{AgentAdapter, LineStatus, NormalizeCtx};
use rosetta_capture::{
    CommittedVerification, TailCheckpoint, TailConfig, TailItem, TailRead, Tailer, Transition,
};
use rosetta_core::IngestOp;
use rosetta_core::fold::CumulativeUsage;
use rosetta_core::rows::{DriftFact, RuntimeRow};
use rosetta_store::{Batch, CheckpointUpdate, SourceMode, SourceWrite, Store, StoreError, queries};

use super::{
    FilePass, PassMode, StreamReport, merge_stats, over_projection_limit, quarantined_record,
};
use crate::checkpoint::PipeCheckpoint;
use crate::instrument::{Instrument, Metric};
use crate::meta::SessionFile;
use crate::presented_media::Fallback;
use crate::presented_media::prior::{Loaded, PriorCaptures};
use crate::{IngestOptions, PipelineError, SliceBudget};

/// What one [`IngestPass::step`] produced.
pub(crate) enum PassStep {
    /// One batch for the raw ledger, then the planner, in that order.
    Batch(PassOutput),
    /// The pass ended without another batch.
    Finished(FilePass, ReportDelta),
}

/// Exactly what a pass hands the raw ledger and the planner for one batch.
pub(crate) struct PassOutput {
    pub(crate) raw: RawOut,
    /// The ops, the CAS checkpoint update and the source write.
    pub(crate) batch: Batch,
    pub(crate) deltas: ReportDelta,
}

/// One batch's raw ledger work: its records not yet ledgered, then an
/// optional seal of the generation.
pub(crate) struct RawOut {
    pub(crate) generation: u64,
    pub(crate) records: Vec<(u64, Vec<u8>)>,
    pub(crate) documents: Vec<(u64, rosetta_capture::CapturedDocument)>,
    /// `Some(generation_clean)` when this batch completes a raw-complete
    /// generation that is not already active.
    pub(crate) seal: Option<bool>,
}

/// The [`StreamReport`] counters one step moves, merged by the driver.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReportDelta {
    pub(crate) files_missing: usize,
    pub(crate) retries_exhausted: u64,
    pub(crate) generations_restarted: u64,
    pub(crate) records: u64,
    pub(crate) payload_bytes: u64,
    pub(crate) parsed: u64,
    pub(crate) unknown: u64,
    pub(crate) hard_errors: u64,
    pub(crate) oversized: u64,
    pub(crate) quarantined: u64,
    /// The largest framed record the step read (measurement only: the
    /// capture clock's; no report counter).
    pub(crate) max_record_bytes: u64,
}

impl ReportDelta {
    pub(crate) fn merge_into(&self, report: &mut StreamReport) {
        report.files_missing += self.files_missing;
        report.retries_exhausted += self.retries_exhausted;
        report.generations_restarted += self.generations_restarted;
        report.records += self.records;
        report.payload_bytes += self.payload_bytes;
        report.parsed += self.parsed;
        report.unknown += self.unknown;
        report.hard_errors += self.hard_errors;
        report.oversized += self.oversized;
        report.quarantined += self.quarantined;
    }
}

/// What [`IngestPass::committed`] advances to once the planner accepts the
/// batch [`IngestPass::step`] produced.
struct Staged {
    next_blob: String,
    mode: SourceMode,
    tail: TailCheckpoint,
    budget_stop: bool,
    more_available: bool,
    /// The generation ended because the file could not be read any further.
    stopped_short: bool,
}

pub(crate) struct IngestPass {
    path: PathBuf,
    input_root: PathBuf,
    input: Option<rosetta_capture::input::OpenedInput>,
    /// Used only when opening a resumed logical transcript for the first time.
    previous_input_stamp: Option<String>,
    cursor_id: i64,
    /// The planner's exact stored checkpoint: the next batch's CAS expectation.
    prev_blob: String,
    active_generation: u64,
    highest_generation: u64,
    tail: Option<TailCheckpoint>,
    /// Records below this offset of the current generation are already in
    /// the raw ledger.
    ledgered_through: u64,
    ctx: NormalizeCtx,
    source_generation: u64,
    next_source_sequence: u64,
    generation_clean: bool,
    generation_raw_complete: bool,
    budget: Option<SliceBudget>,
    budget_tailer: Option<Tailer>,
    budget_bytes: u64,
    budget_records: u64,
    /// [`IngestOptions::private_build`].
    private_build: bool,
    /// The logical end each read stops at ([`IngestOptions::cut_bounded`]):
    /// the source's metadata cut, until a rewrite drops it for the rest of
    /// the pass.
    ceiling: Option<u64>,
    /// The last read stopped at the ceiling before any complete record, with
    /// bytes past it: the cut falls at or inside the opening record. The
    /// skim's one-record identity fallback reads a fresh handle, so it can
    /// name a session from bytes past the cut; nothing of that session's
    /// content is inside the cut. Like an unfinished record, this holds the
    /// pass short of complete (the session publishes Streaming), and the
    /// live runner lands the rest.
    cut_before_first_record: bool,
    retries: u32,
    force_replay: bool,
    staged: Option<Staged>,
    /// The pass resumed a generation whose checkpoint has no tail (a rebuild
    /// or a stopped-source activation wrote it), or one such a pass committed
    /// before it reached the end of the file ([`PipeCheckpoint::reframing`]),
    /// so it reads records the ledger already holds for this generation, and
    /// their media frames.
    reframes: bool,
    /// Where this source's earlier media captures are read from: set by the
    /// serial driver that holds a ledger, never on a pooled worker.
    prior: Option<PriorCaptures>,
    /// Those captures, loaded once per generation of a pass: at the first
    /// fact of a pass that can meet earlier frames, otherwise at the first
    /// sent file append growth could not capture. Dropped when the
    /// generation restarts.
    loaded: Option<Loaded>,
}

impl IngestPass {
    /// Set a pass up from the file's cursor row. Pure: no planner, no ledger,
    /// no source IO.
    pub(crate) fn begin(
        adapter: &dyn AgentAdapter,
        runtime: &RuntimeRow,
        root: &Path,
        file: &SessionFile,
        opts: &IngestOptions,
        cursor: queries::CursorState,
        mode: PassMode,
    ) -> Result<Self, PipelineError> {
        if cursor.session_id != file.projected_session_id() {
            return Err(PipelineError::Config(format!(
                "source {} moved from projected session {:?} to {}",
                file.relative_path, cursor.session_id, file.session_id
            )));
        }
        let cursor_id = cursor.id;
        let prev_blob = cursor.checkpoint;
        let active_generation = cursor.active_generation;
        // Decode the adapter state once. Even a stale normalizer reserves
        // its generation when the checkpoint belongs to this source.
        let checkpoint = PipeCheckpoint::decode(&prev_blob).filter(|checkpoint| {
            checkpoint.session_id == file.session_id && checkpoint.stream_id == file.stream_id
        });
        let highest_generation = cursor.highest_generation.max(
            checkpoint
                .as_ref()
                .map_or(0, |checkpoint| checkpoint.source_generation),
        );

        // An expired blob (undecodable, foreign version, or a cursor row that
        // belongs to a different session id) means full replay from byte zero —
        // deterministic ids make the replay idempotent.
        let resumed = checkpoint
            .filter(|checkpoint| {
                checkpoint.normalizer_version == adapter.normalizer_version()
                    // An unactivated generation may have process-local tool join
                    // state. After restart, replay it from byte zero instead of
                    // pretending SQLite was its reconciliation journal.
                    && checkpoint.source_generation == active_generation
            })
            .and_then(|checkpoint| {
                adapter
                    .restore_state(checkpoint.adapter_state.as_ref())
                    .ok()
                    .map(|state| (checkpoint, state))
            });
        let tail = resumed
            .as_ref()
            .and_then(|(checkpoint, _)| checkpoint.tail_checkpoint());
        // A fresh cursor resumes too, at generation zero with no tail, but
        // nothing was ledgered for it: only an existing generation re-frames.
        // A re-frame that stopped between batches left a tail behind; its
        // checkpoint says the rest of the file is still a re-frame.
        let reframes = resumed.as_ref().is_some_and(|(checkpoint, _)| {
            checkpoint.source_generation > 0 && (tail.is_none() || checkpoint.reframing)
        });
        // Ledger-first means everything at or below the resumed committed offset
        // is already durable in the raw ledger for this generation. An audit (or
        // sibling-heal) replay re-frames those records to verify the projection,
        // but appending them again would grow the append-only ledger without
        // bound — one full file copy per audit turn. Records below the watermark
        // stay out of the ledger; a generation restart resets it, because a
        // replacement generation's content is all new.
        let ledgered_through = tail
            .as_ref()
            .map_or(0, |checkpoint| checkpoint.committed_offset);

        let mut ctx = NormalizeCtx::new(runtime.id.as_str(), file.session_id.as_str());
        ctx.native_session_id = Some(file.native_session_id.clone());
        ctx.agent_version = file.agent_version.clone();
        ctx.src_cursor = Some(cursor_id);
        ctx.source_identity = Some(file.relative_path.clone());
        let mut source_generation = highest_generation
            .checked_add(1)
            .ok_or_else(|| PipelineError::Config("source generation overflowed".to_string()))?;
        let mut next_source_sequence = 0_u64;
        let mut generation_clean = true;
        let mut previous_input_stamp = None;
        if let Some((checkpoint, state)) = resumed {
            // Ledger replay restores a logical cursor but has no native tail.
            // A read from byte zero must start the normalizer at byte zero too.
            // A later batch of that re-read has its own tail and adapter state.
            if tail.is_some() {
                previous_input_stamp = checkpoint.snapshot_stamp;
                ctx.next_ordinal = checkpoint.next_ordinal;
                if let Some(last) = checkpoint.cumulative {
                    ctx.cumulative = CumulativeUsage::resume(last);
                }
                ctx.state = state;
            } else {
                ctx.state = adapter.restore_state(None).map_err(PipelineError::Config)?;
            }
            if checkpoint.source_generation > 0 {
                source_generation = checkpoint.source_generation;
            }
            next_source_sequence = checkpoint.next_source_sequence;
            generation_clean = checkpoint.generation_clean;
        } else {
            ctx.state = adapter.restore_state(None).map_err(PipelineError::Config)?;
        }

        // A starter budget applies only where pausing cannot regress what a
        // reader already sees: a fresh source's first generation (early Activate
        // turns the unread remainder into ordinary growth) or append growth of
        // the already-active generation. A replacement generation ignores it so
        // the previous complete content stays visible until the full swap.
        let budget = opts
            .starter_budget
            .filter(|_| active_generation == 0 || source_generation == active_generation);
        let budget_tailer = match budget {
            Some(slice) => Some(Tailer::new(TailConfig {
                // A soft per-batch byte cap sizes budgeted batches to the slice
                // itself — one transaction per slice in the common case — while
                // the ordinary record and hard-byte bounds stay untouched, so a
                // large valid record still frames instead of going oversized.
                soft_batch_bytes: Some(
                    usize::try_from(slice.max_bytes)
                        .unwrap_or(usize::MAX)
                        .max(1),
                ),
                ..opts.tail.clone()
            })?),
            None => None,
        };

        let force_replay = matches!(mode, PassMode::ForceHeal)
            && tail.is_some()
            && source_generation == active_generation;
        Ok(Self {
            path: root.join(&file.relative_path),
            input_root: root.to_path_buf(),
            input: None,
            previous_input_stamp,
            cursor_id,
            prev_blob,
            active_generation,
            highest_generation,
            tail,
            ledgered_through,
            ctx,
            source_generation,
            next_source_sequence,
            generation_clean,
            generation_raw_complete: true,
            budget,
            budget_tailer,
            budget_bytes: 0,
            budget_records: 0,
            private_build: opts.private_build,
            ceiling: opts.cut_bounded.then_some(file.cut_len).flatten(),
            cut_before_first_record: false,
            retries: 0,
            force_replay,
            staged: None,
            reframes,
            prior: None,
            loaded: None,
        })
    }

    /// Let the pass ask the ledger for an earlier capture of a sent file
    /// before it reads the filesystem.
    pub(crate) fn set_prior_captures(&mut self, prior: PriorCaptures) {
        self.prior = Some(prior);
    }

    /// The rotating audit: one sequential read of the committed range against
    /// the checkpoint's content chain. Verified — the common case, a quiet
    /// file — costs no generation, no ledger append, and no projection write;
    /// a mismatch is real content change hiding under a quiet stat, and THAT
    /// escalates to the full replacement replay. A pre-chain checkpoint has
    /// its chain computed once and persisted, so the next audit verifies.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn audit(
        &mut self,
        runtime: &RuntimeRow,
        file: &SessionFile,
        tailer: &Tailer,
        opts: &IngestOptions,
        store: &mut Store,
        instrument: &Instrument,
        report: &mut StreamReport,
    ) -> Result<(), PipelineError> {
        if self.source_generation != self.active_generation {
            return Ok(());
        }
        let Some(tail_checkpoint) = self.tail.as_mut() else {
            return Ok(());
        };
        let verification = if let Some(source) = &file.input {
            if self.input.is_none() {
                self.input = match source.open(&self.input_root, || opts.check_cancelled().is_err())
                {
                    Ok(input) => input,
                    Err(error) if error.incomplete_input() => return Ok(()),
                    Err(_) if opts.check_cancelled().is_err() => {
                        return Err(PipelineError::Cancelled);
                    }
                    Err(error) => return Err(error.into()),
                };
            }
            if let Some(input) = &mut self.input {
                input.cancel = opts.cancel.clone();
            }
            match &mut self.input {
                Some(input) => tailer.verify_input(input, tail_checkpoint)?,
                None => CommittedVerification::Missing,
            }
        } else {
            tailer.verify_committed(&self.path, tail_checkpoint)?
        };
        match verification {
            CommittedVerification::Verified => {
                instrument.add(Metric::BytesRead, tail_checkpoint.committed_offset);
            }
            CommittedVerification::Mismatch => {
                instrument.add(Metric::BytesRead, tail_checkpoint.committed_offset);
                self.force_replay = true;
            }
            CommittedVerification::Established(chain) => {
                instrument.add(Metric::BytesRead, tail_checkpoint.committed_offset);
                tail_checkpoint.committed_chain = Some(chain);
                if let Some(mut previous) = PipeCheckpoint::decode(&self.prev_blob) {
                    previous.tail = Some(tail_checkpoint.encode_hex());
                    let next_blob = previous.encode();
                    let applied = instrument.apply(
                        store,
                        &Batch {
                            ops: vec![],
                            checkpoints: vec![CheckpointUpdate {
                                runtime_id: runtime.id.clone(),
                                stream: file.stream_id.clone(),
                                path: file.relative_path.clone(),
                                session_id: file.projected_session_id(),
                                expected: Some(self.prev_blob.clone()),
                                next: next_blob.clone(),
                                updated_at: Some(file.modified_ms),
                            }],
                            source: None,
                        },
                    );
                    match applied {
                        Ok(stats) => {
                            merge_stats(&mut report.stats, &stats);
                            report.batches += 1;
                            self.prev_blob = next_blob;
                        }
                        Err(StoreError::CheckpointConflict { .. }) => report.conflicts += 1,
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            // The ordinary read below reclassifies these and recovers.
            CommittedVerification::Missing
            | CommittedVerification::IdentityChanged
            | CommittedVerification::Truncated => {}
        }
        Ok(())
    }

    /// Read and normalize one tail batch. A retryable read is retried here,
    /// so one step is one batch or the end of the pass.
    pub(crate) fn step(
        &mut self,
        adapter: &dyn AgentAdapter,
        runtime: &RuntimeRow,
        file: &SessionFile,
        tailer: &Tailer,
        opts: &IngestOptions,
        instrument: &Instrument,
    ) -> Result<PassStep, PipelineError> {
        debug_assert!(
            self.staged.is_none(),
            "a pass steps again only after its batch committed"
        );
        let mut deltas = ReportDelta::default();
        let mut batch = loop {
            opts.check_cancelled()?;
            // Chosen per read: a mid-pass rewrite that disables the budget
            // must also stop paying its batch shape for the replacement replay.
            let read_tailer = match (&self.budget, &self.budget_tailer) {
                (Some(_), Some(budgeted)) => budgeted,
                _ => tailer,
            };
            let read = instrument.time(Metric::ReadNanos, || {
                if let Some(source) = &file.input {
                    if self.input.is_none() {
                        self.input =
                            source.open(&self.input_root, || opts.check_cancelled().is_err())?;
                        if let Some(input) = &mut self.input {
                            input.cancel = opts.cancel.clone();
                        }
                        if let (Some(input), Some(previous)) = (&mut self.input, &self.tail)
                            && self.previous_input_stamp.as_deref() != Some(input.stamp.as_str())
                            && input
                                .file
                                .metadata()
                                .is_ok_and(|m| m.len() <= previous.observed_len)
                            && matches!(
                                read_tailer.verify_input(input, previous)?,
                                CommittedVerification::Mismatch
                            )
                        {
                            self.force_replay = true;
                        }
                    }
                    if self.input.as_ref().is_some_and(|input| {
                        input.boundaries.iter().any(|(expected, record)| {
                            adapter
                                .transcript_record_index(record)
                                .and_then(|i| i.checked_add(1))
                                != Some(*expected)
                        })
                    }) {
                        return Err(rosetta_capture::CaptureError::Io {
                            operation: "validating transcript range",
                            path: file.relative_path.clone(),
                            source: std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "native ordinal and decoded byte boundary disagree",
                            ),
                        });
                    }
                    match &mut self.input {
                        Some(input) => read_tailer.read_input(
                            input,
                            self.tail.as_ref(),
                            self.force_replay,
                            self.ceiling,
                        ),
                        None => Ok(TailRead::Missing),
                    }
                } else {
                    read_tailer.read_cut(
                        &self.path,
                        self.tail.as_ref(),
                        self.force_replay,
                        self.ceiling,
                    )
                }
            });
            let read = match read {
                Ok(read) => read,
                Err(_) if opts.check_cancelled().is_err() => return Err(PipelineError::Cancelled),
                Err(error) if file.input.is_some() && error.incomplete_input() => {
                    deltas.retries_exhausted += 1;
                    instrument.add(Metric::RetriesExhausted, 1);
                    return Ok(self.stop_short(runtime, file, deltas));
                }
                Err(error) => return Err(error.into()),
            };
            match read {
                TailRead::Missing => {
                    deltas.files_missing += 1;
                    instrument.add(Metric::FilesMissing, 1);
                    return Ok(self.stop_short(runtime, file, deltas));
                }
                TailRead::Retry => {
                    self.retries += 1;
                    if self.retries > opts.max_retries {
                        deltas.retries_exhausted += 1;
                        instrument.add(Metric::RetriesExhausted, 1);
                        return Ok(self.stop_short(runtime, file, deltas));
                    }
                }
                TailRead::Batch(batch) => break batch,
            }
        };
        self.force_replay = false;
        instrument.add(Metric::BytesRead, batch.bytes_read);
        if matches!(
            batch.transition,
            Transition::Truncated | Transition::IdentityChanged | Transition::PrefixMismatch
        ) {
            // A rewrite: the cut measured content that is gone, so the
            // replacement reads to its end for the rest of the pass.
            self.ceiling = None;
        }
        self.cut_before_first_record =
            batch.cut_applied && !batch.more_available && batch.checkpoint.committed_offset == 0;

        // Recovery can already have established a replacement before this
        // pass opens the file. Its eventual sweep needs the same sibling
        // reconciliation as a rewrite discovered by the tailer mid-pass.
        if batch.transition == Transition::Initial
            && self.active_generation > 0
            && self.source_generation != self.active_generation
        {
            deltas.generations_restarted += 1;
        }

        if batch.transition.starts_new_generation()
            && !matches!(batch.transition, Transition::Initial)
        {
            if self.active_generation > 0 {
                // A rewrite mid-pass is a replacement generation: pausing it
                // early would hide previously complete content, so the
                // budget stops applying.
                self.budget = None;
            }
            // The replacement generation starts its own budget arithmetic;
            // carrying the abandoned generation's counts could pause it
            // below the documented record floor.
            self.budget_bytes = 0;
            self.budget_records = 0;
            deltas.generations_restarted += 1;
            self.source_generation = self
                .source_generation
                .max(self.active_generation)
                .max(self.highest_generation)
                .checked_add(1)
                .ok_or_else(|| PipelineError::Config("source generation overflowed".to_string()))?;
            self.highest_generation = self.source_generation;
            self.next_source_sequence = 0;
            self.ledgered_through = 0;
            self.generation_clean = true;
            self.generation_raw_complete = true;
            self.ctx.next_ordinal = 0;
            self.ctx.cumulative = CumulativeUsage::new();
            self.ctx.state = adapter.restore_state(None).map_err(PipelineError::Config)?;
            // The new generation is a replacement, not a re-frame, and its
            // earlier captures are read through its own number.
            self.reframes = false;
            self.loaded = None;
        }

        let mut ops: Vec<IngestOp> = Vec::with_capacity(batch.items.len());
        let mut documents = Vec::new();
        for item in &batch.items {
            opts.check_cancelled()?;
            match item {
                TailItem::Record(record) => {
                    deltas.records += 1;
                    deltas.payload_bytes += record.payload.len() as u64;
                    deltas.max_record_bytes =
                        deltas.max_record_bytes.max(record.payload.len() as u64);
                    self.budget_records += 1;
                    // The budget counts FRAMED PAYLOAD, mirroring the soft
                    // batch cap — physical amplification (anchor and
                    // continuity re-reads) must not spend the slice.
                    self.budget_bytes = self
                        .budget_bytes
                        .saturating_add(record.payload.len() as u64);
                    instrument.add(Metric::RecordsFramed, 1);
                    if over_projection_limit(adapter, &file.stream_id, &record.payload) {
                        // Too large to normalize, never too large to keep: the
                        // record goes to the ledger whole and projects one drift
                        // fact, leaving the generation clean and complete.
                        deltas.quarantined += 1;
                        instrument.add(Metric::RecordsQuarantined, 1);
                        ops.push(quarantined_record(
                            &runtime.id,
                            file.agent_version.as_deref(),
                            &file.stream_id,
                            Some(self.cursor_id),
                            record.start_offset,
                        ));
                        continue;
                    }
                    self.ctx.src_offset = Some(record.start_offset as i64);
                    self.ctx.source_generation = self.source_generation;
                    let mut outcome = instrument.time(Metric::NormalizeNanos, || {
                        adapter
                            .ingest_line(&mut self.ctx, &file.stream_id, &record.payload)
                            .into_projection()
                    });
                    match &outcome.status {
                        LineStatus::Parsed => {
                            deltas.parsed += 1;
                            instrument.add(Metric::LinesParsed, 1);
                        }
                        LineStatus::UnknownType => {
                            deltas.unknown += 1;
                            instrument.add(Metric::LinesUnknown, 1);
                        }
                        LineStatus::HardError { .. } => {
                            self.generation_clean = false;
                            deltas.hard_errors += 1;
                            instrument.add(Metric::LinesHardError, 1);
                        }
                    }
                    instrument.observe_normalization(
                        &file.stream_id,
                        self.ctx.src_offset,
                        &record.payload,
                        &outcome,
                    );
                    if !file.ledger_only {
                        documents.extend(crate::html_artifacts::capture(
                            &mut outcome.ops,
                            self.ledgered_through,
                            adapter,
                            &self.ctx,
                            &runtime.data_root,
                            Some(&self.path),
                            &opts.artifact_recovery,
                        ));
                        if opts.observe_presented_media
                            && crate::presented_media::has_fact(&outcome.ops)
                        {
                            // Only a pass that can meet earlier frames of
                            // this source asks the ledger first: a re-frame,
                            // or a replacement generation. One scoped walk,
                            // at its first fact.
                            let wants = self.reframes
                                || (self.source_generation > 1
                                    && self.source_generation != self.active_generation);
                            if wants
                                && self.loaded.is_none()
                                && let Some(prior) = &self.prior
                            {
                                self.loaded = Some(prior.load(
                                    &file.session_id,
                                    &file.relative_path,
                                    self.source_generation,
                                ));
                            }
                            let generation = self.source_generation;
                            let frames = match &self.prior {
                                // Append growth of a generation that existed
                                // before this pass reads the file first. Its
                                // source may still hold an earlier capture of
                                // the same file (the record repeated, or a
                                // later one sent it again), so a file that
                                // cannot be captured falls back to the ledger:
                                // one walk, paid only then. A first read
                                // never looks: a first generation, and a
                                // sliced pass, whose early activation makes
                                // each later slice of a file never read
                                // before look like append growth and would
                                // pay a walk per slice.
                                Some(prior)
                                    if !wants
                                        && self.active_generation > 0
                                        && self.budget.is_none() =>
                                {
                                    let load = || {
                                        prior.load(
                                            &file.session_id,
                                            &file.relative_path,
                                            generation,
                                        )
                                    };
                                    crate::presented_media::capture(
                                        &mut outcome.ops,
                                        self.ledgered_through,
                                        generation,
                                        None,
                                        Some(Fallback::new(&mut self.loaded, &load)),
                                    )
                                }
                                _ => crate::presented_media::capture(
                                    &mut outcome.ops,
                                    self.ledgered_through,
                                    generation,
                                    self.loaded.as_ref().filter(|_| wants),
                                    None,
                                ),
                            };
                            documents.extend(frames);
                        }
                    }
                    ops.extend(outcome.ops);
                }
                TailItem::Oversized { start_offset, .. } => {
                    self.generation_clean = false;
                    self.generation_raw_complete = false;
                    deltas.oversized += 1;
                    instrument.add(Metric::RecordsOversized, 1);
                    ops.push(IngestOp::Drift(DriftFact {
                        runtime_id: runtime.id.clone(),
                        agent_version: file.agent_version.clone().unwrap_or_default(),
                        stream: file.stream_id.clone(),
                        record_kind: "raw_record".to_string(),
                        error_code: "oversized".to_string(),
                        shape_hash: String::new(),
                        at: None,
                        sample_cursor: Some(self.cursor_id),
                        sample_offset: Some(*start_offset as i64),
                    }));
                }
            }
        }

        instrument.add(Metric::PayloadBytes, deltas.payload_bytes);
        if let Some(progress) = &opts.progress {
            progress.source_bytes(file, deltas.payload_bytes);
        }
        let last_reading = self.ctx.cumulative.last_reading().clone();
        let adapter_state = adapter
            .checkpoint_state(self.ctx.state.as_deref())
            .map_err(PipelineError::Config)?;
        let first_sequence = self.next_source_sequence;
        self.next_source_sequence = self
            .next_source_sequence
            .checked_add(ops.len() as u64)
            .ok_or_else(|| PipelineError::Config("source sequence overflowed".to_string()))?;
        let complete = !batch.more_available
            && batch.checkpoint.incomplete_suffix_len == 0
            && !self.cut_before_first_record;
        // The partial-record stop: all that is left is a record its writer
        // has not finished, and a private build must end its generation
        // anyway ([`IngestOptions::private_build`]). Every rule below reads it
        // as the end of the file — the generation ends at its last complete
        // record exactly as if the file ended there — while the checkpoint
        // keeps the unterminated suffix unconsumed, so the finished record
        // later arrives as ordinary append growth. A replacement generation
        // ends here too: unlike a budget pause it has read every complete
        // record the file holds, and a private build has published no
        // generation of the source for it to hide. A cut that falls at or
        // inside the opening record ends the same way, with nothing framed.
        let partial_stop = self.private_build && !batch.more_available && !complete;
        let ended = complete || partial_stop;
        // The slice boundary: enough clean bytes and complete records are
        // framed that this pass may stop. A fresh generation stops by
        // ACTIVATING and sealing its prefix, so the unread remainder becomes
        // ordinary append growth — indistinguishable from the file having
        // ended here and then grown.
        let budget_stop = !complete
            && self.generation_clean
            && self.generation_raw_complete
            && self.budget.is_some_and(|slice| {
                self.budget_bytes >= slice.max_bytes
                    && self.budget_records >= u64::from(slice.min_records)
            });
        let source_mode = if self.source_generation == self.active_generation {
            SourceMode::Append
        } else {
            self.ending_mode(ended, budget_stop)
        };
        let next_blob = PipeCheckpoint {
            v: crate::checkpoint::PIPE_CHECKPOINT_VERSION,
            session_id: file.session_id.clone(),
            stream_id: file.stream_id.clone(),
            normalizer_version: adapter.normalizer_version(),
            source_generation: self.source_generation,
            next_source_sequence: self.next_source_sequence,
            generation_clean: self.generation_clean,
            next_ordinal: self.ctx.next_ordinal,
            tail: Some(batch.checkpoint.encode_hex()),
            cumulative: (!last_reading.is_empty()).then_some(last_reading),
            adapter_state,
            snapshot_stamp: self.input.as_ref().map(|input| input.stamp.clone()),
            snapshot_revision: None,
            // A re-frame with more to read: the pass that resumes from this
            // tail still meets records the ledger holds. The batch that
            // reaches the end of the file clears it, and a generation
            // restart has already left the re-frame.
            reframing: self.reframes && batch.more_available,
        }
        .encode();

        // Nothing new and nothing to move the cursor to: don't write an
        // empty transaction on every re-scan of a quiet file.
        if ops.is_empty() && next_blob == self.prev_blob && !batch.more_available {
            return Ok(PassStep::Finished(self.finished(), deltas));
        }

        // Oversized records are skipped by the tailer and carry no payload, so
        // every other record reaches the ledger, quarantined ones included.
        let records: Vec<(u64, Vec<u8>)> = batch
            .items
            .iter_mut()
            .filter_map(|item| match item {
                TailItem::Record(record) if record.start_offset >= self.ledgered_through => {
                    Some((record.start_offset, std::mem::take(&mut record.payload)))
                }
                TailItem::Record(_) | TailItem::Oversized { .. } => None,
            })
            .collect();
        let seal = (self.source_generation != self.active_generation
            && (ended || budget_stop)
            && self.generation_raw_complete)
            .then_some(self.generation_clean);
        let write = Batch {
            ops,
            checkpoints: vec![CheckpointUpdate {
                runtime_id: runtime.id.clone(),
                stream: file.stream_id.clone(),
                path: file.relative_path.clone(),
                session_id: file.projected_session_id(),
                expected: Some(self.prev_blob.clone()),
                next: next_blob.clone(),
                updated_at: Some(file.modified_ms),
            }],
            source: Some(SourceWrite {
                cursor_id: self.cursor_id,
                session_id: file.session_id.clone(),
                generation: self.source_generation,
                first_sequence,
                mode: source_mode,
            }),
        };
        self.staged = Some(Staged {
            next_blob,
            mode: source_mode,
            tail: batch.checkpoint,
            budget_stop,
            more_available: batch.more_available,
            stopped_short: false,
        });
        Ok(PassStep::Batch(PassOutput {
            raw: RawOut {
                generation: self.source_generation,
                records,
                documents,
                seal,
            },
            batch: write,
            deltas,
        }))
    }

    /// Advance past the batch [`IngestPass::step`] produced, once the planner
    /// accepted it. `Some` ends the pass.
    pub(crate) fn committed(&mut self) -> Option<FilePass> {
        let staged = self
            .staged
            .take()
            .expect("committed follows a step that produced a batch");
        self.prev_blob = staged.next_blob;
        if staged.mode == SourceMode::Activate {
            self.active_generation = self.source_generation;
        }
        self.highest_generation = self.highest_generation.max(self.source_generation);
        self.tail = Some(staged.tail);
        if staged.stopped_short {
            // The file stopped this generation, not its end: the source is
            // never complete from this pass.
            return Some(FilePass::Finished(false));
        }
        if staged.budget_stop {
            // The prefix is active and its checkpoint durable; the rest of
            // this file is a later completion pass's work.
            return Some(FilePass::Paused);
        }
        if !staged.more_available {
            // An incomplete trailing record stays unconsumed until the file
            // grows; stepping again would re-frame the same bytes forever.
            return Some(self.finished());
        }
        None
    }

    /// How a generation other than the active one ends — at an end of file
    /// (`ended`) or a budget pause — or stays staged.
    fn ending_mode(&self, ended: bool, budget_stop: bool) -> SourceMode {
        if (ended || budget_stop) && self.generation_clean {
            SourceMode::Activate
        } else if ended
            && (self.active_generation == 0 || self.private_build)
            && self.generation_raw_complete
        {
            // The live-growth rule, converged (product decision 2026-08-31):
            // a FIRST generation that reaches EOF unclean still activates its
            // parseable rows and the session holds Streaming — exactly what
            // the sliced path and live growth already produce. A dirty
            // REPLACEMENT still abandons so previously clean content
            // survives — except in a private build, where no generation is
            // published yet — and a raw-incomplete (oversized) generation
            // still abandons because an unsealable generation must never
            // activate.
            SourceMode::Activate
        } else if ended {
            SourceMode::Abandon
        } else {
            SourceMode::Stage
        }
    }

    /// The file cannot be read any further: it vanished, or it kept changing
    /// under every retry. A private build must still publish what it staged,
    /// so the generation ends at the last record this pass committed, by the
    /// rules of an end of file, and its checkpoint stays where that record
    /// left it. A generation this pass never staged — and every live pass —
    /// ends incomplete instead.
    fn stop_short(
        &mut self,
        runtime: &RuntimeRow,
        file: &SessionFile,
        deltas: ReportDelta,
    ) -> PassStep {
        let staged = self.private_build
            && self.source_generation != self.active_generation
            && self.highest_generation == self.source_generation;
        let Some(tail) = self.tail.clone().filter(|_| staged) else {
            return PassStep::Finished(FilePass::Finished(false), deltas);
        };
        let mode = self.ending_mode(true, false);
        let write = Batch {
            ops: Vec::new(),
            checkpoints: vec![CheckpointUpdate {
                runtime_id: runtime.id.clone(),
                stream: file.stream_id.clone(),
                path: file.relative_path.clone(),
                session_id: file.projected_session_id(),
                expected: Some(self.prev_blob.clone()),
                next: self.prev_blob.clone(),
                updated_at: Some(file.modified_ms),
            }],
            source: Some(SourceWrite {
                cursor_id: self.cursor_id,
                session_id: file.session_id.clone(),
                generation: self.source_generation,
                first_sequence: self.next_source_sequence,
                mode,
            }),
        };
        self.staged = Some(Staged {
            next_blob: self.prev_blob.clone(),
            mode,
            tail,
            budget_stop: false,
            more_available: false,
            stopped_short: true,
        });
        PassStep::Batch(PassOutput {
            raw: RawOut {
                generation: self.source_generation,
                records: Vec::new(),
                documents: Vec::new(),
                seal: self
                    .generation_raw_complete
                    .then_some(self.generation_clean),
            },
            batch: write,
            deltas,
        })
    }

    fn finished(&self) -> FilePass {
        let active_clean =
            self.generation_clean && self.active_generation == self.source_generation;
        let suffix = self
            .tail
            .as_ref()
            .map(|checkpoint| checkpoint.incomplete_suffix_len);
        if self.private_build
            && active_clean
            && (suffix.is_some_and(|len| len > 0) || self.cut_before_first_record)
        {
            // Stopped before a record its writer has not finished, or at a
            // cut before the opening record: the clean prefix is active, and
            // the rest is append growth for a later pass. Deliberate, like a
            // budget pause — never a failure.
            return FilePass::Paused;
        }
        FilePass::Finished(active_clean && suffix == Some(0))
    }
}
