//! rosetta-core — the canonical model: row types mirroring the projection DDL,
//! the [`IngestOp`] stream every adapter normalizes into, deterministic ids,
//! and the pure fold helpers. Zero IO dependencies by design; every function
//! here benches and tests in isolation (docs/ingest-engine.html).
//!
//! @atlas layer model · domain normalize
//! @atlas rule core-is-a-leaf "core depends on nothing internal" {
//!   only this -> nothing
//!   see "docs/ARCHITECTURE.md#8-workspace-layout"
//! }

pub mod assets;
pub mod context;
pub mod fold;
pub mod html_artifacts;
pub mod ids;
mod op_scope;
pub mod ops;
pub mod presented_media;
pub mod rows;
pub mod timeline;
pub mod usage_totals;

pub use usage_totals::{ModelUsageTotal, SessionUsageTotals};

pub use assets::{ImageAsset, ProjectionAsset};
pub use ops::IngestOp;
pub use rows::{
    DriftFact, EditKind, FileEditRow, GitCommitRow, MessageKind, MessageRow, Ms, PlanRow,
    ProjectRow, RuntimeProvenance, RuntimeRow, ServiceTier, SessionActivity, SessionDelegation,
    SessionRole, SessionRow, SessionTitleRow, SessionUsageRow, StreamState, TaskRow, TaskStatus,
    TitleKind, TokenSnapshot, ToolCall, UsageScope,
};
pub use timeline::{
    CanonicalError, CanonicalText, CollaborationChannel, CollaborationEvent,
    CollaborationEventKind, CollaborationStatus, CorrelationDerivation, EvidenceOrder, FailureKind,
    GroupDerivation, GroupKind, MessageDetail, NativeToolRef, ParticipantColor, Provenance,
    ResponseGroup, SearchLanes, SourceIdentity, StatusBasis, TaskSnapshot, TaskSnapshotItem,
    TimelineBody, TimelineEntry, TimelineGroup, ToolAction, ToolActionKind, ToolCorrelation,
    ToolFailure, ToolFoldState, ToolInteraction, ToolOutcomePatch, ToolRequestPatch, ToolStatus,
    ToolStatusFact, ToolTiming, ToolUpdatePatch, UsageCost, WorkflowAttempt, WorkflowJournalKind,
    WorkflowJournalObservation, WorkflowPhase, WorkflowResultKind, WorkflowRun, WorkflowRunStatus,
    WorkflowUsage, WorkflowWorker, WorkflowWorkerState,
};
