//! rosetta-pipeline — the phase orchestrators (docs/ingest-engine.html).
//!
//! Three phases, James's framing: **discovery** (what's installed — the app
//! asks the user which to ingest), **meta ingest** (bounded skims so project
//! and session lists render before first paint), **stream** (backfill lanes
//! that parse transcripts and keep cursors durable). Phases take `&dyn` deps
//! so integration tests run whole phases against a temp-dir corpus and an
//! in-memory store.
//!
//! The pipeline owns id derivation: adapters report NATIVE facts, and every
//! rosetta id (runtime, project, session, timeline prefix inputs) is minted
//! here from `rosetta_core::ids`.
//!
//! @atlas layer orchestration · domain ingest
//! @atlas rule pipeline-deps "pipeline → {core, capture, store, adapters}" {
//!   only this -> crate:rosetta-{core, capture, store}, crate:rosetta-adapter-*
//!   see "docs/ARCHITECTURE.md#8-workspace-layout"
//! }

pub mod capture;
pub mod checkpoint;
pub mod closed;
pub mod command;
pub mod discover;
mod document;
pub mod early;
mod exclusions;
mod html_artifacts;
pub use html_artifacts::ArtifactRecovery;
pub mod instrument;
pub mod live;
pub mod meta;
mod meta_journal;
pub use meta_journal::LedgerMetadata;
pub mod plan;
mod presented_media;
pub mod progress;
mod project;
pub mod replay;
pub mod sched;
mod selection;
mod skim;
mod snapshot;
pub mod stream;
pub mod streamed;
mod unreadable;

pub use capture::{CaptureClock, CapturePool, PoolBudgets, PoolStats};
pub use checkpoint::PipeCheckpoint;
pub use closed::{
    BIG_LANES, BIG_SOURCE_BYTES, BlockingEmit, ClosedSource, ColdEmit, ColdWalkOptions,
    EmitOutcome, LaneId, LaneProfile, Samples, SessionLink, StreamedSetup, Tree, TreeId, TreeMap,
    WalkOrder, WalkProfile, WalkSource, WalkSummary, stream_closed_sources_into,
    stream_closed_sources_pooled, streamed_setup, streamed_setup_for, walk_summary,
};
#[doc(hidden)]
pub use closed::{ProbeCounters, ProbeView, WalkOverride, WalkProbe};
pub use command::{RawCommandLocator, read_raw_command};
pub use discover::{
    CensusRoot, Discovery, SessionRoster, discover, discover_root, discover_roots, expand_data_root,
};
pub use early::{BigSourceSplit, ClosedTree, EarlyToolReport, PreparedAdmission, StreamedPreparer};
pub use exclusions::{CwdExclusions, reserve_retired_generation};
pub use instrument::{Instrument, InstrumentSnapshot, Metric};
pub use live::{
    HintMapping, LiveOptions, LiveReport, LiveRunner, PollEvidence, map_changed_hint, map_hint,
    stream_live,
};
pub use meta::{
    AdmissionCheck, AdmissionSources, MetaReport, SessionFile, meta_ingest, meta_ingest_into,
    meta_ingest_inventory_into,
};
pub use plan::{IngestPlan, SessionPlan};
pub use replay::{
    PreparedRuntime, RebuildOptions, RebuildReport, StoppedSource, activate_stopped_source,
    apply_prepared_runtime, prepare_captured_runtime, prepare_runtime, rebuild_runtime,
    rebuild_runtime_with_options,
};
pub use sched::{ColdLane, ColdSchedule, order_runtime_roster};
pub use selection::{
    EffectiveSelection, FilterSet, SelectionFor, Selections, SourceFilters, TakeIn,
};
pub use stream::{
    StreamReport, reserve_unsealed_generation, stream_backfill, stream_backfill_into,
    stream_backfill_withholding_health,
};
pub use streamed::{
    ApplyItem, FlipCaps, RemainderAdmission, Step, StepReport, StreamedRuntime, TreeAdmission,
    TxKind, cut_slices,
};
pub use unreadable::{UnreadableFile, distinct_unreadable};

/// Version of the canonical-op envelope stored in ledger meta frames. Replay
/// routes explicitly by this value instead of assuming today's row JSON.
/// Metadata v3 journals required-source readiness beside canonical metadata.
/// Readers retain support for the legacy operation arrays (v0 and v2).
pub const LEDGER_META_SCHEMA_VERSION: u32 = 3;

/// The largest record the pipeline normalizes. A longer JSONL record is still
/// captured and ledgered whole, up to what one raw ledger frame holds
/// ([`rosetta_capture::MAX_RAW_RECORD_BYTES`]), but projects only a drift
/// fact, like a record type an adapter does not project; replay applies the
/// same rule by size, so a rebuild reproduces it. It is also the metadata
/// skim's bound on one record and every document's default size limit.
pub const MAX_PROJECTED_RECORD_BYTES: usize = 32 * 1024 * 1024;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rosetta_capture::{CaptureError, TailConfig};
use rosetta_store::StoreError;

#[derive(Debug)]
pub enum PipelineError {
    Capture(CaptureError),
    Store(StoreError),
    Config(String),
    Cancelled,
}

impl From<CaptureError> for PipelineError {
    fn from(error: CaptureError) -> Self {
        Self::Capture(error)
    }
}

impl From<StoreError> for PipelineError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl std::fmt::Display for PipelineError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Capture(error) => write!(formatter, "{error}"),
            Self::Store(error) => write!(formatter, "store error: {error:?}"),
            Self::Config(message) => write!(formatter, "pipeline config: {message}"),
            Self::Cancelled => write!(formatter, "ingest cancelled"),
        }
    }
}

impl std::error::Error for PipelineError {}

/// Byte-governed bound for one starter pass over a fresh JSONL source. The
/// pass stops at the first batch boundary at or past `max_bytes`, activates
/// the clean prefix, and seals its generation — the unread remainder becomes
/// ordinary append growth for a later completion pass. Bytes govern because
/// they bound the slice's wall time (and boost preemption); the record floor
/// guarantees minimum content when single records are huge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SliceBudget {
    /// Soft byte target; the stop check runs at batch boundaries, so one
    /// budgeted batch of overshoot is expected.
    pub max_bytes: u64,
    /// Never pause before this many complete records. Also the record
    /// granularity of budgeted batches — and therefore of the stop check.
    pub min_records: u32,
}

impl SliceBudget {
    /// Measured default: the knee of the 2026-08-31 slice-sweep campaign
    /// over a frozen 9-runtime snapshot (5 repeats, 32k–2m grid). Starter
    /// drain stays ~3–5 s at every budget on that corpus; 1 MiB roughly
    /// halves the full cold drain against 256 KiB (≈35 s → ≈19 s, within
    /// ≈5 s of the unsliced floor), while 2 MiB trades starter latency for
    /// little further gain. Still a `--slice-budget` tunable per machine.
    pub const STARTER: Self = Self {
        max_bytes: 1024 * 1024,
        min_records: 24,
    };
}

/// Bounds for one ingest run. Every limit is explicit so the profiler can
/// attribute cost to a knob.
#[derive(Debug, Clone)]
pub struct IngestOptions {
    /// Bounded archive search and its process-local shared index.
    pub artifact_recovery: ArtifactRecovery,
    /// Start-time folder policy, applied before metadata or source capture.
    /// Existing history is retained; removing a rule allows capture to resume.
    pub exclude_cwds: CwdExclusions,
    /// Skim windows — the meta-phase promise is enforced by these bounds.
    pub skim_head_bytes: usize,
    pub skim_tail_bytes: usize,
    /// Optional complete-record scan after the head, used only when an
    /// adapter says a useful metadata fact is still missing.
    pub skim_fallback_bytes: usize,
    pub skim_fallback_records: usize,
    /// Walk cap per data root.
    pub max_files: usize,
    /// Framing bounds for the stream phase.
    pub tail: TailConfig,
    /// Transient-read retries per file before the lane gives up.
    pub max_retries: u32,
    /// Files per runtime that receive a rotating forced replay each run. This
    /// is the bounded audit lane for same-size rewrites outside the tail anchor.
    pub audit_files_per_run: usize,
    /// `Some` bounds each JSONL pass to a starter slice (fresh first
    /// generations early-activate at the boundary; active generations simply
    /// pause). The daemon keeps the budget on for BOTH its starter and
    /// completion lanes so an app boost is never stuck behind more than one
    /// slice of anything. `None` — the default, and the setting for finite
    /// ingest, rebuild, audits, and boost passes — reads every source to
    /// EOF. Snapshot-driver sources (SQLite/document) always stream whole:
    /// their revision identity is a whole-content hash.
    pub starter_budget: Option<SliceBudget>,
    /// `true` for a pass of a private cold build — the fresh build's
    /// closed-source walk and a resumed fresh start's catch-up: no generation
    /// of any source is published yet, and publication needs every source at
    /// a terminal generation. Such a pass ends a generation wherever the file
    /// stops it, by the rules of an end of file:
    /// - a source whose writer is mid-append (the file ends inside a record)
    ///   ends at its last complete record, and the unterminated suffix stays in
    ///   the checkpoint as ordinary append growth for the live runner;
    /// - a source that vanishes, or keeps changing under every retry, after
    ///   part of a generation was read ends that generation at the last record
    ///   read (one that was never read is left to the caller);
    /// - an unclean generation activates its parseable rows even when it
    ///   replaces another, which has not been published either.
    ///
    /// `false` — the default, and every live and disk-cold pass — leaves the
    /// first two staged until a later read completes them, and lets an unclean
    /// replacement abandon so the published generation survives.
    pub private_build: bool,
    /// `true` for the closed-source passes of a runtime admitted per root
    /// tree: each JSONL pass reads a transcript only up to its metadata cut
    /// ([`SessionFile::cut_len`]), so a session is complete as of the
    /// metadata it was listed with, and growth past the cut is ordinary
    /// append growth for the live runner. A rewrite drops the cut for the
    /// rest of its pass; documents and snapshots have none. Only
    /// `closed_pass_options` sets it, so runtime admission (declared, fallen
    /// back to, or forced) and every live, resumed and finite pass read to
    /// the end, as before.
    pub cut_bounded: bool,
    /// Process-local cooperative cancellation. It is deliberately not a
    /// checkpoint or canonical fact; cold workers check it at bounded record
    /// batches so app shutdown can discard the private build cleanly.
    pub cancel: Option<Arc<AtomicBool>>,
    /// RAM-only cold progress; absent on the ordinary live path.
    pub progress: Option<Arc<dyn progress::ColdProgressObserver>>,
    /// Whether capture observes the files an agent sent the user by path
    /// (images and MP4/MOV video) and ledgers them. `true` by default.
    /// `false` leaves every such file a path reference and writes no media
    /// frame; it exists for frozen before/after pairs.
    pub observe_presented_media: bool,
    /// What each runtime's enrollment source selects, by runtime id.
    /// `None` — the default, and every format-1 enrollment — reads each
    /// runtime exactly as before: whole, less `exclude_cwds`. `Some`: a
    /// runtime absent from the map reads nothing ([`IngestOptions::selection`]).
    pub selections: Option<Arc<Selections>>,
}

impl IngestOptions {
    pub(crate) fn check_cancelled(&self) -> Result<(), PipelineError> {
        if self
            .cancel
            .as_ref()
            .is_some_and(|cancel| cancel.load(Ordering::Relaxed))
        {
            Err(PipelineError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// How a pass reads `runtime_id`. With no selections, [`SelectionFor::Plain`].
    /// A runtime in the map is `Plain` when its selection
    /// [`is_plain`](EffectiveSelection::is_plain), `Whole` when it is a
    /// [`whole_pass`](EffectiveSelection::whole_pass), and `Selected`
    /// otherwise. A runtime missing from the map is
    /// [`SelectionFor::Nothing`]: a selection fails closed.
    pub fn selection(&self, runtime_id: &str) -> SelectionFor {
        let Some(selections) = &self.selections else {
            return SelectionFor::Plain;
        };
        match selections.get(runtime_id) {
            None => SelectionFor::Nothing,
            Some(selection) if selection.is_plain() => SelectionFor::Plain,
            Some(selection) if selection.whole_pass() => SelectionFor::Whole(Arc::clone(selection)),
            Some(selection) => SelectionFor::Selected(Arc::clone(selection)),
        }
    }

    /// No folder or session policy applies to `runtime_id`: nothing is left
    /// out by `exclude_cwds`, and its selection is [`SelectionFor::Plain`].
    /// A shortcut that skips the admission filter for a runtime is sound
    /// only when this holds.
    pub fn folder_policy_is_empty(&self, runtime_id: &str) -> bool {
        self.exclude_cwds.is_empty() && matches!(self.selection(runtime_id), SelectionFor::Plain)
    }
}

impl Default for IngestOptions {
    fn default() -> Self {
        Self {
            artifact_recovery: ArtifactRecovery::default(),
            exclude_cwds: CwdExclusions::default(),
            skim_head_bytes: 64 * 1024,
            skim_tail_bytes: 16 * 1024,
            skim_fallback_bytes: 128 * 1024,
            skim_fallback_records: 256,
            max_files: 100_000,
            tail: TailConfig::json_lines(),
            max_retries: 3,
            audit_files_per_run: 1,
            starter_budget: None,
            private_build: false,
            cut_bounded: false,
            cancel: None,
            progress: None,
            observe_presented_media: true,
            selections: None,
        }
    }
}
