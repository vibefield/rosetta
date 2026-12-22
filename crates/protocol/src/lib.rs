//! rosetta-protocol — the L3 wire contract (docs/ARCHITECTURE.md §8).
//!
//! One backend-neutral contract, per the 2026-08-26 search specification in
//! docs/ingest-engine.html: structured filters only (no engine query syntax
//! on the wire), ordering by score then a stable `timeline_id` tie-break,
//! numerical scores diagnostic-only, and every search response carrying
//! readiness + projection identity so a lagging index can never masquerade
//! as a complete empty result. Row payloads are the `rosetta-core` types
//! themselves (their serde shape IS the wire shape) — no DTO mirrors, the
//! spaghetti anti-pattern. TypeScript bindings generate from these types via
//! ts-rs under the `ts` feature; consumers never hand-write a second parser.
//!
//! Pagination follows the exact-watermark rule: a cursor binds the session
//! watermark at first page; on mismatch the server answers
//! [`ErrorCode::CursorExpired`] — match or expired, never a silent rebase.
//!
//! @atlas layer wire-types · domain api
//! @atlas rule thin-protocol "protocol depends on almost nothing" {
//!   only this -> crate:rosetta-core
//!   see "docs/ARCHITECTURE.md#8-workspace-layout"
//! }

use serde::{Deserialize, Serialize};

mod context;
pub use context::*;
mod ingestion;
pub use ingestion::*;
mod sources;
pub use sources::*;
mod spend;
pub use spend::*;
mod stores;
pub use stores::*;
mod turns;
pub use turns::*;

pub use rosetta_core::assets::ImageVariant;
pub use rosetta_core::rows::{
    Ms, ProjectRow, RuntimeProvenance, RuntimeRow, SessionActivity, SessionRole, SessionRow,
    StreamState, TokenSnapshot,
};
pub use rosetta_core::{TimelineBody, TimelineEntry, UsageCost};
pub use rosetta_search::{SearchHit, SearchReadiness, SearchState};
pub use rosetta_store::hot::{Mutation, Stamp};
pub use rosetta_store::html_artifacts::{ArtifactEntry, ArtifactListRequest, ArtifactPage};
pub use rosetta_store::queries::{
    ContributionRow, HeatmapDay, HourTotal, ModelDay, ModelHour, ResponseRuntime, Spend,
};
pub use rosetta_store::timeline_meta::{
    TimelineMeta, TimelineMetaArtifact, TimelineMetaArtifactSource, TimelineMetaPlan,
    TimelineMetaPlanSource, TimelineMetaTask, TimelineMetaWorkflow,
};
pub use rosetta_store::turn_read::{
    ConversationTurn, KindCount, McpCalls, RUN_MEDIA_MAX, TURN_PARTS_MAX, TURN_PREVIEW_MAX_BYTES,
    TurnMark, TurnMedia, TurnOutcome, TurnPart, TurnRun, TurnState,
};
pub use rosetta_store::turns::{TurnGap, TurnSpan};

/// Bumped on any breaking change to routes or frame shapes.
/// 21 (2026-09-22): usage facts, read-time response cost, spend beside every
/// aggregate token figure, and `/api/pricing` (ARCHITECTURE §4.1.3).
/// 22 (2026-09-23): `TokenSnapshot.requests`, the request count of an aggregate.
/// 23 (2026-09-24): `unrecorded_output` beside every spend figure, and the
/// unpriced-model coverage report on `/api/pricing`.
/// 24 (2026-09-30): cumulative reported-cost adjustment beside aggregate spend.
/// 25 (2026-10-01): WebP image renditions on asset and canonical file-read URLs.
/// 27 (2026-10-09): `/api/activity`, every top-level session's turn spans in
/// a time window (ARCHITECTURE §5).
/// 28 (2026-10-30): captured HTML artifact library and session content reads.
/// 29 (2026-10-30): HTML recovery provenance and published links in session metadata.
/// 30 (2026-11-05): the artifact export door, by digest since 2026-11-06
/// (`POST /api/sessions/{id}/artifacts/{publication_id}/export`), a publication's
/// `description` and `dropped_files`, the library revision as the list cursor's
/// binding, `artifacts_changed` on `/ws/meta`, and `artifacts_revision` on
/// `/api/status` (RO-32, RO-33, RO-34a, RO-35).
/// Still 30 (2026-12-22): `/api/spend` and `usage_moved` on `/ws/meta`
/// (ARCHITECTURE §4.1.3), and a session's context window, only add. A client
/// passes over a mutation it doesn't know, and refuses every other number.
pub const PROTOCOL_VERSION: u32 = 30;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct StatusResponse {
    pub protocol_version: u32,
    pub schema_version: i64,
    /// The open projection passed fail-closed schema admission; canonical
    /// queries are serveable.
    pub canonical_ready: bool,
    pub search: SearchState,
    /// Live-daemon health; `None` when the projection is served without an
    /// ingest loop (tests, static serving).
    pub daemon: Option<DaemonStatus>,
    /// The artifact library's revision (RO-35): the value `GET /api/artifacts`
    /// cursors bind and `/ws/meta`'s `artifacts_changed` announces, so a
    /// client that connects later knows where the library stands. Null while
    /// the projection is unpublished or unreadable; daemons before protocol
    /// 30 omit it.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(optional = nullable, type = "number | null"))]
    pub artifacts_revision: Option<u64>,
}

/// `POST /api/sessions/{id}/artifacts/{publication_id}/export` (RO-32,
/// protocol 30, by digest since 2026-11-06): place one captured page, its own
/// bytes, as `index.html` in a directory a host serves from an origin of its
/// own. Bearer only; a session grant never reaches it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ArtifactExportRequest {
    /// The directory, absolute, strictly below the daemon's `--export-root`.
    /// No component below the root may be a symbolic link. It is created
    /// (0700) when absent, and the page lands at `<into>/index.html`.
    pub into: String,
    /// Absent: the page's own bytes, linked or copied. `room`: the room's
    /// shell written around the page instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub shell: Option<ExportShell>,
}

/// A shell an export may write around its page, on request only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum ExportShell {
    /// `rosetta_core::html_artifacts::runnable_document`: the room's preview
    /// shell for an origin of its own, at `SHELL_VERSION`.
    Room,
}

/// The export door's answer. The same page already at the same path answers
/// the same and writes nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ArtifactExportResponse {
    /// The file at `<into>/<page.path>`.
    pub page: ExportedObject,
    /// The publication's other files, each beside the page. Empty until
    /// rosetta keeps a multi-file publish's members (RO-34b).
    pub members: Vec<ExportedObject>,
    /// When rosetta observed the captured file (Unix ms); null for a page
    /// recorded inline in its publication.
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub captured_at: Option<i64>,
    pub method: ExportMethod,
    /// The room's environment for a captured page, whatever `shell` asked.
    pub environment: ExportEnvironment,
    /// The shell written around the page; absent for the page's own bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub shell: Option<ExportedShell>,
}

/// One file an export placed, named by its path inside `into`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ExportedObject {
    /// Relative to `into`: `index.html` for the page.
    pub path: String,
    /// The BLAKE3 digest of the file's bytes, lowercase hex. A page placed
    /// as itself carries the capture's own digest, the library's
    /// `asset.digest`.
    pub blake3: String,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub bytes: u64,
}

/// How the page reached `into`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum ExportMethod {
    /// A hard link to the asset store's own file: one inode under two names,
    /// so the holder never opens it for writing and replaces it by rename.
    Link,
    /// A file of its own: a copy verified against the digest (another
    /// volume, or a filesystem without hard links), or the shell's document.
    Copy,
}

/// The room's environment for a captured page, as data: the public hosts it
/// admits beside the page's own origin and the theme variables a page's
/// author wrote against (`rosetta_core::html_artifacts::SHELL_HOSTS` and
/// `SHELL_VARIABLES`). A serving host builds its own policy and theme from
/// them without holding a platform's list or wrapping the page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ExportEnvironment {
    /// Per Content-Security-Policy directive (`script-src`, `style-src`,
    /// `font-src`), the `https` hosts the room admits.
    pub hosts: std::collections::BTreeMap<String, Vec<String>>,
    /// Per CSS custom property (`--color-text-primary`, …), its light value.
    pub variables: std::collections::BTreeMap<String, String>,
}

impl ExportEnvironment {
    /// The room's own environment, read from `rosetta_core::html_artifacts`.
    pub fn room() -> Self {
        use rosetta_core::html_artifacts::{SHELL_HOSTS, SHELL_VARIABLES};
        Self {
            hosts: SHELL_HOSTS
                .directives()
                .into_iter()
                .map(|(directive, hosts)| (directive.to_owned(), owned(hosts)))
                .collect(),
            variables: SHELL_VARIABLES
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
        }
    }
}

fn owned(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

/// The shell an export wrote around its page (`shell: "room"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ExportedShell {
    /// `rosetta_core::html_artifacts::SHELL_VERSION`.
    pub version: String,
    /// The capture the shell wraps: the library's `asset.digest`.
    pub source_blake3: String,
    /// The public hosts the shell's own policy admits, each once.
    pub hosts: Vec<String>,
}

/// The serve process's liveness surface — the health panel's one read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct DaemonStatus {
    pub started_at: Ms,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub uptime_ms: u64,
    pub runtimes: Vec<RuntimeIngestStatus>,
    pub hub: HubStatus,
    /// Cold-start progress. Answers from process start, so the app can
    /// render honest meters before the projection is even readable.
    pub ingest: IngestProgress,
    /// What the daemon keeps on this machine, part by part (2026-11-23):
    /// the record it keeps for good and what it rebuilds from it. Null until
    /// its first measurement lands and from a serve path that measures
    /// nothing; older daemons omit the field, which means unknown.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(optional = nullable))]
    pub storage: Option<DaemonStorage>,
    /// The daemon process's own memory (2026-11-23). Null where the platform
    /// says nothing; older daemons omit the field, which means unknown.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(optional = nullable))]
    pub memory: Option<DaemonMemory>,
    /// Each store the daemon serves, in record order (2026-11-26). Absent from
    /// a daemon that serves one store, as today and as older daemons do, so a
    /// reader takes its absence for one store. The phase and readiness above
    /// fold every store's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional = nullable))]
    pub stores: Option<Vec<StoreStatus>>,
}

/// The daemon's files on this machine, by part, in bytes allocated on disk
/// (what `du` counts). Measured by a background walk, at most every few
/// seconds and only while a client asks; `measured_at` says when, so a
/// figure is never presented fresher than it is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct DaemonStorage {
    /// The raw ledger: every source as rosetta read it, compressed. The one
    /// part kept for good — everything below is rebuilt from it. A cold
    /// build's staged generation counts while it is written.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub record_bytes: u64,
    /// The canonical projection on disk: the SQLite file, its journal, and a
    /// cold build's copy while publication writes it. Zero while a cold build
    /// holds the archive in memory ([`DaemonMemory::archive_bytes`]).
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub archive_bytes: u64,
    /// The detached search index (`<projection>.search`).
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub search_bytes: u64,
    /// The asset members (`<projection>.assets`): images and files agents
    /// sent, their display renditions, captured pages.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub media_bytes: u64,
    /// Unix milliseconds when the walk that measured these finished.
    pub measured_at: Ms,
}

/// The daemon process's memory, read when the status is asked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct DaemonMemory {
    /// The process's physical footprint, what Activity Monitor shows (the
    /// resident size where the platform keeps no footprint).
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub footprint_bytes: u64,
    /// What SQLite holds in this process while a cold build keeps the archive
    /// in memory: that generation's pages, with the page caches beside them.
    /// Null once the archive is on disk.
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub archive_bytes: Option<u64>,
}

/// Where the daemon's ingest is in its life. `AwaitingConsent` means the
/// census is on the board and nothing has been read — the USER decides
/// which runtimes enroll. `MetadataReady` is the audit phase after every
/// bounded skim has committed, before complete-record streaming begins.
/// Parallel cold starts may already be streaming at that boundary; use
/// [`IngestProgress::metadata_ready_at`] to observe it in any phase. `Live`
/// means the watch loop owns the store and the cold backfill is history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum IngestPhase {
    Discovering,
    AwaitingConsent,
    Backfilling,
    MetadataReady,
    Restoring,
    Finalizing,
    Publishing,
    Live,
}

/// One runtime's position in the cold backfill queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum BackfillState {
    Queued,
    Skimming,
    Streaming,
    Preparing,
    Applying,
    Done,
}

/// What a runtime's still-`Pending` sessions wait for on this process's cold
/// attempt — the only promise a client may make about when one opens. It
/// names no order, position or time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum AdmissionCourse {
    /// A fresh build admits the runtime per root tree, newest trees first in
    /// lanes: most trees open as they close, while a bound or tainted tree
    /// waits for the runtime's close.
    PerTree,
    /// A fresh build admits the runtime whole, so each of its sessions opens
    /// when the runtime finishes importing: an adapter that declares runtime
    /// admission, a truncated walk's fallback, or the path walk.
    AtRuntimeClose,
    /// A resumed attempt, across a launch or in process after a pause,
    /// withholds every session it has not opened before until it publishes.
    AtPublication,
}

/// The ingest block on [`DaemonStatus`]: phase, first-pass boundary, and meters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct IngestProgress {
    pub phase: IngestPhase,
    /// Cold-run controls and execution state, independent of work phase.
    /// Absent on older daemons, static readers, and metadata-audit mode.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(optional = nullable))]
    pub run: Option<Ingestion>,
    /// Unix milliseconds when this process finished publishing the first
    /// bounded metadata pass for all active runtimes. Sessions and projects
    /// can be listed; transcript, aggregate, and search readiness are separate.
    /// Sticky through later phases and live work, even when streaming began
    /// before the last skim. A restart establishes a new stamp after its own
    /// metadata pass, including on warm starts. Null until that boundary;
    /// older daemons omit the field, which means the boundary is unknown.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(optional = nullable, type = "number | null"))]
    pub metadata_ready_at: Option<Ms>,
    /// Installed runtimes in serve order.
    pub runtimes: Vec<RuntimeBackfill>,
    /// The ProgressBoard's per-project fold, largest plans first. Empty
    /// until the skims settle the plan, and absent from daemons that
    /// predate it.
    #[serde(default)]
    pub projects: Vec<ProjectBackfill>,
}

/// Cold-start progress for one project: the RAM board's fold of pass
/// outcomes over the settled ingest plan. Denominators are census figures;
/// `sessions_done` counts sessions whose last queued cold task finished.
/// Nothing here is durable — a restart rebuilds it from the plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ProjectBackfill {
    /// Canonical project id; `None` is the unassigned bucket (sessions
    /// whose ownership bounded meta could not prove).
    pub project_id: Option<String>,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub sessions_total: u64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub sessions_done: u64,
    /// Source-size estimate; zero when the payload total is unknown, including
    /// database/document snapshots and recovery from a partially captured run.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub bytes_total: u64,
    /// Framed payload bytes processed for this project's sessions — never
    /// physical read amplification, so the meter tracks `bytes_total`
    /// honestly. May still run past it when sources grow mid-backfill;
    /// meters clamp.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub bytes_streamed: u64,
}

/// Cold-start progress for one runtime. Denominators come from discovery's
/// census walk; numerators advance live while the writer streams, so both
/// meters are determinate: skims measure in files, streams in bytes.
///
/// Entries are keyed by `runtime_id` since 2026-09-12: a supervisor may enroll
/// several roots of one kind, so `kind` alone no longer identifies a row.
/// Both additions carry serde defaults, so an older daemon's block still parses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct RuntimeBackfill {
    pub kind: String,
    /// Canonical runtime id (`RuntimeRow.id`); empty from a daemon that
    /// predates it.
    #[serde(default)]
    pub runtime_id: String,
    /// The enrollment file's presentation label, for enrolled runtimes.
    #[serde(default)]
    pub label: Option<String>,
    pub state: BackfillState,
    /// Census file denominator from discovery's walk.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub files_total: u64,
    /// Streamable source size; zero when the payload total is unknown (for
    /// example serialized database rows). It excludes inventory-only files
    /// once the fresh plan settles. Not an estimate of total ingest work.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub bytes_total: u64,
    /// Skim meter numerator: files skimmed so far.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub files_skimmed: u64,
    /// Stream meter numerator: transcript bytes read so far.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub bytes_streamed: u64,
    /// Sessions identified so far; advances during the bounded skim before
    /// the complete, ownership-settled metadata batch becomes public.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub sessions_total: u64,
    /// Transcript records parsed so far.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub records: u64,
    /// When this runtime's `Pending` sessions open on the current cold
    /// attempt (2026-11-03), kept after it goes live. Null from a daemon that
    /// predates it and for serve paths without a cold attempt (warm start,
    /// disk-progressive): a client then falls back to what it can infer.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(optional = nullable))]
    pub admission_course: Option<AdmissionCourse>,
    /// The store this row reads for (2026-11-26). One runtime appears once per
    /// store with a source over it, so a reader keys rows by (store, runtime
    /// id). Absent from a daemon that serves one store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional = nullable))]
    pub store: Option<String>,
}

/// One probed agent adapter — the roll call's row. Census facts only
/// (counts, sizes, a newest-touch stamp), never content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct DiscoveryRow {
    pub kind: String,
    /// The layout's `~/...` form — machine-independent, names no home.
    pub data_root: String,
    /// The root exists and holds at least one file a layout stream claims.
    pub installed: bool,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub files: u64,
    /// Content-free session estimate: one per authoritative transcript file,
    /// including child sessions. May differ from the admitted session count.
    /// Null for layouts without a file-based estimate or a truncated census;
    /// zero when a complete supported census finds no transcripts. Older
    /// daemons omit this field; consumers must treat absence as unknown too.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(optional = nullable, type = "number | null"))]
    pub sessions: Option<u64>,
    /// The conversations among them: transcripts whose name puts the session
    /// at the root of its own tree. An agent whose names cannot tell a child
    /// from a root counts both. Null where `sessions` is, and where a
    /// transcript's name did not say its session. Older daemons omit it.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(optional = nullable, type = "number | null"))]
    pub conversations: Option<u64>,
    /// How many of those conversations this daemon already holds, by session
    /// id, in any store, counted when the route answers. Null where
    /// `conversations` is. Older daemons omit it.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(optional = nullable, type = "number | null"))]
    pub held: Option<u64>,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub bytes: u64,
    pub newest_modified_ms: Ms,
    /// Consent already granted — persisted from an earlier run, the CLI,
    /// or this run's enable call.
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct DiscoveriesResponse {
    pub discoveries: Vec<DiscoveryRow>,
}

/// Consent: the kinds the user chose on the roll call. Only installed
/// kinds are grantable, and only while the daemon is awaiting consent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct EnableRequest {
    pub kinds: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct EnableResponse {
    pub enabled: Vec<String>,
}

/// Attention-directed ingestion: the reader opened a session that is still
/// in the backfill queue — move it to the front.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct BoostRequest {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct BoostResponse {
    /// Recorded. Advisory: an id the queue never meets simply expires.
    pub queued: bool,
}

/// One watched runtime's live-ingest counters, cumulative since start.
/// Keyed by `runtime_id` since 2026-09-12 (see [`RuntimeBackfill`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct RuntimeIngestStatus {
    pub kind: String,
    /// Canonical runtime id (`RuntimeRow.id`); empty from a daemon that
    /// predates it.
    #[serde(default)]
    pub runtime_id: String,
    /// The enrollment file's presentation label, for enrolled runtimes.
    #[serde(default)]
    pub label: Option<String>,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub ticks: u64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub events: u64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub polls: u64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub rescans: u64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub admissions: u64,
    /// Rows written by the live lane (inserts + replacements).
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub live_rows: u64,
    /// Last tick that moved data (events, admissions, rescans, or rows) —
    /// idle polling does not count as activity.
    pub last_activity_ms: Option<Ms>,
    /// As [`RuntimeBackfill::store`]: rows are keyed by (store, runtime id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional = nullable))]
    pub store: Option<String>,
}

/// Hub fan-out counters, cumulative since start.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HubStatus {
    /// Live subscriptions across all topics.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub subscribers: u64,
    /// Warm per-session tail rings.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub rings: u64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub session_mutations: u64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub meta_events: u64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub resyncs: u64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub rings_evicted: u64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub overflow_rewarms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct RuntimesResponse {
    pub runtimes: Vec<RuntimeRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ProjectsResponse {
    pub projects: Vec<ProjectRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SessionsResponse {
    pub sessions: Vec<SessionRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SessionResponse {
    pub session: SessionRow,
}

/// One backward page of a session timeline, oldest-first within the page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct TimelinePage {
    pub entries: Vec<TimelineEntry>,
    /// Projection generation shared by the snapshot, pages, and exact reads.
    pub watermark: String,
    /// Opaque continuation for the next older page; `None` at the top of
    /// the timeline. Expires (HTTP 410, [`ErrorCode::CursorExpired`]) when
    /// the session's projection was rewritten under it.
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct TimelineEntryResponse {
    pub entry: TimelineEntry,
    pub watermark: String,
}

/// Complete shared speech for one team-member session. Private work is not
/// part of this response; response runtimes carry no content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CollaborationTimeline {
    pub entries: Vec<TimelineEntry>,
    pub response_runtimes: Vec<ResponseRuntime>,
}

/// Exact shell/code source recovered from the raw ledger only after an
/// explicit disclosure. Timeline pages never carry this payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CommandResponse {
    pub command: String,
}

/// Internals of the opaque timeline cursor. Serialized as JSON inside the
/// opaque string; clients must never construct or inspect it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimelineCursor {
    pub session_id: String,
    /// Lowest ordinal already delivered; the next page is strictly older.
    pub before: i64,
    /// Exact commit watermark bound at first page.
    pub watermark: String,
}

impl TimelineCursor {
    pub fn encode(&self) -> String {
        serde_json::to_string(self).expect("cursor serialization is infallible")
    }

    /// `None` = malformed or foreign — treat exactly like an expired cursor.
    pub fn decode(text: &str) -> Option<Self> {
        serde_json::from_str(text).ok()
    }
}

/// Search request: structured text plus filters. No backend query syntax.
/// Search covers prompts and replies only (2026-09-09): `kind` accepts `user`
/// or `agent`, and any other kind is HTTP 400 rather than an empty answer.
/// `is_error` is retained on the wire for tool-status filtering but is
/// rejected while tool activity is not indexed.
/// `agent` selects a runtime family (`claude-code`, `codex`, …), while
/// `runtime` selects one concrete runtime id.
///
/// Protocol 18 (2026-09-09) adds the live-monitor shape of a search: `sessions`
/// names the sessions a reader can jump to and `prefix` lets a remembered
/// fragment of a word match, so a monitor of running agents can ask one
/// question per keystroke instead of one per agent.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SearchRequest {
    pub q: String,
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub limit: Option<i64>,
    pub session: Option<String>,
    /// Comma-separated canonical session ids searched as one scope, at most
    /// 256. Each id is widened to its subagent tree, so a hit inside a
    /// delegated child still answers for the root the reader navigates to.
    /// An alternative to `session`, never combined with it.
    pub sessions: Option<String>,
    /// Widen every term of three or more characters to the tokens it begins;
    /// phrases stay exact. Absent means off.
    pub prefix: Option<bool>,
    pub runtime: Option<String>,
    pub agent: Option<String>,
    pub project: Option<String>,
    pub kind: Option<String>,
    pub is_error: Option<bool>,
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub after_ts: Option<Ms>,
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub before_ts: Option<Ms>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SearchResponse {
    pub state: SearchState,
    pub hits: Vec<SearchHit>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HeatmapResponse {
    pub days: Vec<HeatmapDay>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ContributionResponse {
    pub rows: Vec<ContributionRow>,
}

/// The price book behind every cost figure (ARCHITECTURE §4.1.3): one
/// list-price-equivalent basis for every agent, the pricing version in use
/// (the book plus the calculator revision), and the version the projection's
/// rollup was priced with (the daemon prices it again when they differ).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct PricingResponse {
    /// Always `list_price_equivalent`: what recorded usage would cost at the
    /// model creator's API list price. Provider-billed amounts are separate.
    pub basis: String,
    pub catalog_version: String,
    pub projection_version: Option<String>,
    /// The book in use; older daemons, whose book is always their own, omit
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub book: Option<PriceBook>,
    pub models: u32,
    pub sources: Vec<PricingSource>,
    /// Coverage: every model in the open projection with usage the catalog
    /// could not price, largest first. A new model shows up here the day it
    /// is first used, before anyone notices a low figure.
    pub unpriced: Vec<UnpricedModel>,
}

/// Which prices are in use.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct PriceBook {
    /// The same text as `catalog_version`.
    pub version: String,
    /// When the book last changed, an RFC 3339 instant.
    pub date: String,
    /// Whether it is the daemon's own table, no newer price file being in use.
    pub built_in: bool,
}

/// One model's unpriced usage in the open projection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct UnpricedModel {
    /// The model id as the agent recorded it.
    pub model: String,
    /// `unknown_model` when no catalog id or alias matches it; otherwise
    /// `unpriced` (a tier, route, missing rate or uncounted aggregate).
    pub reason: String,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub tokens: i64,
    /// First and last hour buckets holding unpriced usage, UTC ms.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub first_hour_ms: i64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub last_hour_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct PricingSource {
    pub name: String,
    pub url: String,
    pub revision: String,
    pub sha256: String,
    pub license: String,
}

/// What one project's heatmap figure decomposes into over the same window:
/// per-model days (they sum back to the heatmap's exactly) and an
/// hour-of-day profile. Both obey the request's timezone offset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct UsageResponse {
    pub models: Vec<ModelDay>,
    pub hours: Vec<HourTotal>,
}

/// Hourly model usage for one calendar day at the request's timezone offset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct DayUsageResponse {
    pub day: String,
    pub models: Vec<ModelHour>,
}

/// One top-level session with recorded activity in an `/api/activity`
/// window: its row as `/api/sessions` serves it, and its tree's turns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ActivitySession {
    pub session: SessionRow,
    /// The session tree's turns touching the window, oldest first.
    pub turns: Vec<TurnSpan>,
    /// True while the session's rows are behind the cold admission barrier:
    /// its turns are not public yet, so `turns` is empty without meaning
    /// "no turns".
    pub turns_withheld: bool,
}

/// `GET /api/activity`: which top-level sessions were active in a window and
/// when, newest recorded activity first. `truncated` says sessions beyond
/// the limit were left out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ActivityResponse {
    pub since_ms: Ms,
    pub until_ms: Ms,
    /// The threshold a silence inside a turn passed to be reported as a gap.
    pub gap_ms: Ms,
    pub sessions: Vec<ActivitySession>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum ErrorCode {
    IncompatibleProtocol,
    NotFound,
    BadRequest,
    /// The requested derived surface is unavailable until canonical publish.
    NotReady,
    /// The pagination watermark no longer matches: refetch from the head.
    CursorExpired,
    IndexChanged,
    RevisionConflict,
    IdempotencyConflict,
    InvalidTransition,
    PublicationInProgress,
    ControlCapacity,
    ShuttingDown,
    /// A different file already stands where an export would place its page,
    /// or where its directory belongs; nothing was written (RO-32, protocol 30).
    ExportConflict,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub details: Option<IngestionConflict>,
}

/// Server→client WebSocket frames. The subscribe protocol is the hub's:
/// `Hello` advertises the target position; only an applied snapshot or complete
/// replay (`CaughtUp`) acknowledges it. Mutations continue from there (at-least-once; clients key by
/// `timeline_id`), and `Resync` announces a barrier — the server re-stamps
/// and sends a fresh snapshot immediately after.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum ServerFrame {
    Hello {
        protocol_version: u32,
        stamp: Option<Stamp>,
    },
    /// Recent window of one session's timeline, oldest-first; older history
    /// pages through the REST timeline endpoint.
    TimelineSnapshot {
        stamp: Stamp,
        entries: Vec<TimelineEntry>,
        timeline_meta: TimelineMeta,
        cursor: Option<String>,
        watermark: String,
    },
    /// Commits the resume position only after the entire replay was applied.
    /// Also completes a reconnect with an empty replay.
    CaughtUp {
        stamp: Stamp,
    },
    /// Complete shared conversation; private work stays behind exact lazy reads.
    CollaborationSnapshot {
        entries: Vec<TimelineEntry>,
        response_runtimes: Vec<ResponseRuntime>,
    },
    ResponseRuntime {
        observation: ResponseRuntime,
    },
    /// A coalesced replacement of the session work index after a relevant
    /// committed mutation. Bodies remain behind their lazy read references.
    TimelineMetaSnapshot {
        stamp: Option<Stamp>,
        timeline_meta: TimelineMeta,
    },
    /// The full metadata surface, served from the resident mirror.
    MetaSnapshot {
        runtimes: Vec<RuntimeRow>,
        projects: Vec<ProjectRow>,
        sessions: Vec<SessionRow>,
        /// The artifact library revision the mirror last read (RO-35), so a
        /// subscriber that connects late or is resynced (an overflowed queue
        /// drops its events, `artifacts_changed` among them) learns where the
        /// library stands. Null before the mirror's first read; daemons
        /// before protocol 30 omit it.
        #[cfg_attr(feature = "ts", ts(optional = nullable, type = "number | null"))]
        artifacts_revision: Option<u64>,
    },
    /// Live mutations carry a stamp on session streams. Replayed mutations
    /// carry None and commit together at CaughtUp; collaboration/meta are unstamped.
    Mutation {
        stamp: Option<Stamp>,
        mutation: Mutation,
    },
    /// Barrier: discard buffered state; a fresh snapshot follows.
    Resync,
    Error {
        error: ApiError,
    },
    /// The turns view's window (`/ws/sessions/{id}?view=turns`): the session's
    /// newest turns, oldest first, read as [`TurnPage`] is. A changed
    /// watermark arrives as one, and one follows every resync.
    TurnsSnapshot {
        stamp: Stamp,
        session_id: String,
        turns: Vec<ConversationTurn>,
        watermark: String,
        more_before: bool,
        withheld: bool,
    },
    /// One turn read again after a committed change: it replaces the held turn
    /// of the same `key`, and a key newer than every held turn is appended. A
    /// resume replays with a null stamp, then `CaughtUp`.
    TurnChanged {
        stamp: Option<Stamp>,
        turn: Box<ConversationTurn>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_round_trip_and_reject_foreign_text() {
        let cursor = TimelineCursor {
            session_id: "s1".into(),
            before: 42,
            watermark: "2.3.7".into(),
        };
        assert_eq!(TimelineCursor::decode(&cursor.encode()), Some(cursor));
        assert_eq!(TimelineCursor::decode("not json"), None);
        assert_eq!(TimelineCursor::decode("{\"v\":9}"), None);
    }

    #[test]
    fn readiness_serializes_in_spec_vocabulary() {
        assert_eq!(
            serde_json::to_string(&SearchReadiness::CatchingUp).unwrap(),
            "\"catching-up\""
        );
        assert_eq!(
            serde_json::to_string(&SearchReadiness::Ready).unwrap(),
            "\"ready\""
        );
    }

    #[test]
    fn server_frames_tag_by_frame_kind() {
        let frame = ServerFrame::Hello {
            protocol_version: PROTOCOL_VERSION,
            stamp: Some(Stamp { epoch: 7, seq: 3 }),
        };
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&frame).unwrap()).unwrap();
        assert_eq!(json["frame"], "hello");
        assert_eq!(json["stamp"]["epoch"], 7);

        let resync = serde_json::to_string(&ServerFrame::Resync).unwrap();
        assert_eq!(resync, "{\"frame\":\"resync\"}");
    }
}
