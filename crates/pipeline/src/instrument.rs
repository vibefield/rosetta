//! The profiler that ships in the binary. Cheap atomic counters per stage —
//! always on, so `rosettad ingest --profile` and the integration tests read
//! the same numbers real runs produce.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use rosetta_adapter_support::{LineOutcome, LineStatus};
use rosetta_capture::{Ledger, LedgerWriteStats};
use rosetta_core::IngestOp;
use rosetta_store::{
    ApplyStats, Batch, BulkLoadStats, ColdAdmission, ColdReconciliation, ResolvedSession, Store,
    StoreError, StreamedSource,
};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    FilesWalked,
    FilesMatched,
    FilesSkimmed,
    /// Files that vanished while their metadata was read.
    FilesVanished,
    /// Files whose metadata could not be read, for a reason of their own.
    FilesUnreadable,
    /// Streamable files whose session could not be identified.
    FilesUnidentified,
    /// Streamable files no skim identifies whose first record no delimiter
    /// ends yet: not yet a session.
    FilesUnfinished,
    /// Sources gone when their stream pass opened them.
    FilesMissing,
    /// Sources a stream pass could not read, for a reason of their own.
    SourcesUnreadable,
    /// Sources that kept changing under every retry of one read.
    RetriesExhausted,
    SessionsDiscovered,
    RecordsFramed,
    RecordsOversized,
    /// Records ledgered whole but over the projection limit, so projected as
    /// a drift fact.
    RecordsQuarantined,
    LinesParsed,
    LinesUnknown,
    LinesHardError,
    OpsEmitted,
    BatchesApplied,
    BytesRead,
    /// Framed payload, excluding physical read amplification.
    PayloadBytes,
    CheckpointConflicts,
    WalkNanos,
    SkimNanos,
    SkimFallbackBytes,
    SkimFallbackNanos,
    ReadNanos,
    NormalizeNanos,
    ApplyNanos,
    ProjectionAssets,
    AssetFilesWritten,
    AssetFilesReused,
    AssetBytes,
    AssetWriteNanos,
    LedgerReadNanos,
    LedgerWriteNanos,
    LedgerFrames,
    LedgerFrameBytes,
    /// Bytes that reached ledger segment files (container included) — below
    /// frame bytes by the segment codec's ratio.
    LedgerDiskBytes,
    LedgerFlushes,
    LedgerSyncs,
    LedgerDirectorySyncs,
    LedgerSegmentsOpened,
    LedgerElectionReadNanos,
    LedgerReplayReadNanos,
    LedgerFrameNanos,
    /// Compressing capture batches for zstd-frames segments, by capture
    /// workers or by the ledger itself.
    LedgerCompressNanos,
    LedgerBufferWriteNanos,
    LedgerFlushNanos,
    LedgerSyncNanos,
    LedgerDirectorySyncNanos,
    LedgerSegmentOpenNanos,
    CanonicalApplyNanos,
    SqliteCommitNanos,
    MessageApplyAttempts,
    ToolResultApplyAttempts,
    UsageApplyAttempts,
    DriftApplyAttempts,
    OtherApplyAttempts,
    SessionTouchAttempts,
    SessionTouchRows,
    OrdinalLookups,
    SessionRenumbers,
    SessionRenumberRows,
    BulkToolRowsReconciled,
    /// Cross-file usage ownership outcomes — identity-bearing usage owned,
    /// copies dropped, owners displaced — and cold-folded tool-row usage
    /// records whose identity it never saw.
    UsageIdentitiesOwned,
    UsageCopiesDropped,
    UsageCopiesDisplaced,
    UsageVisibleDisplaced,
    UsageOwnerBytes,
    MessageLookupNanos,
    MessageWriteNanos,
    ToolResultLookupNanos,
    ToolResultWriteNanos,
    UsageLookupNanos,
    UsageWriteNanos,
    SessionTouchNanos,
    DriftApplyNanos,
    OtherApplyNanos,
    OrdinalLookupNanos,
    SessionRenumberNanos,
    ToolReconcileNanos,
    ToolReconcileCleanupNanos,
    ColdPrepareNanos,
    /// Time a fresh cold producer waited for the canonical writer's in-flight
    /// byte budget: capture blocked on the writer, not on its own work.
    WriterBudgetWaitNanos,
    /// Capture-pool worker time spent stepping this runtime's sources, summed
    /// over workers: read, normalize, checkpoint and frame work.
    CaptureStepNanos,
    /// Time a runtime's sequencer waited for the source it commits next:
    /// capture blocked on the pool's workers.
    SequencerWaitNanos,
    BulkFinalizeNanos,
    BulkRenumberRows,
    BulkRenumberNanos,
    BulkBucketNanos,
    BulkFtsNanos,
    BulkIndexNanos,
    BulkValidateNanos,
    BulkPragmaNanos,
    BulkAssetSyncNanos,
    PublishNanos,
    PublishReleaseNanos,
    SearchSyncNanos,
    LivePollNanos,
    LivePollWalkNanos,
    LivePollCheckpointNanos,
    LivePollFiles,
    /// Cursor rows a poll read and decoded because its runner held no
    /// committed evidence for the source.
    LivePollCursorReads,
    LiveHintNanos,
    LiveAdmitNanos,
    LiveStreamNanos,
    /// Sources the watcher's hints nominated, summed over hints: one hint can
    /// nominate several (a database's members, or each source a changed path
    /// maps to), and a tick streams their union.
    LiveHintSources,
    /// Whole copies of an agent's database (SQLite's backup), one per read.
    SqliteCopies,
    /// Reads of an agent's database where it lies, each one transaction.
    SqliteInPlaceReads,
    /// Steps those reads took through a table or an index from end to end.
    SqliteFullscanSteps,
}

const METRIC_COUNT: usize = 111;

const ALL: [(Metric, &str); METRIC_COUNT] = [
    (Metric::FilesWalked, "files walked"),
    (Metric::FilesMatched, "files matched"),
    (Metric::FilesSkimmed, "files skimmed"),
    (Metric::FilesVanished, "files vanished during metadata"),
    (Metric::FilesUnreadable, "files unreadable during metadata"),
    (Metric::FilesUnidentified, "files unidentified"),
    (
        Metric::FilesUnfinished,
        "files with an unfinished first record",
    ),
    (Metric::FilesMissing, "sources missing at capture"),
    (Metric::SourcesUnreadable, "sources unreadable at capture"),
    (
        Metric::RetriesExhausted,
        "sources unstable under every retry",
    ),
    (Metric::SessionsDiscovered, "sessions discovered"),
    (Metric::RecordsFramed, "records framed"),
    (Metric::RecordsOversized, "records oversized"),
    (
        Metric::RecordsQuarantined,
        "records over the projection limit",
    ),
    (Metric::LinesParsed, "lines parsed"),
    (Metric::LinesUnknown, "lines unknown-type"),
    (Metric::LinesHardError, "lines hard-error"),
    (Metric::OpsEmitted, "ops emitted"),
    (Metric::BatchesApplied, "batches applied"),
    (Metric::BytesRead, "bytes read"),
    (Metric::PayloadBytes, "payload bytes processed"),
    (Metric::CheckpointConflicts, "checkpoint conflicts"),
    (Metric::WalkNanos, "walk time"),
    (Metric::SkimNanos, "skim time"),
    (Metric::SkimFallbackBytes, "skim fallback bytes"),
    (Metric::SkimFallbackNanos, "skim fallback time"),
    (Metric::ReadNanos, "read time"),
    (Metric::NormalizeNanos, "normalize time"),
    (Metric::ApplyNanos, "apply time"),
    (Metric::ProjectionAssets, "projection assets"),
    (Metric::AssetFilesWritten, "asset files written"),
    (Metric::AssetFilesReused, "asset files reused"),
    (Metric::AssetBytes, "materialized asset bytes"),
    (Metric::AssetWriteNanos, "asset materialization time"),
    (Metric::LedgerReadNanos, "ledger read time"),
    (Metric::LedgerWriteNanos, "ledger write time"),
    (Metric::LedgerFrames, "ledger frames"),
    (Metric::LedgerFrameBytes, "ledger frame bytes"),
    (Metric::LedgerDiskBytes, "ledger disk bytes"),
    (Metric::LedgerFlushes, "ledger flushes"),
    (Metric::LedgerSyncs, "ledger syncs"),
    (Metric::LedgerDirectorySyncs, "ledger directory syncs"),
    (Metric::LedgerSegmentsOpened, "ledger segments opened"),
    (Metric::LedgerElectionReadNanos, "ledger election read time"),
    (Metric::LedgerReplayReadNanos, "ledger replay read time"),
    (Metric::LedgerFrameNanos, "ledger framing time"),
    (Metric::LedgerCompressNanos, "ledger compression time"),
    (Metric::LedgerBufferWriteNanos, "ledger buffered write time"),
    (Metric::LedgerFlushNanos, "ledger flush time"),
    (Metric::LedgerSyncNanos, "ledger sync time"),
    (
        Metric::LedgerDirectorySyncNanos,
        "ledger directory sync time",
    ),
    (Metric::LedgerSegmentOpenNanos, "ledger segment open time"),
    (Metric::CanonicalApplyNanos, "canonical apply time"),
    (Metric::SqliteCommitNanos, "sqlite commit time"),
    (Metric::MessageApplyAttempts, "message apply attempts"),
    (
        Metric::ToolResultApplyAttempts,
        "tool-result apply attempts",
    ),
    (Metric::UsageApplyAttempts, "usage apply attempts"),
    (Metric::DriftApplyAttempts, "drift apply attempts"),
    (Metric::OtherApplyAttempts, "other apply attempts"),
    (Metric::SessionTouchAttempts, "session touch attempts"),
    (Metric::SessionTouchRows, "session touch rows"),
    (Metric::OrdinalLookups, "ordinal lookups"),
    (Metric::SessionRenumbers, "session renumbers"),
    (Metric::SessionRenumberRows, "session renumber rows"),
    (Metric::BulkToolRowsReconciled, "bulk tool rows reconciled"),
    (Metric::UsageIdentitiesOwned, "usage identities owned"),
    (Metric::UsageCopiesDropped, "usage copies dropped"),
    (Metric::UsageCopiesDisplaced, "usage owners displaced"),
    (Metric::UsageVisibleDisplaced, "visible owners displaced"),
    (Metric::UsageOwnerBytes, "usage owner index peak bytes"),
    (Metric::MessageLookupNanos, "message lookup time"),
    (Metric::MessageWriteNanos, "message write time"),
    (Metric::ToolResultLookupNanos, "tool-result lookup time"),
    (Metric::ToolResultWriteNanos, "tool-result write time"),
    (Metric::UsageLookupNanos, "usage lookup time"),
    (Metric::UsageWriteNanos, "usage write time"),
    (Metric::SessionTouchNanos, "session touch time"),
    (Metric::DriftApplyNanos, "drift apply time"),
    (Metric::OtherApplyNanos, "other apply time"),
    (Metric::OrdinalLookupNanos, "ordinal lookup time"),
    (Metric::SessionRenumberNanos, "session renumber time"),
    (Metric::ToolReconcileNanos, "tool reconciliation time"),
    (
        Metric::ToolReconcileCleanupNanos,
        "tool reconciliation cleanup time",
    ),
    (Metric::ColdPrepareNanos, "cold plan preparation time"),
    (Metric::WriterBudgetWaitNanos, "writer budget wait time"),
    (Metric::CaptureStepNanos, "capture step time"),
    (Metric::SequencerWaitNanos, "sequencer head wait time"),
    (Metric::BulkFinalizeNanos, "bulk finalization time"),
    (Metric::BulkRenumberRows, "bulk renumber rows"),
    (Metric::BulkRenumberNanos, "bulk renumber time"),
    (Metric::BulkBucketNanos, "bulk bucket time"),
    (Metric::BulkFtsNanos, "bulk FTS time"),
    (Metric::BulkIndexNanos, "bulk index time"),
    (Metric::BulkValidateNanos, "bulk validate time"),
    (Metric::BulkPragmaNanos, "bulk pragma time"),
    (Metric::BulkAssetSyncNanos, "bulk asset sync time"),
    (Metric::PublishNanos, "publication time"),
    (
        Metric::PublishReleaseNanos,
        "publication RAM release and reopen time",
    ),
    (Metric::SearchSyncNanos, "detached search sync time"),
    (Metric::LivePollNanos, "live poll time"),
    (Metric::LivePollWalkNanos, "live poll walk time"),
    (Metric::LivePollCheckpointNanos, "live poll checkpoint time"),
    (Metric::LivePollFiles, "live poll files"),
    (Metric::LivePollCursorReads, "live poll cursor reads"),
    (Metric::LiveHintNanos, "live hint mapping time"),
    (Metric::LiveAdmitNanos, "live admission time"),
    (Metric::LiveStreamNanos, "live stream time"),
    (Metric::LiveHintSources, "live hint sources nominated"),
    (Metric::SqliteCopies, "database copies"),
    (Metric::SqliteInPlaceReads, "database reads in place"),
    (Metric::SqliteFullscanSteps, "database full-scan steps"),
];

fn index(metric: Metric) -> usize {
    ALL.iter()
        .position(|(candidate, _)| *candidate == metric)
        .expect("every metric is registered")
}

#[derive(Debug)]
pub struct Instrument {
    values: [AtomicU64; METRIC_COUNT],
    boundary_enabled: AtomicBool,
    boundary_complete: AtomicBool,
    boundary: Mutex<Option<BoundaryCapture>>,
}

#[derive(Debug, Default)]
struct BoundaryCapture {
    records_seen: u64,
    priority: u8,
    sample: Option<BoundarySample>,
    write_batch: Option<Value>,
}

#[derive(Debug)]
struct BoundarySample {
    stream: String,
    source_offset: Option<i64>,
    line_status: &'static str,
    timeline_id: Option<String>,
    parsed_record: Value,
    normalized_ops: Value,
}

impl Default for Instrument {
    fn default() -> Self {
        Self {
            values: std::array::from_fn(|_| AtomicU64::new(0)),
            boundary_enabled: AtomicBool::new(false),
            boundary_complete: AtomicBool::new(false),
            boundary: Mutex::new(None),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstrumentSnapshot {
    values: [u64; METRIC_COUNT],
}

impl Instrument {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enable one bounded, content-bearing sample for the local JSONL audit
    /// tool. Ordinary production runs never take the mutex or serialize data.
    pub fn enable_boundary_evidence(&self) {
        *self
            .boundary
            .lock()
            .expect("boundary evidence mutex poisoned") = Some(BoundaryCapture::default());
        self.boundary_complete.store(false, Ordering::Relaxed);
        self.boundary_enabled.store(true, Ordering::Release);
    }

    /// Whether [`Instrument::enable_boundary_evidence`] is collecting a sample.
    pub fn boundary_evidence_enabled(&self) -> bool {
        self.boundary_enabled.load(Ordering::Acquire)
    }

    /// Capture the same native bytes and canonical ops that crossed the real
    /// adapter boundary. Prefer the first message-producing record because it
    /// can be followed into the canonical message table; retain the first
    /// non-empty outcome as a fallback for non-message streams.
    pub fn observe_normalization(
        &self,
        stream: &str,
        source_offset: Option<i64>,
        payload: &[u8],
        outcome: &LineOutcome,
    ) {
        if !self.boundary_enabled.load(Ordering::Acquire)
            || self.boundary_complete.load(Ordering::Relaxed)
            || outcome.ops.is_empty()
        {
            return;
        }
        let timeline_id = outcome.ops.iter().find_map(|op| match op {
            IngestOp::Message(row) => Some(row.timeline_id.clone()),
            _ => None,
        });
        let priority = if timeline_id.is_some() { 2 } else { 1 };
        let mut guard = self
            .boundary
            .lock()
            .expect("boundary evidence mutex poisoned");
        let Some(capture) = guard.as_mut() else {
            return;
        };
        capture.records_seen = capture.records_seen.saturating_add(1);
        if capture.priority >= priority {
            return;
        }
        let parsed = serde_json::from_slice::<Value>(payload)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(payload).into_owned()));
        capture.priority = priority;
        capture.sample = Some(BoundarySample {
            stream: stream.to_owned(),
            source_offset,
            line_status: match &outcome.status {
                LineStatus::Parsed => "parsed",
                LineStatus::UnknownType => "unknown_type",
                LineStatus::HardError { .. } => "hard_error",
            },
            timeline_id,
            parsed_record: preview_value("parsed native JSON", &parsed, Some(payload.len())),
            normalized_ops: preview_value("Vec<IngestOp>", &outcome.ops, None),
        });
        capture.write_batch = None;
    }

    /// Capture the concrete batch after generic workspace enrichment and
    /// before Store::apply consumes it. The preview is intentionally bounded.
    pub fn observe_write_batch(&self, batch: &Batch) {
        if !self.boundary_enabled.load(Ordering::Acquire)
            || self.boundary_complete.load(Ordering::Relaxed)
        {
            return;
        }
        let mut guard = self
            .boundary
            .lock()
            .expect("boundary evidence mutex poisoned");
        let Some(capture) = guard.as_mut() else {
            return;
        };
        let Some(sample) = capture.sample.as_ref() else {
            return;
        };
        if let Some(timeline_id) = sample.timeline_id.as_deref()
            && !batch
                .ops
                .iter()
                .any(|op| matches!(op, IngestOp::Message(row) if row.timeline_id == timeline_id))
        {
            return;
        }
        capture.write_batch = Some(preview_batch(batch, sample.timeline_id.as_deref()));
        if capture.priority >= 2 || capture.records_seen >= 64 {
            self.boundary_complete.store(true, Ordering::Release);
        }
    }

    /// Return the bounded sample as JSON so the diagnostic CLI can pair it
    /// with pre/post-finalization SQLite snapshots without exposing a new
    /// production representation.
    pub fn boundary_evidence(&self) -> Option<Value> {
        if !self.boundary_enabled.load(Ordering::Acquire) {
            return None;
        }
        let guard = self
            .boundary
            .lock()
            .expect("boundary evidence mutex poisoned");
        let capture = guard.as_ref()?;
        let sample = capture.sample.as_ref()?;
        Some(json!({
            "stream": sample.stream,
            "sourceOffset": sample.source_offset,
            "lineStatus": sample.line_status,
            "sampleTimelineId": sample.timeline_id,
            "parsedRecord": sample.parsed_record,
            "normalizedOps": sample.normalized_ops,
            "writeBatch": capture.write_batch,
        }))
    }

    pub fn add(&self, metric: Metric, amount: u64) {
        self.values[index(metric)].fetch_add(amount, Ordering::Relaxed);
    }

    pub fn get(&self, metric: Metric) -> u64 {
        self.values[index(metric)].load(Ordering::Relaxed)
    }

    /// Raise a gauge metric to `value`: a peak, not a sum.
    pub fn raise(&self, metric: Metric, value: u64) {
        self.values[index(metric)].fetch_max(value, Ordering::Relaxed);
    }

    /// Time a closure into a `*Nanos` metric.
    pub fn time<T>(&self, metric: Metric, work: impl FnOnce() -> T) -> T {
        let started = Instant::now();
        let value = work();
        self.add(metric, elapsed_nanos(started));
        value
    }

    /// Time a durable ledger operation and drain its non-overlapping internal
    /// counters. Draining after errors preserves evidence from partial work.
    pub fn ledger_write<T, E>(
        &self,
        ledger: &mut Ledger,
        work: impl FnOnce(&mut Ledger) -> Result<T, E>,
    ) -> Result<T, E> {
        let started = Instant::now();
        let result = work(ledger);
        self.add(Metric::LedgerWriteNanos, elapsed_nanos(started));
        self.record_ledger_write(ledger.take_write_stats());
        result
    }

    fn record_ledger_write(&self, stats: LedgerWriteStats) {
        self.add(Metric::LedgerFrames, stats.frames);
        self.add(Metric::LedgerFrameBytes, stats.frame_bytes);
        self.add(Metric::LedgerDiskBytes, stats.disk_bytes);
        self.add(Metric::LedgerFlushes, stats.flushes);
        self.add(Metric::LedgerSyncs, stats.syncs);
        self.add(Metric::LedgerDirectorySyncs, stats.directory_syncs);
        self.add(Metric::LedgerSegmentsOpened, stats.segments_opened);
        self.add(Metric::LedgerFrameNanos, stats.frame_nanos);
        self.add(Metric::LedgerCompressNanos, stats.compress_nanos);
        self.add(Metric::LedgerBufferWriteNanos, stats.buffer_write_nanos);
        self.add(Metric::LedgerFlushNanos, stats.flush_nanos);
        self.add(Metric::LedgerSyncNanos, stats.sync_nanos);
        self.add(Metric::LedgerDirectorySyncNanos, stats.directory_sync_nanos);
        self.add(Metric::LedgerSegmentOpenNanos, stats.segment_open_nanos);
    }

    /// Apply one store batch while retaining both the end-to-end time and the
    /// store's non-overlapping SQLite subphase measurements.
    pub fn apply(&self, store: &mut Store, batch: &Batch) -> Result<ApplyStats, StoreError> {
        let result = self.time(Metric::ApplyNanos, || store.apply(batch));
        if let Ok(stats) = &result {
            self.record_apply_stats(stats);
        }
        result
    }

    /// [`Instrument::apply`] for a streamed runtime's setup batch, which must
    /// not reach the metadata mirror before the runtime's admission.
    pub fn apply_unobserved(
        &self,
        store: &mut Store,
        batch: &Batch,
    ) -> Result<ApplyStats, StoreError> {
        let result = self.time(Metric::ApplyNanos, || store.apply_unobserved(batch));
        if let Ok(stats) = &result {
            self.record_apply_stats(stats);
        }
        result
    }

    /// Transfer payload ownership when the producer no longer needs the
    /// batch, allowing a cold planner to retain it without a deep copy.
    pub fn apply_owned(&self, store: &mut Store, batch: Batch) -> Result<ApplyStats, StoreError> {
        let result = self.time(Metric::ApplyNanos, || store.apply_owned(batch));
        if let Ok(stats) = &result {
            self.record_apply_stats(stats);
        }
        result
    }

    /// Apply a closed runtime's source batches under one private SQLite
    /// transaction while retaining the same aggregate attribution as the
    /// ordinary per-source path.
    pub fn apply_closed_bulk_sources(
        &self,
        store: &mut Store,
        batches: Vec<Batch>,
    ) -> Result<ApplyStats, StoreError> {
        let result = self.time(Metric::ApplyNanos, || {
            store.apply_closed_bulk_sources(batches)
        });
        if let Ok(stats) = &result {
            self.record_apply_stats(stats);
        }
        result
    }

    /// Flush the private-cold relational fold at a runtime boundary. The same
    /// counters are used as ordinary batches, while the RAM fold has its own
    /// exclusive timer for the audit UI.
    pub fn flush_bulk_reconciliation(&self, store: &mut Store) -> Result<ApplyStats, StoreError> {
        let result = self.time(Metric::ApplyNanos, || store.flush_bulk_reconciliation());
        if let Ok(stats) = &result {
            self.record_apply_stats(stats);
        }
        result
    }

    /// Apply a streamed runtime's closed sources, collecting their deferred
    /// facts into that runtime's fold, with closed-source attribution.
    pub fn apply_streamed_sources(
        &self,
        store: &mut Store,
        state: &mut ColdReconciliation,
        sources: Vec<StreamedSource>,
    ) -> Result<ApplyStats, StoreError> {
        let result = self.time(Metric::ApplyNanos, || {
            store.apply_streamed_sources(state, sources)
        });
        if let Ok(stats) = &result {
            self.record_apply_stats(stats);
        }
        result
    }

    /// One Stage slice of a chunked streamed source, attributed like the
    /// source's other transactions.
    pub fn apply_streamed_slice(
        &self,
        store: &mut Store,
        state: &mut ColdReconciliation,
        slice: StreamedSource,
    ) -> Result<ApplyStats, StoreError> {
        let result = self.time(Metric::ApplyNanos, || {
            store.apply_streamed_slice(state, slice)
        });
        if let Ok(stats) = &result {
            self.record_apply_stats(stats);
        }
        result
    }

    /// One resolved-row slice of a chunked streamed source.
    pub fn apply_resolved_slice(
        &self,
        store: &mut Store,
        session: &mut ResolvedSession,
        max_bytes: u64,
    ) -> Result<(ApplyStats, bool), StoreError> {
        let result = self.time(Metric::ApplyNanos, || {
            store.apply_resolved_slice(session, max_bytes)
        });
        if let Ok((stats, _)) = &result {
            self.record_apply_stats(stats);
        }
        result
    }

    /// One streamed admission transaction: a batch of trees, or a
    /// runtime's remainder.
    pub fn admit_cold_units(
        &self,
        store: &mut Store,
        fold: ColdReconciliation,
        renumber: &[String],
        states: &[(String, rosetta_core::rows::StreamState)],
    ) -> Result<ColdAdmission, StoreError> {
        let result = self.time(Metric::ApplyNanos, || {
            store.admit_cold_units(fold, renumber, states)
        });
        if let Ok(admitted) = &result {
            self.record_apply_stats(&admitted.stats);
        }
        result
    }

    /// Fold a streamed cold runtime at its admission, with the same
    /// attribution as [`Instrument::flush_bulk_reconciliation`].
    pub fn fold_cold_reconciliation(
        &self,
        store: &mut Store,
        state: ColdReconciliation,
    ) -> Result<ApplyStats, StoreError> {
        let result = self.time(Metric::ApplyNanos, || store.fold_cold_reconciliation(state));
        if let Ok(stats) = &result {
            self.record_apply_stats(stats);
        }
        result
    }

    fn record_apply_stats(&self, stats: &ApplyStats) {
        self.add(Metric::ProjectionAssets, stats.projection_assets);
        self.add(Metric::AssetFilesWritten, stats.asset_files_written);
        self.add(Metric::AssetFilesReused, stats.asset_files_reused);
        self.add(Metric::AssetBytes, stats.asset_bytes);
        self.add(Metric::AssetWriteNanos, stats.asset_write_nanos);
        self.add(Metric::CanonicalApplyNanos, stats.canonical_apply_nanos);
        self.add(Metric::SqliteCommitNanos, stats.sqlite_commit_nanos);
        self.add(Metric::UsageIdentitiesOwned, stats.usage_identities_owned);
        self.add(Metric::UsageCopiesDropped, stats.usage_copies_dropped);
        self.add(Metric::UsageCopiesDisplaced, stats.usage_copies_displaced);
        self.add(Metric::UsageVisibleDisplaced, stats.usage_displaced_visible);
        self.raise(Metric::UsageOwnerBytes, stats.usage_owner_bytes);
        let profile = &stats.profile;
        self.add(Metric::MessageApplyAttempts, profile.message_attempts);
        self.add(
            Metric::ToolResultApplyAttempts,
            profile.tool_result_attempts,
        );
        self.add(Metric::UsageApplyAttempts, profile.usage_attempts);
        self.add(Metric::DriftApplyAttempts, profile.drift_attempts);
        self.add(Metric::OtherApplyAttempts, profile.other_attempts);
        self.add(Metric::SessionTouchAttempts, profile.session_touch_attempts);
        self.add(Metric::SessionTouchRows, profile.session_touch_rows);
        self.add(Metric::OrdinalLookups, profile.ordinal_lookups);
        self.add(Metric::SessionRenumbers, profile.session_renumbers);
        self.add(Metric::SessionRenumberRows, profile.session_renumber_rows);
        self.add(
            Metric::BulkToolRowsReconciled,
            profile.bulk_tool_rows_reconciled,
        );
        self.add(Metric::MessageLookupNanos, profile.message_lookup_nanos);
        self.add(Metric::MessageWriteNanos, profile.message_write_nanos);
        self.add(
            Metric::ToolResultLookupNanos,
            profile.tool_result_lookup_nanos,
        );
        self.add(
            Metric::ToolResultWriteNanos,
            profile.tool_result_write_nanos,
        );
        self.add(Metric::UsageLookupNanos, profile.usage_lookup_nanos);
        self.add(Metric::UsageWriteNanos, profile.usage_write_nanos);
        self.add(Metric::SessionTouchNanos, profile.session_touch_nanos);
        self.add(Metric::DriftApplyNanos, profile.drift_apply_nanos);
        self.add(Metric::OtherApplyNanos, profile.other_apply_nanos);
        self.add(Metric::OrdinalLookupNanos, profile.ordinal_lookup_nanos);
        self.add(Metric::SessionRenumberNanos, profile.session_renumber_nanos);
        self.add(Metric::ToolReconcileNanos, profile.tool_reconcile_nanos);
        self.add(
            Metric::ToolReconcileCleanupNanos,
            profile.tool_reconcile_cleanup_nanos,
        );
    }

    /// Finalize a private projection and record the independently useful
    /// bucket, FTS, index, validation, and journal-mode costs.
    pub fn finish_bulk_load(&self, store: &mut Store) -> Result<BulkLoadStats, StoreError> {
        let result = self.time(Metric::BulkFinalizeNanos, || {
            self.time(Metric::ApplyNanos, || store.finish_bulk_load())
        });
        if let Ok(stats) = &result {
            self.record_bulk_stats(stats);
        }
        result
    }

    /// Finalize the public progressive cold path with the same canonical
    /// accounting as a private rebuild. Search is deliberately absent: its
    /// detached worker reports readiness independently.
    pub fn finish_progressive_load(&self, store: &mut Store) -> Result<BulkLoadStats, StoreError> {
        let result = self.time(Metric::ApplyNanos, || store.finish_progressive_load());
        if let Ok(stats) = &result {
            self.record_bulk_stats(stats);
        }
        result
    }

    fn record_bulk_stats(&self, stats: &BulkLoadStats) {
        self.add(Metric::BulkRenumberRows, stats.renumber_rows);
        self.add(Metric::BulkRenumberNanos, stats.renumber_nanos);
        self.add(Metric::BulkBucketNanos, stats.bucket_nanos);
        self.add(Metric::BulkFtsNanos, stats.fts_nanos);
        self.add(Metric::BulkIndexNanos, stats.index_nanos);
        self.add(Metric::SqliteCommitNanos, stats.commit_nanos);
        self.add(Metric::BulkValidateNanos, stats.validate_nanos);
        self.add(Metric::BulkPragmaNanos, stats.pragma_nanos);
        self.add(Metric::BulkAssetSyncNanos, stats.asset_sync_nanos);
    }

    /// Human-readable report: raw counters plus the derived rates the bench
    /// plan headlines (bytes/sec through read, records/sec through normalize,
    /// ops/sec through apply).
    pub fn report(&self) -> String {
        self.snapshot().report()
    }

    pub fn snapshot(&self) -> InstrumentSnapshot {
        InstrumentSnapshot {
            values: std::array::from_fn(|index| self.values[index].load(Ordering::Relaxed)),
        }
    }

    /// Merge counters produced by an independent cold-preparation worker.
    /// Each worker owns its profiler, so overlapping wall time never makes
    /// row/byte counters race or lose attribution.
    pub fn merge_snapshot(&self, snapshot: &InstrumentSnapshot) {
        for (index, value) in snapshot.values.iter().copied().enumerate() {
            self.values[index].fetch_add(value, Ordering::Relaxed);
        }
    }
}

const PREVIEW_BYTES: usize = 48 * 1024;
const PREVIEW_OPS: usize = 8;

fn truncate_utf8(text: &str, limit: usize) -> (&str, bool) {
    if text.len() <= limit {
        return (text, false);
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

fn preview_value<T: serde::Serialize>(
    representation: &str,
    value: &T,
    original_bytes: Option<usize>,
) -> Value {
    let compact = serde_json::to_vec(value).unwrap_or_default();
    let pretty = serde_json::to_string_pretty(value)
        .unwrap_or_else(|error| format!("<could not serialize audit preview: {error}>"));
    let (preview, truncated) = truncate_utf8(&pretty, PREVIEW_BYTES);
    json!({
        "representation": representation,
        "bytes": original_bytes.unwrap_or(compact.len()),
        "previewBytes": preview.len(),
        "truncated": truncated,
        "data": if truncated {
            format!("{preview}\n… bounded audit preview truncated …")
        } else {
            preview.to_owned()
        },
    })
}

fn source_mode(mode: rosetta_store::SourceMode) -> &'static str {
    match mode {
        rosetta_store::SourceMode::Stage => "stage",
        rosetta_store::SourceMode::Append => "append",
        rosetta_store::SourceMode::Activate => "activate",
        rosetta_store::SourceMode::Abandon => "abandon",
    }
}

fn preview_batch(batch: &Batch, timeline_id: Option<&str>) -> Value {
    let selected_index = timeline_id.and_then(|timeline_id| {
        batch
            .ops
            .iter()
            .position(|op| matches!(op, IngestOp::Message(row) if row.timeline_id == timeline_id))
    });
    let mut sampled = Vec::new();
    if let Some(index) = selected_index {
        sampled.push(&batch.ops[index]);
    }
    for (index, op) in batch.ops.iter().enumerate() {
        if sampled.len() >= PREVIEW_OPS {
            break;
        }
        if Some(index) != selected_index {
            sampled.push(op);
        }
    }
    let source = batch.source.as_ref().map(|source| {
        json!({
            "cursorId": source.cursor_id,
            "sessionId": source.session_id,
            "generation": source.generation,
            "firstSequence": source.first_sequence,
            "mode": source_mode(source.mode),
        })
    });
    let checkpoints: Vec<Value> = batch
        .checkpoints
        .iter()
        .map(|checkpoint| {
            json!({
                "runtimeId": checkpoint.runtime_id,
                "stream": checkpoint.stream,
                "path": checkpoint.path,
                "sessionId": checkpoint.session_id,
                "expectedCheckpointBytes": checkpoint.expected.as_ref().map(String::len),
                "nextCheckpointBytes": checkpoint.next.len(),
                "updatedAt": checkpoint.updated_at,
            })
        })
        .collect();
    preview_value(
        "WriteBatch",
        &json!({
            "opCount": batch.ops.len(),
            "sampleOps": sampled,
            "opsOmitted": batch.ops.len().saturating_sub(sampled.len()),
            "checkpoints": checkpoints,
            "source": source,
        }),
        None,
    )
}

impl InstrumentSnapshot {
    pub fn get(&self, metric: Metric) -> u64 {
        self.values[index(metric)]
    }

    pub fn delta_since(&self, earlier: &Self) -> Self {
        Self {
            values: std::array::from_fn(|index| {
                self.values[index].saturating_sub(earlier.values[index])
            }),
        }
    }

    pub fn report(&self) -> String {
        let mut out = String::new();
        for (metric, name) in ALL {
            let value = self.get(metric);
            if name.ends_with("time") {
                out.push_str(&format!("{name:<30} {:>12.1} ms\n", value as f64 / 1e6));
            } else {
                out.push_str(&format!("{name:<30} {value:>12}\n"));
            }
        }
        out.push_str(&format!(
            "read throughput                {:>12.1} MiB/s\n",
            rate(self.get(Metric::BytesRead), self.get(Metric::ReadNanos)) / (1024.0 * 1024.0)
        ));
        out.push_str(&format!(
            "normalize throughput           {:>12.0} records/s\n",
            rate(
                self.get(Metric::RecordsFramed),
                self.get(Metric::NormalizeNanos)
            )
        ));
        out.push_str(&format!(
            "apply throughput               {:>12.0} ops/s\n",
            rate(self.get(Metric::OpsEmitted), self.get(Metric::ApplyNanos))
        ));
        out
    }
}

fn elapsed_nanos(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

fn rate(amount: u64, nanos: u64) -> f64 {
    if nanos == 0 {
        return 0.0;
    }
    amount as f64 / (nanos as f64 / 1e9)
}

#[cfg(test)]
mod tests {
    use rosetta_core::rows::{MessageKind, MessageRow};
    use rosetta_store::{CheckpointUpdate, SourceMode, SourceWrite};

    use super::*;

    #[test]
    fn counters_accumulate_and_report_renders() {
        let instrument = Instrument::new();
        instrument.add(Metric::RecordsFramed, 5);
        instrument.add(Metric::RecordsFramed, 2);
        let value = instrument.time(Metric::ReadNanos, || 42);
        assert_eq!(value, 42);
        assert_eq!(instrument.get(Metric::RecordsFramed), 7);

        let report = instrument.report();
        assert!(report.contains("records framed"));
        assert!(report.contains("7"));
        assert!(report.contains("records/s"));
        assert!(report.contains("canonical apply time"));
        assert!(report.contains("message lookup time"));
        assert!(!report.contains("source staging time"));
        assert!(!report.contains("pending lookup time"));
        assert!(report.contains("ledger sync time"));
        assert!(report.contains("ledger directory sync time"));
        assert!(report.contains("bulk renumber time"));
        assert!(report.contains("bulk FTS time"));
        assert!(report.contains("publication time"));
    }

    #[test]
    fn snapshots_report_only_the_delta_between_adapters() {
        let instrument = Instrument::new();
        instrument.add(Metric::OpsEmitted, 5);
        let before = instrument.snapshot();
        instrument.add(Metric::OpsEmitted, 7);
        instrument.add(Metric::MessageApplyAttempts, 3);
        let delta = instrument.snapshot().delta_since(&before);

        assert_eq!(delta.get(Metric::OpsEmitted), 7);
        assert_eq!(delta.get(Metric::MessageApplyAttempts), 3);
        assert_eq!(delta.get(Metric::RecordsFramed), 0);
    }

    #[test]
    fn boundary_evidence_follows_one_native_record_into_its_real_write_batch() {
        let instrument = Instrument::new();
        instrument.enable_boundary_evidence();
        let mut messages = IngestOp::project_message(MessageRow {
            timeline_id: "timeline-1".to_string(),
            session_id: "session-1".to_string(),
            ordinal: 7,
            kind: MessageKind::Agent,
            subtype: None,
            uuid: Some("native-1".to_string()),
            parent_uuid: None,
            ts: Some(42),
            model: Some("model-1".to_string()),
            effort: None,
            content: Some("canonical content".to_string()),
            tool: None,
            attachments: Vec::new(),
            citations: Vec::new(),
            group: None,
            response: None,
            block_index: None,
            branch_tool_id: None,
            usage: None,
            agent_version: Some("1.0".to_string()),
            src_cursor: Some(9),
            src_offset: Some(12),
        });
        let message = messages.pop().expect("one canonical message");
        let outcome = LineOutcome::parsed(vec![message.clone()]);
        instrument.observe_normalization(
            "transcript",
            Some(12),
            br#"{"type":"assistant","message":"native content"}"#,
            &outcome,
        );
        instrument.observe_write_batch(&Batch {
            ops: vec![message],
            checkpoints: vec![CheckpointUpdate {
                runtime_id: "runtime-1".to_string(),
                stream: "transcript".to_string(),
                path: "session.jsonl".to_string(),
                session_id: Some("session-1".to_string()),
                expected: Some("old".to_string()),
                next: "new".to_string(),
                updated_at: Some(42),
            }],
            source: Some(SourceWrite {
                cursor_id: 9,
                session_id: "session-1".to_string(),
                generation: 1,
                first_sequence: 0,
                mode: SourceMode::Activate,
            }),
        });

        let evidence = instrument.boundary_evidence().unwrap();
        assert_eq!(evidence["sampleTimelineId"], "timeline-1");
        assert!(
            evidence["parsedRecord"]["data"]
                .as_str()
                .unwrap()
                .contains("native content")
        );
        assert!(
            evidence["normalizedOps"]["data"]
                .as_str()
                .unwrap()
                .contains("canonical content")
        );
        assert!(
            evidence["writeBatch"]["data"]
                .as_str()
                .unwrap()
                .contains("activate")
        );
    }
}
