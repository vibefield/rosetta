//! The one trait every agent implements — all agent knowledge stops at this
//! boundary (docs/ingest-engine.html, "The two contracts").
//!
//! `skim` is deliberately typed bytes-in/ops-out: the meta-phase promise ("no
//! transcript body is ever fully read before first paint") is enforced by the
//! signature — the adapter never sees a file handle, only the bounded head
//! and tail the pipeline chose to read.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};

use rosetta_core::fold::CumulativeUsage;
use rosetta_core::rows::{Ms, SessionDelegation, SessionRole, TitleKind};
use rosetta_core::{EvidenceOrder, IngestOp, SourceIdentity};

use crate::GroundTruthDoc;

pub use rosetta_capture::input::{InputCandidate, InputEncoding, InputSource};

/// Physical representations of one logical transcript. Paths are relative
/// to the runtime root; the stable key survives compression and relocation.
#[derive(Debug, Clone)]
pub struct TranscriptLocation {
    pub logical_path: String,
    pub source: InputSource,
}

/// A stream parser the generic pipeline knows how to frame. Layout inventory
/// is intentionally broader than this list: an adapter must opt a stream into
/// normalization instead of every matching file being treated as a transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamDriver {
    JsonLines,
    /// A rewrite-in-place JSON, Markdown, TOML, or text document. The
    /// pipeline reads one stable whole-file snapshot, asks the adapter which
    /// native sessions it contains, and gives each session a virtual source
    /// with ordinary generation/replay semantics. This is the metadata and
    /// artifact counterpart to `SqliteSnapshot`; it must never be used for an
    /// append-only transcript.
    DocumentSnapshot,
    /// Rewrite-in-place SQLite databases (opencode, hermes). The pipeline
    /// snapshots the db, runs the adapter's DECLARED queries, and feeds each
    /// result row through `ingest_line` as a `{"query": name, "row": {...}}`
    /// JSON record — adapters never see a database handle.
    SqliteSnapshot,
}

/// The unit in which a fresh cold build makes an adapter's imported sessions
/// readable before the whole runtime is published.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColdAdmission {
    /// The whole runtime at once, after its last source: the path-order walk
    /// and runtime-granular admission every adapter had before R1.
    #[default]
    Runtime,
    /// Each root tree as soon as its last source closes. A root tree is one
    /// connected component of the runtime's bounded metadata links: a
    /// session's parent, its root when that differs from itself, and the
    /// parent of a ledger-only internal source.
    ///
    /// Declaring this is a promise about the adapter's normalization (R1
    /// invariant I7): every op a source emits names only sessions of that
    /// source's own tree, and a source shared by several trees (a physical
    /// snapshot database read as virtual members) emits no ops at all. A tree
    /// can then be complete, and safe to show, while sources of other trees
    /// are still being read.
    RootTree,
}

/// Declarative extraction plan for a [`StreamDriver::SqliteSnapshot`] stream.
/// All SQL is executed by the capture layer against a stable private copy.
#[derive(Debug, Clone)]
pub struct SnapshotPlan {
    /// One result row per native session. Recognized columns:
    /// `native_session_id` (required), `title`, `cwd`, `agent_version`,
    /// `started_at`, `updated_at` (ms epochs), `parent_native_session_id`,
    /// `root_native_session_id`, `role` (`main` | `subagent` | `team`),
    /// `project_root`, `project_git_repo`, and
    /// `project_owner_native_session_id`. The owner alias takes precedence
    /// over a root when both are present.
    /// Order stably.
    pub sessions_sql: String,
    /// Per-session record queries; `?1` binds the native session id, and
    /// every result row becomes one record. Order stably — record order is
    /// presentation order.
    pub record_queries: Vec<SnapshotQuery>,
}

#[derive(Debug, Clone)]
pub struct SnapshotQuery {
    /// Lands as the record's `query` field so `ingest_line` can dispatch.
    pub name: String,
    pub sql: String,
}

/// Statements over a shared [`StreamDriver::SqliteSnapshot`] database that
/// read only the native sessions a pass chose, in place.
///
/// SQL contract: `?1` binds text, a JSON array of native session ids (for
/// example `["0b6c…","9f1e…"]`). No statement selects a column of a session
/// outside `?1`, except an ancestor's id and parent (to walk up to a root),
/// every session's id and parent (a `children_sql` where no index serves the
/// parent column), and every session's id and working folder
/// (`folders_sql`). The plan's per-session record queries keep binding one
/// native id, as [`SnapshotPlan::record_queries`] do.
#[derive(Debug, Clone, Default)]
pub struct BoundPlan {
    /// Rows in [`SnapshotPlan::sessions_sql`]'s aliases and order, only for
    /// the ids in `?1` that exist.
    pub sessions_sql: String,
    /// One column, `native_session_id`: the direct children of the ids in
    /// `?1`. `None`: the database records no children to follow.
    pub children_sql: Option<String>,
    /// Exactly `native_session_id` and `cwd`, one row per session, no other
    /// column. `None`: the database has no working-folder column.
    pub folders_sql: Option<String>,
}

/// A path's place in one session's tree, read from its name alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedPath {
    /// Native id of the ROOT session whose tree holds this path.
    pub owner: String,
    /// The native id this path's own skim must report, when the name says
    /// it. A child's path under its root has `session != owner`, which also
    /// says that `session`'s tree root is `owner`.
    pub session: Option<String>,
    /// The name proves nothing alone: keep the path only once a database
    /// confirmed `owner`.
    pub confirm: bool,
}

/// How an agent can find the sessions that worked under a folder without
/// opening any other session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProjectTakeIn {
    /// It cannot: a take-in by project applies only where the whole root is
    /// read anyway, and the session's recorded working folder decides.
    #[default]
    None,
    /// The root's names say it: [`AgentAdapter::folder_index_paths`] and
    /// [`AgentAdapter::folder_of_path`].
    Names,
    /// A database column says it: [`BoundPlan::folders_sql`].
    Columns,
}

/// Small index files read whole, by path relative to the runtime root, for
/// [`AgentAdapter::folder_of_path`].
pub type FolderIndex = BTreeMap<String, Vec<u8>>;

/// What the pipeline knows about a source file without reading its body.
#[derive(Debug, Clone)]
pub struct FileStat {
    /// Path relative to the runtime's data root — matches layout globs.
    pub relative_path: String,
    pub size: u64,
    pub modified_ms: Ms,
}

/// Meta-phase output: ops derived from stat + bounded head/tail reads only.
///
/// Everything here is NATIVE fact — ids the agent minted, paths the agent
/// recorded. The pipeline owns rosetta id derivation and row construction;
/// an adapter never sees a runtime id at skim time, so it could not mint a
/// rosetta id if it tried.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProjectHint {
    /// This session belongs to the local checkout group rooted at `root`.
    /// Ordinary clones report their own root; linked worktrees report the
    /// original/source checkout root. A remote is display metadata only.
    Root {
        root: String,
        git_repo: Option<String>,
    },
    /// This session belongs to the same project as another native session.
    /// The pipeline resolves the native id after every bounded metadata source
    /// has contributed, so adapters never mint canonical ids.
    SameAsSession { native_session_id: String },
}

#[derive(Debug, Default)]
pub struct SkimResult {
    /// An identified internal session whose source must still be captured,
    /// but which contributes no canonical session, messages, assets or search.
    pub ledger_only: bool,
    pub ops: Vec<IngestOp>,
    /// The session this file belongs to, when the adapter can tell — lets the
    /// pipeline key its cursors and ctx before the stream phase.
    pub session_id: Option<String>,
    /// Native parent session id for a child stream (for example a Claude Code
    /// subagent transcript). The pipeline derives both canonical ids together.
    pub parent_session_id: Option<String>,
    /// Exact invocation/team facts from a native child sidecar.
    pub delegation: Option<SessionDelegation>,
    /// Native root session id when it differs from the immediate parent.
    pub root_session_id: Option<String>,
    /// Another root holds a session under this native id too: a fork goes on
    /// with its origin's subagent. This one is its root's own part of it.
    pub own_part: bool,
    pub role: Option<rosetta_core::rows::SessionRole>,
    /// One primary working directory proven by bounded native metadata. The
    /// pipeline normalizes it and settles project ownership before streaming.
    pub cwd: Option<String>,
    /// Optional native project ownership stronger than cwd alone. This is
    /// transient meta-ingest evidence; only the settled ProjectRow and
    /// SessionMeta enter the raw ledger and canonical projection.
    pub project: Option<ProjectHint>,
    pub agent_version: Option<String>,
    /// Session title/summary when the head or tail happens to carry one.
    pub title: Option<String>,
    /// Native confidence for `title`; absent whenever `title` is absent.
    pub title_kind: Option<TitleKind>,
    pub summary: Option<String>,
    pub started_at: Option<Ms>,
    pub updated_at: Option<Ms>,
}

/// Outcome of ingesting one raw record in the stream phase.
#[derive(Debug)]
pub struct LineOutcome {
    pub ops: Vec<IngestOp>,
    pub status: LineStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineStatus {
    Parsed,
    /// Unknown top-level discriminant — soft, expected across releases.
    UnknownType,
    /// A KNOWN record kind failed to parse — the drift alarm. The adapter
    /// still emits an aggregated `IngestOp::Drift` in `ops`; this status
    /// tells the pipeline to count it against the stream's health.
    HardError {
        code: String,
    },
}

impl LineOutcome {
    pub fn parsed(ops: Vec<IngestOp>) -> Self {
        Self {
            ops,
            status: LineStatus::Parsed,
        }
    }

    /// Convert the lossless normalizer draft into the intentionally bounded
    /// disposable projection. Raw-ledger inspection deliberately calls
    /// `ingest_line` without this step so it can recover the exact command.
    pub fn into_projection(mut self) -> Self {
        IngestOp::compact_command_previews(&mut self.ops);
        self
    }
}

/// Per-file normalization context, created by the pipeline for each source
/// file (or live tail) and threaded through every `ingest_line` call.
pub struct NormalizeCtx {
    pub runtime_id: String,
    pub session_id: String,
    /// The adapter's native identity for this session. Kept in process so a
    /// proven child id in a tool result can be converted to the canonical
    /// session id without persisting a second reconciliation vocabulary.
    pub native_session_id: Option<String>,
    pub agent_version: Option<String>,
    /// Next presentation ordinal to assign; adapters take and increment.
    pub next_ordinal: i64,
    /// Cumulative→delta tracker for agents with running counters (codex).
    pub cumulative: CumulativeUsage,
    /// Provenance: the ingest_cursor rowid + byte offset of the record being
    /// ingested, stamped by the pipeline before each call.
    pub src_cursor: Option<i64>,
    pub src_offset: Option<i64>,
    /// Stable raw-ledger identity used by deterministic typed merges.
    pub source_identity: Option<String>,
    pub source_generation: u64,
    /// Adapter-private state (e.g. pending tool names by id), created by
    /// [`AgentAdapter::init_state`] and downcast by the adapter.
    pub state: Option<Box<dyn Any + Send>>,
}

impl NormalizeCtx {
    pub fn new(runtime_id: impl Into<String>, session_id: impl Into<String>) -> Self {
        Self {
            runtime_id: runtime_id.into(),
            session_id: session_id.into(),
            native_session_id: None,
            agent_version: None,
            next_ordinal: 0,
            cumulative: CumulativeUsage::new(),
            src_cursor: None,
            src_offset: None,
            source_identity: None,
            source_generation: 0,
            state: None,
        }
    }

    pub fn take_ordinal(&mut self) -> i64 {
        let ordinal = self.next_ordinal;
        self.next_ordinal += 1;
        ordinal
    }

    pub fn evidence(&self, mutation_index: u32) -> EvidenceOrder {
        EvidenceOrder {
            source_identity: SourceIdentity(
                self.source_identity
                    .clone()
                    .unwrap_or_else(|| format!("direct:{}/{}", self.runtime_id, self.session_id)),
            ),
            generation: self.source_generation,
            record_offset: self
                .src_offset
                .and_then(|offset| u64::try_from(offset).ok())
                .unwrap_or(0),
            mutation_index,
        }
    }
}

// @atlas contract adapter "Agent adapter interface" {
//   implemented-by $agents
//   used-by crate:rosetta-pipeline, crate:rosettad
// }
/// One implementation per agent. Object-safe: the pipeline holds a registry
/// of `&'static dyn AgentAdapter`.
pub trait AgentAdapter: Send + Sync {
    /// Native position of a range's final record; capture remains format-blind.
    fn transcript_record_index(&self, _record: &[u8]) -> Option<u64> {
        None
    }

    fn transcript_header(
        &self,
        _path: &str,
        _first: &[u8],
    ) -> Result<Option<crate::transcripts::TranscriptHeader>, String> {
        Ok(None)
    }

    /// A promise that snapshot records emit no canonical operations. Such
    /// shared metadata sources can precede independently publishable trees.
    fn snapshot_is_metadata_only(&self, stream: &str) -> bool {
        self.snapshot_plan(stream)
            .is_some_and(|plan| plan.record_queries.is_empty())
    }

    fn transcript_selection(
        &self,
        _stream: &str,
        _row: &serde_json::Value,
    ) -> Option<crate::transcripts::TranscriptSelection> {
        None
    }

    /// Opt in to representation-independent, decoded-byte capture. Native
    /// naming rules stay in the adapter; capture only opens declared paths.
    fn transcript_location(&self, _path: &str) -> Option<TranscriptLocation> {
        None
    }

    /// Agent kind, e.g. "claude-code".
    fn kind(&self) -> &'static str;

    /// The embedded canonical layout (from the agent's L1 groundtruth.json);
    /// discovery probes data roots with it.
    fn layout(&self) -> &GroundTruthDoc;

    /// Explicit admission control for stream normalization. A layout describes
    /// everything an agent persists; only streams with a driver are transcript
    /// inputs. This is deliberately stream-id based because two JSONL files can
    /// have completely different grammars.
    fn stream_driver(&self, stream_id: &str) -> Option<StreamDriver>;

    /// Streams whose files each estimate one session in the content-free
    /// census, including child-session transcripts. Only authoritative
    /// transcripts belong here: metadata, duplicate logs, and auxiliary
    /// journals must not count the same session again. Discovery uses the
    /// layout's already-classified paths; it never skims or opens a database.
    ///
    /// `None` means file counts cannot estimate sessions (for example, a
    /// multi-session database). A supported layout with no matching files
    /// estimates zero. This is not an exact count of admitted sessions:
    /// content-only identity, role, and admission facts are still unknown.
    fn census_session_streams(&self) -> Option<&'static [&'static str]> {
        None
    }

    /// The unit in which a fresh cold build admits this adapter's sessions.
    /// The default keeps the runtime-granular admission. An adapter opts into
    /// [`ColdAdmission::RootTree`] only with evidence that its normalization
    /// keeps the closure promise that variant documents; each adapter is
    /// widened on its own evidence, never as a group.
    fn cold_admission(&self) -> ColdAdmission {
        ColdAdmission::Runtime
    }

    /// Bump whenever normalized output or adapter checkpoint semantics change.
    /// A mismatch expires the cursor and starts a source-generation replay.
    fn normalizer_version(&self) -> u32;

    /// Recorded alternatives for an explicitly presented HTML file. Pure:
    /// adapters name evidence, while capture performs bounded reads and ledgers it.
    fn html_artifact_hints(
        &self,
        _ctx: &NormalizeCtx,
        publication: &rosetta_core::html_artifacts::HtmlArtifactPublication,
        _data_root: &str,
    ) -> crate::html_artifacts::CaptureHints {
        crate::html_artifacts::CaptureHints {
            urls: publication.url.iter().cloned().collect(),
            ..Default::default()
        }
    }

    /// Read a referenced write with the adapter's existing native parser.
    /// Capture has already verified the complete raw record's checksum.
    fn html_artifact_record(&self, _record: &[u8], _path: &str) -> Option<Vec<u8>> {
        None
    }

    /// The extraction plan for a [`StreamDriver::SqliteSnapshot`] stream.
    /// Required (and only consulted) for streams whose driver is
    /// `SqliteSnapshot`.
    fn snapshot_plan(&self, _stream_id: &str) -> Option<SnapshotPlan> {
        None
    }

    /// The extraction plan for a database whose table names are `tables`.
    /// The default ignores the tables and answers
    /// [`AgentAdapter::snapshot_plan`]; an agent whose schema took different
    /// shapes across releases overrides it to pick the plan for the shape on
    /// disk. `None`: no plan of its own for these tables, and the pipeline
    /// reads with the stream's [`AgentAdapter::snapshot_plan`].
    fn snapshot_plan_for_tables(
        &self,
        stream_id: &str,
        _tables: &BTreeSet<String>,
    ) -> Option<SnapshotPlan> {
        self.snapshot_plan(stream_id)
    }

    /// Statements bound to chosen native ids, for a shared database read in
    /// place (see [`BoundPlan`]). `None` (the default): this database cannot
    /// be read for chosen sessions alone, so a pass that opens only chosen
    /// sessions does not open it. A pass over the whole root never asks.
    /// Before it opens a database, such a pass first asks with an EMPTY
    /// table set, and `None` there means the stream is never read bound: an
    /// adapter that picks its statements by the tables on disk answers
    /// `Some` for the empty set too. Only the answer for the database's own
    /// tables is ever run.
    fn bound_plan(&self, _stream_id: &str, _tables: &BTreeSet<String>) -> Option<BoundPlan> {
        None
    }

    /// The one native session a per-session database belongs to, read from
    /// its path. `None` (the default): the database is shared by many
    /// sessions, or the stream keeps no database per session.
    fn database_owner(&self, _stream_id: &str, _relative_path: &str) -> Option<String> {
        None
    }

    /// A path's place in one session's tree, from its name alone (relative to
    /// the runtime root). Pure: no IO. `None` (the default): the name does not
    /// say which session holds the path, so a pass that opens only chosen
    /// sessions never picks it by name. A pass over the whole root never asks.
    fn named_path(&self, _relative_path: &str) -> Option<NamedPath> {
        None
    }

    /// Whether what a pass reads of a `stream_id` source before its records
    /// can say whose a session is: the folder it worked in, or the session it
    /// runs under. `true` (the default) is the answer that is always safe:
    /// where some folders or sessions are left out, the sessions such a
    /// source could speak for wait while it cannot be read. `false` promises
    /// that no skim, document or `sessions_sql` row of the stream ever gives
    /// a folder, a parent or a root.
    fn tells_ownership(&self, _stream_id: &str) -> bool {
        true
    }

    /// A transcript's own source id, from its name alone, for an agent whose
    /// transcript continues an earlier one it names by that id. It lets a pass
    /// that opens only chosen sessions find such a base transcript by name.
    /// `None` (the default): the name carries no such id, and a base that was
    /// not picked is not looked for by name.
    fn transcript_source_id(&self, _relative_path: &str) -> Option<String> {
        None
    }

    /// Where this agent's records say what a session's context window holds.
    /// `None` (the default): they do not.
    fn context_source(&self) -> Option<&'static crate::context::ContextSource> {
        None
    }

    /// Whether, and how, this agent can find the sessions that worked under a
    /// folder without opening other sessions. [`ProjectTakeIn::None`] (the
    /// default): it cannot, so a take-in by project picks nothing by name or
    /// column here, and applies only where the whole root is read anyway.
    fn project_take_in(&self) -> ProjectTakeIn {
        ProjectTakeIn::None
    }

    /// The small non-transcript files, chosen from the root's relative
    /// `names`, that [`AgentAdapter::folder_of_path`] needs to map a session
    /// directory to a working folder. The pipeline reads each whole, at most
    /// 4 MiB. Empty (the default): none is needed, or folders are not named.
    fn folder_index_paths(&self, _names: &[&str]) -> Vec<String> {
        Vec::new()
    }

    /// The working folder a path's session directory stands for, from its
    /// name and the index files read whole. Pure; consulted only when
    /// [`AgentAdapter::project_take_in`] answers [`ProjectTakeIn::Names`].
    /// `None` (the default): the name does not say, and the path is not
    /// picked by project.
    fn folder_of_path(&self, _relative_path: &str, _index: &FolderIndex) -> Option<String> {
        None
    }

    /// Convert one `sessions_sql` result object into native session facts.
    /// The default consumes the standardized aliases documented on
    /// [`SnapshotPlan`]. Adapters whose stable compatibility query is
    /// deliberately `SELECT *` can override this to handle optional columns
    /// without interpolating schema-dependent SQL.
    fn snapshot_session(&self, _stream_id: &str, row: &serde_json::Value) -> SkimResult {
        let text = |key: &str| {
            row.get(key)
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        };
        let title = text("title");
        let project = text("project_owner_native_session_id")
            .map(|native_session_id| ProjectHint::SameAsSession { native_session_id })
            .or_else(|| {
                text("project_root").map(|root| ProjectHint::Root {
                    root,
                    git_repo: text("project_git_repo"),
                })
            });
        SkimResult {
            ledger_only: false,
            ops: Vec::new(),
            session_id: text("native_session_id"),
            parent_session_id: text("parent_native_session_id"),
            delegation: None,
            root_session_id: text("root_native_session_id"),
            own_part: false,
            role: match text("role").as_deref() {
                Some("subagent") => Some(SessionRole::Subagent),
                Some("team") => Some(SessionRole::Team),
                Some("main") => Some(SessionRole::Main),
                _ => None,
            },
            cwd: text("cwd"),
            project,
            agent_version: text("agent_version"),
            title_kind: title.as_ref().map(|_| TitleKind::Explicit),
            title,
            summary: text("summary"),
            started_at: row.get("started_at").and_then(serde_json::Value::as_i64),
            updated_at: row.get("updated_at").and_then(serde_json::Value::as_i64),
        }
    }

    /// Enumerate the native sessions represented by a stable whole-document
    /// snapshot. Most sidecars describe exactly one session, so the default
    /// delegates to `skim` with the complete document as its head. Index files
    /// containing several sessions override this method.
    fn document_sessions(
        &self,
        stream_id: &str,
        stat: &FileStat,
        document: &[u8],
    ) -> Vec<SkimResult> {
        vec![self.skim(stream_id, stat, document, &[])]
    }

    /// Maximum stable document size this adapter is willing to inspect.
    /// The pipeline-wide record limit remains the default; small metadata
    /// formats can lower it without gaining file-system access themselves.
    fn document_size_limit(&self, _stream_id: &str, pipeline_limit: usize) -> usize {
        pipeline_limit
    }

    /// Frame a document snapshot for one enumerated native session. A
    /// one-session sidecar is one record by default. Multi-session indexes can
    /// return only the matching entry, and metadata-only documents may return
    /// no records after their meta facts have been journaled.
    fn document_records(
        &self,
        _stream_id: &str,
        _native_session_id: &str,
        document: &[u8],
    ) -> Vec<Vec<u8>> {
        vec![document.to_vec()]
    }

    /// Adapter-private per-file state for [`NormalizeCtx::state`].
    fn init_state(&self) -> Option<Box<dyn Any + Send>> {
        None
    }

    /// Serialize adapter-private state into the pipeline checkpoint. Stateful
    /// adapters must override both this and [`AgentAdapter::restore_state`].
    fn checkpoint_state(
        &self,
        state: Option<&(dyn Any + Send)>,
    ) -> Result<Option<serde_json::Value>, String> {
        match state {
            None => Ok(None),
            Some(_) => Err(format!(
                "{} has adapter state but no checkpoint serializer",
                self.kind()
            )),
        }
    }

    /// Restore adapter-private state. An invalid payload is an expired cursor,
    /// never permission to continue with a freshly initialized state halfway
    /// through a file.
    fn restore_state(
        &self,
        checkpoint: Option<&serde_json::Value>,
    ) -> Result<Option<Box<dyn Any + Send>>, String> {
        match checkpoint {
            None => Ok(self.init_state()),
            Some(_) => Err(format!(
                "{} has a checkpoint payload but no state deserializer",
                self.kind()
            )),
        }
    }

    /// Meta phase: bounded bytes in, session/project meta ops out.
    fn skim(&self, stream_id: &str, stat: &FileStat, head: &[u8], tail: &[u8]) -> SkimResult;

    /// Whether the ordinary head/tail skim is missing an optional fact worth
    /// looking for in a bounded run of complete records immediately after the
    /// head window. The pipeline owns all extra IO and its limits; adapters
    /// only opt in after inspecting their already-bounded [`SkimResult`].
    fn wants_skim_fallback(&self, _stream_id: &str, _skim: &SkimResult) -> bool {
        false
    }

    /// Fold one complete record from the bounded fallback scan into `skim`.
    /// Return `true` when the best possible answer has been found and the
    /// pipeline may stop before exhausting its byte/record budget.
    fn absorb_skim_fallback_record(
        &self,
        _stream_id: &str,
        _record: &[u8],
        _skim: &mut SkimResult,
    ) -> bool {
        true
    }

    // @atlas step live.parse
    /// Stream phase: one raw record in, canonical ops out. Combines the pure
    /// parse and normalize stages; each adapter keeps its `parse_line` public
    /// so the stages stay independently testable and benchable.
    fn ingest_line(&self, ctx: &mut NormalizeCtx, stream_id: &str, line: &[u8]) -> LineOutcome;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An adapter with only what the trait requires, plus one snapshot plan,
    /// so every default is exercised as it ships.
    struct Bare {
        layout: GroundTruthDoc,
    }

    impl Bare {
        fn new() -> Self {
            Self {
                layout: GroundTruthDoc::parse(
                    r#"{"agent":"bare","data_root":"~/.bare","streams":[]}"#,
                )
                .unwrap(),
            }
        }
    }

    impl AgentAdapter for Bare {
        fn kind(&self) -> &'static str {
            "bare"
        }

        fn layout(&self) -> &GroundTruthDoc {
            &self.layout
        }

        fn stream_driver(&self, stream_id: &str) -> Option<StreamDriver> {
            (stream_id == "db").then_some(StreamDriver::SqliteSnapshot)
        }

        fn normalizer_version(&self) -> u32 {
            1
        }

        fn snapshot_plan(&self, stream_id: &str) -> Option<SnapshotPlan> {
            (stream_id == "db").then(|| SnapshotPlan {
                sessions_sql: "SELECT id AS native_session_id FROM sessions ORDER BY id".into(),
                record_queries: vec![SnapshotQuery {
                    name: "messages".into(),
                    sql: "SELECT * FROM messages WHERE session_id = ?1 ORDER BY id".into(),
                }],
            })
        }

        fn skim(&self, _: &str, _: &FileStat, _: &[u8], _: &[u8]) -> SkimResult {
            SkimResult::default()
        }

        fn ingest_line(&self, _: &mut NormalizeCtx, _: &str, _: &[u8]) -> LineOutcome {
            LineOutcome::parsed(Vec::new())
        }
    }

    fn tables(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn every_selection_default_answers_none_or_empty() {
        let bare = Bare::new();
        // Through the trait object, as the pipeline's registry holds adapters.
        let adapter: &dyn AgentAdapter = &bare;
        let all = tables(&["messages", "sessions"]);
        assert_eq!(adapter.named_path("sessions/abc/abc.jsonl"), None);
        assert_eq!(adapter.named_path(""), None);
        assert_eq!(adapter.transcript_source_id("sessions/abc/abc.jsonl"), None);
        assert_eq!(adapter.project_take_in(), ProjectTakeIn::None);
        assert!(
            adapter
                .folder_index_paths(&["index.json", "sessions/abc/abc.jsonl"])
                .is_empty()
        );
        assert!(adapter.folder_index_paths(&[]).is_empty());
        let index = FolderIndex::from([("index.json".to_owned(), b"{}".to_vec())]);
        assert_eq!(
            adapter.folder_of_path("sessions/abc/abc.jsonl", &index),
            None
        );
        assert_eq!(
            adapter.folder_of_path("sessions/abc/abc.jsonl", &FolderIndex::new()),
            None
        );
        assert!(adapter.bound_plan("db", &all).is_none());
        assert!(adapter.bound_plan("other", &BTreeSet::new()).is_none());
        assert_eq!(adapter.database_owner("db", "conversations/abc.db"), None);
    }

    #[test]
    fn the_new_types_default_to_nothing() {
        assert_eq!(ProjectTakeIn::default(), ProjectTakeIn::None);
        let plan = BoundPlan::default();
        assert!(plan.sessions_sql.is_empty());
        assert!(plan.children_sql.is_none());
        assert!(plan.folders_sql.is_none());
        let named = NamedPath {
            owner: "abc".into(),
            session: Some("def".into()),
            confirm: false,
        };
        assert_ne!(
            named,
            NamedPath {
                session: None,
                ..named.clone()
            }
        );
    }

    #[test]
    fn a_plan_for_tables_delegates_to_the_stream_plan() {
        let bare = Bare::new();
        let adapter: &dyn AgentAdapter = &bare;
        let direct = adapter.snapshot_plan("db").expect("the stream's plan");
        for names in [
            &[][..],
            &["sessions"][..],
            &["messages", "sessions"][..],
            &["x"][..],
        ] {
            let plan = adapter
                .snapshot_plan_for_tables("db", &tables(names))
                .expect("the default answers the stream's plan whatever the tables");
            assert_eq!(plan.sessions_sql, direct.sessions_sql, "{names:?}");
            let queries = |plan: &SnapshotPlan| {
                plan.record_queries
                    .iter()
                    .map(|query| (query.name.clone(), query.sql.clone()))
                    .collect::<Vec<_>>()
            };
            assert_eq!(queries(&plan), queries(&direct), "{names:?}");
            assert!(
                adapter
                    .snapshot_plan_for_tables("other", &tables(names))
                    .is_none(),
                "{names:?}"
            );
        }
        // The metadata-only promise still reads the plain plan.
        assert!(!adapter.snapshot_is_metadata_only("db"));
    }
}
