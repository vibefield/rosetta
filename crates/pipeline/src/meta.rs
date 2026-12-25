//! Phase 2 — meta ingest. Bounded head/tail skims only: project and session
//! lists must render before any transcript body is fully read. Output is one
//! batch of Runtime + Project + SessionMeta upserts, plus the file→session
//! map the stream phase keys its cursors by.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

use rosetta_adapter_support::{
    AgentAdapter, FileDiscipline, FileFormat, ProjectHint, SkimResult, StreamDriver, StreamSpec,
};
use rosetta_core::rows::{
    ProjectRow, RuntimeRow, SessionRole, SessionRow, SessionTitleRow, StreamState, TitleKind,
};
use rosetta_core::{IngestOp, Ms, ids};
use rosetta_store::{ApplyStats, Batch, Store};

use crate::instrument::{Instrument, Metric};
use crate::{
    EffectiveSelection, IngestOptions, PipelineError, SelectionFor, TakeIn, UnreadableFile,
};

mod bound_db;
mod exclusions;
use exclusions::CwdAdmission;
mod inventory;
mod pick;
mod recheck;
mod transcripts;
mod unread;
mod verify;
pub use recheck::{AdmissionCheck, AdmissionSources};

/// One source file the stream phase will tail, with the ids minted here.
#[derive(Debug, Clone)]
pub struct SessionFile {
    /// RAM-only decoded source plan. Raw records remain self-contained in the ledger.
    pub input: Option<rosetta_capture::input::InputSource>,
    /// Capture and checkpoint this source without admitting a public session.
    pub ledger_only: bool,
    pub relative_path: String,
    pub stream_id: String,
    pub file_format: FileFormat,
    pub discipline: FileDiscipline,
    pub driver: StreamDriver,
    pub session_id: String,
    pub native_session_id: String,
    pub size: u64,
    pub modified_ms: i64,
    pub agent_version: Option<String>,
    /// Meta confirmed that the physical snapshot source no longer exists.
    /// Only these virtual tombstones may turn a Missing read into an empty
    /// authoritative generation; a racing ordinary read remains incomplete.
    pub source_missing: bool,
    /// RAM only. A ledger-only source's parent (else root): the one family
    /// link no row carries (a Codex guardian's usage lands on it).
    pub tree_parent: Option<String>,
    /// RAM only. A transcript's length at the skim's own fstat, the cut a
    /// root-tree build reads it up to; `skim::Cut` says what has none.
    pub cut_len: Option<u64>,
    /// RAM only. The mtime (epoch ms) at that fstat, which root trees rank
    /// by; `modified_ms` is the older census's. An encoded or composed input
    /// can have this stamp without a cheaply known decoded `cut_len`.
    pub cut_modified_ms: Option<i64>,
}

impl SessionFile {
    pub(crate) fn projected_session_id(&self) -> Option<String> {
        (!self.ledger_only).then(|| self.session_id.clone())
    }

    /// The bytes a root-tree cold build reads of this source: its metadata
    /// cut where it has one, else its census size.
    pub fn read_len(&self) -> u64 {
        self.cut_len.unwrap_or(self.size)
    }
}

#[derive(Debug, Default)]
pub struct MetaReport {
    pub files_matched: usize,
    /// Layout-owned files that have no normalization driver yet. They remain
    /// inventory, never accidental transcript input.
    pub files_inventory_only: usize,
    pub files_skimmed: usize,
    /// Matched streamable files whose session could not be identified even
    /// after the bounded first-record retry. They are reported and withheld
    /// from streaming until movement re-admits them; a finite ingest treats
    /// any such file as an incomplete ingest.
    pub files_unidentified: usize,
    /// Unidentified transcripts whose first record no delimiter ends yet:
    /// their writer is still writing it, so they are not yet sessions.
    /// Withheld like [`MetaReport::files_unidentified`], never counted there.
    pub files_unfinished: usize,
    pub files_vanished: usize,
    /// Files that are there and could not be read, each for a reason of its
    /// own (no permission, a bad sector). Withheld until they can be read;
    /// what the store already holds of them stays.
    pub files_unreadable: usize,
    /// Those files, by name and with the system's error.
    pub unreadable: Vec<UnreadableFile>,
    pub walk_truncated: bool,
    pub sessions: usize,
    pub projects: usize,
    /// Sessions withheld by folder policy, including dependent children.
    /// Recovery uses these identities to retire interrupted source captures.
    pub excluded_sessions: BTreeSet<String>,
    /// How many of those with a source in this pass wait only for a file that
    /// could not be read and may say whose they are. They come in once it is
    /// read, unless it says that they are left out.
    pub sessions_in_doubt: usize,
    /// Those of [`MetaReport::excluded_sessions`] that no policy leaves out
    /// as far as this pass could read: they wait for such a file alone.
    pub waiting_sessions: BTreeSet<String>,
    /// RAM-only source/ancestor index, including withheld sources. Live and
    /// disk-cold policy checks must still consult a retired sibling's cwd.
    pub admission_sources: AdmissionSources,
    pub stats: ApplyStats,
    /// Files a pass picked by name whose content named another session, or
    /// a working folder outside the projects they were picked for. Nothing
    /// of such a file is kept.
    ///
    /// - A transcript whose name gives a session and whose content names
    ///   another is refused alone, before anything of it is merged. It
    ///   leaves no row and no source: no store cursor takes it up again, no
    ///   other source takes its location, and it is no base of another
    ///   transcript. The session its content named is judged by its own
    ///   sources, and is withheld (and reported in
    ///   [`MetaReport::excluded_sessions`]) only when the pass verified no
    ///   source of its own.
    /// - Any other mismatch withholds the session the content named, with
    ///   every source of it, in that pass: a name that gives only its tree
    ///   (a member of a document among them) whose content is of another
    ///   tree, and a file picked by its folder alone whose content reports
    ///   a working folder outside the taken-in projects.
    /// - A withheld session loses nothing the store already holds. It is
    ///   read no further in that pass, an interrupted capture of it is
    ///   retired, and it comes back at the first pass in which the mismatch
    ///   is gone.
    pub files_mismatched: usize,
    /// Native ids the runtime's source takes in by session for which the
    /// pass picked no path, and which no database confirmed.
    pub sessions_not_found: usize,
    /// The source takes in by project, and this pass could not tell a
    /// folder's sessions by name: nothing was picked by project.
    pub project_clause_skipped: bool,
    /// Every ROOT session the pass kept under a selection, native id to
    /// session id: the root of each session it kept. Empty in a pass with
    /// no selection.
    pub selected: BTreeMap<String, String>,
}

impl MetaReport {
    fn note_unreadable(&mut self, file: UnreadableFile, instrument: &Instrument) {
        self.files_unreadable += 1;
        instrument.add(Metric::FilesUnreadable, 1);
        self.unreadable.push(file);
    }

    /// What a read of the source at `relative_path` gave, or `None` for one
    /// that could not be read, which is counted here and not a failure.
    fn tolerate_unreadable<T>(
        &mut self,
        relative_path: &str,
        read: Result<T, PipelineError>,
        instrument: &Instrument,
    ) -> Result<Option<T>, PipelineError> {
        match read {
            Ok(value) => Ok(Some(value)),
            Err(PipelineError::Capture(error)) => match UnreadableFile::of(relative_path, &error) {
                Some(unreadable) => {
                    self.note_unreadable(unreadable, instrument);
                    Ok(None)
                }
                None => Err(error.into()),
            },
            Err(error) => Err(error),
        }
    }

    /// What a pass under a selection or a folder policy has to say of
    /// `name`'s runtime, one sentence each, for whoever prints the runtime's
    /// lines. Empty when every picked file matched its name, no project
    /// clause was skipped and no session waits for a file.
    pub fn selection_notes(&self, name: &str) -> Vec<String> {
        let mut notes = Vec::new();
        if self.files_mismatched > 0 {
            notes.push(format!(
                "{name}: {} files picked by name did not match their content; not read",
                self.files_mismatched
            ));
        }
        if self.project_clause_skipped {
            notes.push(format!(
                "{name}: folders are not named by this agent; a take-in by project applies \
                 only while its whole folder is read; sessions only"
            ));
        }
        if self.sessions_in_doubt > 0 {
            notes.push(format!(
                "{name}: {} sessions wait: a file that cannot be read may say whose they are, \
                 and some folders or sessions are left out",
                self.sessions_in_doubt
            ));
        }
        notes
    }

    /// The sentence for a runtime that has no selection, and so reads
    /// nothing ([`crate::SelectionFor::Nothing`]).
    pub fn no_selection_note(name: &str) -> String {
        format!("{name}: no selection for this runtime; nothing read")
    }

    /// Whether the inventory that made this report read a source at
    /// `relative_path`, or would read one that appeared there. Nothing is
    /// opened to answer.
    ///
    /// `relative_path` is the path a source is rostered by, exactly as the
    /// caller holds it ([`SessionFile::relative_path`]), a member's
    /// `<file>#<native id>` included. The caller never maps a member to its
    /// file: the door does, at the first `#`.
    ///
    /// - A pass with no selection, or one that read its whole root: every
    ///   path.
    /// - A pass that opened only chosen sessions: a path its names admit,
    ///   unless the pass refused the source there for what it held. A member
    ///   is considered only when the names admit its file, when, for a
    ///   database the pick keeps, that database opened the member's session
    ///   for the pick, and when the pass did not refuse that member, by its own
    ///   key, nor the file that holds it, by the file's own path. A member of
    ///   a document goes with its document. So every path
    ///   the pass rostered is considered by its own key, save the one limit
    ///   below.
    /// - A runtime with no selection: no path.
    /// - A report no inventory made: no path.
    ///
    /// The door has no stream for the path, so it tells a member by the `#`
    /// alone: a transcript whose own path holds a `#` is answered as a member
    /// of the file before it.
    ///
    /// The answer travels with [`MetaReport::admission_sources`]: once they
    /// are taken from the report, it answers as a report no inventory made.
    pub fn considered(&self, adapter: &dyn AgentAdapter, relative_path: &str) -> bool {
        self.admission_sources.considered(adapter, relative_path)
    }
}

/// How one pass reads its runtime: [`IngestOptions::selection`]'s answer,
/// with what a pass that opens only chosen sessions may open.
pub(crate) enum Pass {
    /// No selection applies: the pass every runtime had before selections.
    Plain,
    /// Read every source, then keep what the selection selects.
    Whole(Arc<EffectiveSelection>),
    /// Pick by name, read only what was picked, then keep what the
    /// selection selects.
    Selected(Arc<EffectiveSelection>, TakeIn),
    /// Open nothing.
    Nothing,
}

impl Pass {
    pub(crate) fn of(opts: &IngestOptions, runtime_id: &str) -> Self {
        match opts.selection(runtime_id) {
            SelectionFor::Plain => Self::Plain,
            SelectionFor::Whole(selection) => Self::Whole(selection),
            // A selection that opens only chosen sessions names what it may
            // open. One that does not opens nothing.
            SelectionFor::Selected(selection) => match selection.take_in() {
                Some(take_in) => Self::Selected(selection, take_in),
                None => Self::Nothing,
            },
            SelectionFor::Nothing => Self::Nothing,
        }
    }

    /// The selection the pass keeps by, when one applies.
    pub(crate) fn selection(&self) -> Option<&Arc<EffectiveSelection>> {
        match self {
            Self::Whole(selection) | Self::Selected(selection, _) => Some(selection),
            Self::Plain | Self::Nothing => None,
        }
    }
}

#[derive(Debug, Default)]
struct MetaOutput {
    selections: BTreeMap<String, rosetta_adapter_support::transcripts::TranscriptSelection>,
    projects: Vec<ProjectRow>,
    /// First-merge order. Grows only through [`MetaOutput::merge_session`],
    /// which keeps `session_positions` in step.
    sessions: Vec<SessionRow>,
    session_positions: HashMap<String, usize>,
    /// When the transcript begins that said whose a subagent is.
    said_by_transcript: BTreeMap<String, Ms>,
    project_hints: BTreeMap<String, BTreeSet<ProjectHint>>,
    files: Vec<SessionFile>,
    /// Keep skim ops attached to their source session until policy settles.
    ops: Vec<(Option<String>, IngestOp)>,
    admission: CwdAdmission,
    /// The native ids a pass that opens only chosen sessions picked, set
    /// before any source is read. `None` in every other pass.
    take_in: Option<BTreeSet<String>>,
    /// The selection the pass keeps by. `None`: no selection applies.
    selection: Option<Arc<EffectiveSelection>>,
    /// Each identified source as its content named it, noted only under a
    /// selection: what was picked by name is checked against these.
    skims: Vec<verify::SkimNote>,
    /// The session each picked transcript's name gives, keyed as its source
    /// is rostered. Empty in a pass that picks nothing by name.
    named_sessions: BTreeMap<String, String>,
    /// Transcripts whose content named another session than their name
    /// gives: the path each is rostered by, and the session id its content
    /// named. Refused before anything of them was kept.
    refused: Vec<(String, String)>,
}

pub fn meta_ingest(
    adapter: &dyn AgentAdapter,
    runtime: &RuntimeRow,
    root: &Path,
    store: &mut Store,
    opts: &IngestOptions,
    instrument: &Instrument,
) -> Result<(MetaReport, Vec<SessionFile>), PipelineError> {
    meta_ingest_into(adapter, runtime, root, store, opts, instrument, None)
}

/// [`meta_ingest`] with a raw ledger attached: the meta ops batch is
/// journaled (and durably flushed) before it is applied, so a rebuild after
/// the agent GC'd its files still has the runtime, project, and session
/// facts that only bounded skims ever saw.
#[allow(clippy::too_many_arguments)]
pub fn meta_ingest_into(
    adapter: &dyn AgentAdapter,
    runtime: &RuntimeRow,
    root: &Path,
    store: &mut Store,
    opts: &IngestOptions,
    instrument: &Instrument,
    ledger: Option<&mut rosetta_capture::Ledger>,
) -> Result<(MetaReport, Vec<SessionFile>), PipelineError> {
    opts.check_cancelled()?;
    let layout = adapter.layout();
    let walk = instrument.time(Metric::WalkNanos, || {
        rosetta_capture::walk_classified(
            root,
            opts.max_files,
            |dir| layout.may_claim_below(dir, |_| true),
            |path| layout.matching_stream_index(path),
        )
    })?;

    meta_ingest_inventory_into(
        adapter,
        runtime,
        root,
        store,
        &walk.files,
        walk.truncated,
        opts,
        instrument,
        ledger,
    )
}

/// Metadata admission over the exact roster already returned by discovery.
/// The roster is immutable evidence from the same finite command; individual
/// reads still handle files vanishing or changing after that census. Each
/// file's stream comes from the class its discovery walk carried.
///
/// Sources are read on a bounded pool (see `skim`); everything that merges
/// their facts — sessions, projects, counters, databases — runs in inventory
/// order, so the batch and its ledger frame match a serial skim exactly.
///
/// What is read is the runtime's selection ([`IngestOptions::selection`]).
/// With none, every claimed file, as always. A source that takes in by
/// session or by project has its files picked by name first (see `pick`),
/// and nothing else under the root is opened. A runtime with no selection
/// opens nothing, and yields what an empty inventory yields.
///
/// Under a selection the pass keeps only what its source selects, judged on
/// each session's root (see `verify`); a file picked by name is first held
/// to that name. Whatever is withheld leaves the pass before anything is
/// journaled, is reported in [`MetaReport::excluded_sessions`], is never
/// counted as discovered, and has its interrupted capture retired.
///
/// A stop (`IngestOptions::cancel`) ends the pass between two sources with
/// [`PipelineError::Cancelled`], before anything is journaled or applied: a
/// daemon taking an inventory, at a warm start or a live admission, stops
/// without first reading the rest of the runtime.
///
/// The whole batch is journaled; a live projection is then sent only the
/// upserts that change one of its rows (`Store::retain_changing_metadata`).
#[allow(clippy::too_many_arguments)]
pub fn meta_ingest_inventory_into(
    adapter: &dyn AgentAdapter,
    runtime: &RuntimeRow,
    root: &Path,
    store: &mut Store,
    inventory: &[rosetta_capture::ScannedFile],
    walk_truncated: bool,
    opts: &IngestOptions,
    instrument: &Instrument,
    ledger: Option<&mut rosetta_capture::Ledger>,
) -> Result<(MetaReport, Vec<SessionFile>), PipelineError> {
    let (mut report, files, mut ops) = plan_inventory(
        adapter,
        runtime,
        root,
        store,
        inventory,
        walk_truncated,
        opts,
        instrument,
        crate::skim::skim_threads(),
    )?;
    opts.check_cancelled()?;
    if let Some(ledger) = ledger {
        let mut semantic_ops = ops.clone();
        for op in &mut semantic_ops {
            match op {
                // Discovery wall time is intentionally insert-only in the
                // projection and must not turn an otherwise identical bounded
                // skim into a new durable metadata generation every boot.
                IngestOp::Runtime(runtime) => runtime.discovered_at = 0,
                // A session's stream state here is the projection's own
                // progress read back (a re-skim never regresses it), and the
                // ledger's records and seals carry that progress already: a
                // skim that differs only in it, as the first one after a
                // build does, is the same snapshot.
                IngestOp::SessionMeta(session) => session.stream_state = StreamState::Pending,
                _ => {}
            }
        }
        let semantic = crate::LedgerMetadata::new(semantic_ops, &files);
        let semantic_key = blake3::hash(&serde_json::to_vec(&semantic).map_err(|error| {
            PipelineError::Config(format!("serializing semantic meta key: {error}"))
        })?)
        .to_hex()
        .to_string();
        let entries = semantic_entries(&semantic)?;
        instrument.ledger_write(ledger, |ledger| -> Result<(), PipelineError> {
            let json = serde_json::to_string(&crate::LedgerMetadata::new(ops.clone(), &files))
                .map_err(|error| {
                    PipelineError::Config(format!("serializing meta ops for the ledger: {error}"))
                })?;
            ledger.append_meta_checkpoint_unless_held(
                crate::LEDGER_META_SCHEMA_VERSION,
                &json,
                &semantic_key,
                &entries,
            )?;
            Ok(())
        })?;
    }
    // The ledger keeps the whole batch: a rebuild replays it onto nothing.
    // This projection needs only the upserts that change one of its rows. A
    // re-skim over a runtime it already holds otherwise rewrites every
    // session and project, and the mirror then refreshes each session, which
    // at a warm start is most of the time before a new line is readable.
    store.retain_changing_metadata(&runtime.id, &mut ops)?;
    report.stats = instrument.apply(
        store,
        &Batch {
            ops,
            checkpoints: vec![],
            source: None,
        },
    )?;
    instrument.add(Metric::BatchesApplied, 1);
    exclusions::retire_interrupted_sources(
        &runtime.id,
        store,
        &opts.exclude_cwds,
        &report.excluded_sessions,
    )?;
    Ok((report, files))
}

/// The keys of what a replay of `semantic` applies one by one: each op (an
/// upsert, so one the last journaled batch already applied changes nothing
/// replayed after it), and the source requirements as one (a replay keeps
/// only the last batch's, so they are held only when they are the same).
/// A batch whose every key the last journaled batch holds is not journaled
/// again: a reselect that narrows a store's selection skims a part of what
/// the store holds.
fn semantic_entries(semantic: &crate::LedgerMetadata) -> Result<Vec<String>, PipelineError> {
    fn key(kind: &str, value: &impl serde::Serialize) -> Result<String, PipelineError> {
        let bytes = serde_json::to_vec(value).map_err(|error| {
            PipelineError::Config(format!("serializing semantic meta entry: {error}"))
        })?;
        Ok(format!("{kind}{}", &blake3::hash(&bytes).to_hex()[..32]))
    }
    let mut entries = Vec::with_capacity(semantic.ops.len() + 1);
    for op in &semantic.ops {
        entries.push(key("o", op)?);
    }
    entries.push(key("r", &semantic.required_sources)?);
    Ok(entries)
}

/// The bounded skim of one inventory, up to the batch it journals and
/// applies: the report, the sources the stream phase will tail (newest
/// first), and the ops in batch order. `store` is only read, for progress a
/// re-skim must not regress. `threads` bounds the concurrent source reads.
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_inventory(
    adapter: &dyn AgentAdapter,
    runtime: &RuntimeRow,
    root: &Path,
    store: &Store,
    inventory: &[rosetta_capture::ScannedFile],
    walk_truncated: bool,
    opts: &IngestOptions,
    instrument: &Instrument,
    threads: usize,
) -> Result<(MetaReport, Vec<SessionFile>, Vec<IngestOp>), PipelineError> {
    let mut report = MetaReport::default();
    let pass = Pass::of(opts, &runtime.id);
    let admission = CwdAdmission::new(opts.exclude_cwds.clone());
    let mut output = MetaOutput {
        admission: match pass.selection() {
            Some(_) => admission.selecting(),
            None => admission,
        },
        selection: pass.selection().cloned(),
        ..MetaOutput::default()
    };
    report.walk_truncated = walk_truncated;

    let mut seen = BTreeSet::new();
    let inventory: Vec<_> = inventory
        .iter()
        // A runtime with no selection reads as an empty root does.
        .filter(|_| !matches!(pass, Pass::Nothing))
        .filter(|file| {
            let key = adapter
                .transcript_location(&file.relative_path)
                .map_or_else(|| file.relative_path.clone(), |l| l.logical_path);
            seen.insert(key)
        })
        .cloned()
        .collect();
    // A source that takes in by session or by project is never read whole:
    // its files are picked by their names, and only those are opened.
    let picked = match &pass {
        Pass::Selected(_, take_in) => {
            let picked = pick::pick(
                adapter,
                runtime,
                root,
                &inventory,
                walk_truncated,
                take_in,
                opts,
                instrument,
            )?;
            output.take_in = Some(picked.ids.clone());
            output.named_sessions = verify::named_sessions(&picked.named);
            report.project_clause_skipped = picked.project_clause_skipped;
            report.sessions_not_found = picked.not_found.len();
            Some(picked)
        }
        Pass::Plain | Pass::Whole(_) | Pass::Nothing => None,
    };
    let reading = picked.as_ref().map_or(&inventory, |picked| &picked.files);
    inventory::read_inventory(
        adapter,
        runtime,
        root,
        reading,
        picked.as_ref().map(|picked| picked.names.db()),
        opts,
        instrument,
        threads,
        &mut report,
        &mut output,
    )?;

    // A picked transcript may continue a base transcript nobody picked: that
    // base is found by its name in the whole inventory.
    transcripts::resolve(
        adapter,
        runtime,
        root,
        store,
        reading,
        picked.as_ref().map(|_| inventory.as_slice()),
        opts,
        instrument,
        &mut report,
        &mut output,
    )?;
    unread::roster(
        adapter,
        runtime,
        reading,
        &report.unreadable,
        store,
        &mut output,
    )?;

    // A snapshot source that disappears whole keeps every member's last
    // projected generation, like a deleted JSONL transcript keeps its rows;
    // its virtual cursors simply see no further activity (product decision,
    // 2026-09-24: an agent pruning its own store must not erase history).

    // Session ownership is a metadata decision. Resolve child inheritance and
    // local repository identity exactly once before any transcript is streamed;
    // the resulting SessionRow + ProjectRow facts are then journaled together.
    let mut admission = std::mem::take(&mut output.admission);
    if !admission.is_empty() {
        report.admission_sources.observe_sources(&output.files);
    }
    if let Some(selection) = pass.selection() {
        let picked = match (&picked, &pass) {
            (Some(picked), Pass::Selected(_, take_in)) => Some(verify::Picked {
                names: &picked.names,
                named: &picked.named,
                take_in,
            }),
            _ => None,
        };
        let settled = verify::settle(
            selection,
            picked,
            matches!(pass, Pass::Whole(_)),
            runtime,
            &mut output,
            &mut admission,
            store,
        )?;
        report.files_mismatched = settled.mismatched;
        report.selected = settled.selected;
        report.excluded_sessions = settled.withheld;
        report.admission_sources.refused(settled.refused);
    }
    report
        .excluded_sessions
        .extend(admission.filter(&mut output, store)?);
    let doubt = unread::withhold(
        adapter,
        runtime,
        &report.unreadable,
        &admission,
        &mut output,
    );
    report.sessions_in_doubt = doubt.sourced;
    report
        .admission_sources
        .leave_waiting(adapter, runtime, reading, &doubt);
    report.waiting_sessions = doubt
        .sessions
        .difference(&report.excluded_sessions)
        .cloned()
        .collect();
    report.excluded_sessions.extend(doubt.sessions);
    report
        .selected
        .retain(|_, id| !report.excluded_sessions.contains(id));
    report.admission_sources.observe_parents(&admission);
    match (picked, &pass) {
        (Some(picked), _) => {
            // A session whose folder, by its name, the source leaves out was
            // never opened. It is withheld like any other.
            let left_out = &picked.left_out;
            report.waiting_sessions.retain(|id| !left_out.contains(id));
            report.excluded_sessions.extend(picked.left_out);
            report.admission_sources.picked_by(picked.names);
        }
        (None, Pass::Nothing) => report.admission_sources.opened_nothing(),
        (None, _) => {}
    }
    report
        .admission_sources
        .observe_unreadable(&report.unreadable);
    report.admission_sources.finish_inventory(walk_truncated);
    settle_projects(&mut output);

    // A re-skim must never regress ingest progress: a session the stream
    // phase already indexed stays indexed. One read for the whole runtime:
    // every id this pass names derives from the runtime (`ids::session_id`),
    // so the runtime's own rows are all it can match.
    opts.check_cancelled()?;
    if !output.sessions.is_empty() {
        let standing = rosetta_store::queries::session_stream_states(store.conn(), &runtime.id)?;
        for session in &mut output.sessions {
            let Some(state) = standing.get(&session.id) else {
                continue;
            };
            session.stream_state = *state;
            // Nor does a sidecar take back what a transcript said: that can
            // be gone while a fork still holds a copy of the sidecar.
            if session.delegation.is_some()
                && !output.said_by_transcript.contains_key(&session.id)
                && let Some((parent, root)) =
                    rosetta_store::queries::session_family(store.conn(), &session.id)?
            {
                if !has_subagent_parent(session) {
                    session.parent_session_id = parent;
                }
                session.root_session_id = root;
            }
        }
    }
    output
        .sessions
        .sort_by_key(|session| !matches!(session.role, SessionRole::Main));

    report.sessions = output.sessions.len();
    report.projects = output.projects.len();
    if !opts.folder_policy_is_empty(&runtime.id) {
        // Policy settles after every sibling and ancestor has contributed.
        // Never advertise candidates that will be withheld as discovered.
        instrument.add(Metric::SessionsDiscovered, report.sessions as u64);
    }
    instrument.add(Metric::FilesMatched, report.files_matched as u64);

    // FK order: runtime → projects → sessions, one transaction.
    let MetaOutput {
        projects,
        sessions,
        mut files,
        ops: meta_ops,
        ..
    } = output;
    let sessions = order_session_dependencies(sessions)?;
    // Admission is part of a captured source's durable identity. New policy
    // can exclude a previously projected source from metadata admission, but
    // a re-skim must not turn its existing cursor into a different source.
    // Preserve that legacy binding while continuing to capture its raw tail;
    // newly discovered internal sources still have no projected session. A
    // converted source keeps its `tree_parent`: no row of this pass links it.
    for file in files.iter_mut().filter(|file| file.ledger_only) {
        if rosetta_store::queries::cursor_state(store.conn(), &runtime.id, &file.relative_path)?
            .is_some_and(|cursor| cursor.session_id.as_deref() == Some(file.session_id.as_str()))
        {
            file.ledger_only = false;
        }
    }
    let mut ops: Vec<IngestOp> =
        Vec::with_capacity(1 + projects.len() + sessions.len() + meta_ops.len());
    ops.push(IngestOp::Runtime(runtime.clone()));
    ops.extend(projects.into_iter().map(IngestOp::Project));
    ops.extend(sessions.into_iter().map(IngestOp::SessionMeta));
    ops.extend(meta_ops.into_iter().map(|(_, op)| op));

    // Newest sessions stream first.
    files.sort_by_key(|file| std::cmp::Reverse(file.modified_ms));
    Ok((report, files, ops))
}

/// Sidecars can refine a previously merged child to name a parent first seen
/// later in the inventory. Main-before-subagent is insufficient for nested
/// trees: both session foreign keys must precede their dependents. Keep the
/// original order among ready rows so metadata and ledger output stay stable.
fn order_session_dependencies(sessions: Vec<SessionRow>) -> Result<Vec<SessionRow>, PipelineError> {
    let positions: HashMap<&str, usize> = sessions
        .iter()
        .enumerate()
        .map(|(index, row)| (row.id.as_str(), index))
        .collect();
    let mut pending = vec![0_usize; sessions.len()];
    let mut children = vec![Vec::new(); sessions.len()];
    for (index, row) in sessions.iter().enumerate() {
        for dependency in [
            row.parent_session_id.as_deref(),
            Some(row.root_session_id.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(&parent) = positions.get(dependency)
                && parent != index
            {
                pending[index] += 1;
                children[parent].push(index);
            }
        }
    }
    let mut ready: BTreeSet<usize> = pending
        .iter()
        .enumerate()
        .filter_map(|(index, count)| (*count == 0).then_some(index))
        .collect();
    let mut rows: Vec<_> = sessions.into_iter().map(Some).collect();
    let mut ordered = Vec::with_capacity(rows.len());
    while let Some(index) = ready.pop_first() {
        ordered.push(rows[index].take().expect("each session is ordered once"));
        for &child in &children[index] {
            pending[child] -= 1;
            if pending[child] == 0 {
                ready.insert(child);
            }
        }
    }
    if ordered.len() != rows.len() {
        return Err(PipelineError::Config(
            "cyclic session metadata dependencies".into(),
        ));
    }
    Ok(ordered)
}

impl MetaOutput {
    /// Fold one bounded fact about a session into this pass's row for it. A
    /// session can span several files, or reappear across runs; an index by
    /// id keeps each fold constant-time while rows keep first-merge order.
    fn merge_session(&mut self, row: SessionRow) {
        let Some(&position) = self.session_positions.get(&row.id) else {
            self.session_positions
                .insert(row.id.clone(), self.sessions.len());
            self.sessions.push(row);
            return;
        };
        let existing = &mut self.sessions[position];
        let sidecar_names_parent = row.delegation.is_some() && has_subagent_parent(&row);
        let existing_started_at = existing.started_at;
        let newer = row.updated_at >= existing.updated_at;
        existing.started_at = existing.started_at.min(row.started_at);
        existing.updated_at = existing.updated_at.max(row.updated_at);
        if newer {
            existing.title = row.title.or_else(|| existing.title.clone());
            existing.summary = row.summary.or_else(|| existing.summary.clone());
        } else {
            existing.title = existing.title.clone().or(row.title);
            existing.summary = existing.summary.clone().or(row.summary);
        }
        existing.cwd = select_primary_cwd(
            existing.cwd.take(),
            existing_started_at,
            row.cwd,
            row.started_at,
        );
        // Project assignment is derived after every metadata source has
        // contributed its bounded fact.
        existing.project_id = None;
        if sidecar_names_parent || existing.parent_session_id.is_none() {
            existing.parent_session_id = row
                .parent_session_id
                .or_else(|| existing.parent_session_id.take());
        }
        existing.delegation = merge_delegation(existing.delegation.take(), row.delegation);
        if existing.root_session_id == existing.id && row.root_session_id != row.id {
            existing.root_session_id = row.root_session_id;
        }
        if existing.role == SessionRole::Main && row.role != SessionRole::Main {
            existing.role = row.role;
        }
        existing.stream_state = stronger_stream_state(existing.stream_state, row.stream_state);
    }

    /// A subagent belongs to the session its own transcript names, the
    /// earliest one when it has several. A sidecar only stands in some
    /// session's folder, and a fork's folder holds copies of its origin's
    /// sidecars, so a folder decides only where no transcript does. Another
    /// subagent a sidecar names stays the parent either way.
    fn follow_transcript(&mut self, transcript: &SessionRow) {
        let (id, begins) = (&transcript.id, transcript.started_at);
        if self
            .said_by_transcript
            .get(id)
            .is_some_and(|earliest| *earliest <= begins)
        {
            return;
        }
        self.said_by_transcript.insert(id.clone(), begins);
        let row = &mut self.sessions[self.session_positions[id]];
        if !has_subagent_parent(row) {
            row.parent_session_id = transcript.parent_session_id.clone();
        }
        row.root_session_id = transcript.root_session_id.clone();
    }
}

/// Whether the parent is a subagent itself, not the session at the root.
fn has_subagent_parent(row: &SessionRow) -> bool {
    row.parent_session_id
        .as_ref()
        .is_some_and(|parent| *parent != row.root_session_id)
}

fn merge_delegation(
    existing: Option<rosetta_core::SessionDelegation>,
    incoming: Option<rosetta_core::SessionDelegation>,
) -> Option<rosetta_core::SessionDelegation> {
    match (existing, incoming) {
        (Some(existing), Some(incoming)) => Some(rosetta_core::SessionDelegation {
            parent_tool_native_id: incoming
                .parent_tool_native_id
                .or(existing.parent_tool_native_id),
            workflow_run_id: incoming.workflow_run_id.or(existing.workflow_run_id),
            team: incoming.team.or(existing.team),
            color: incoming.color.or(existing.color),
            configured_model: incoming.configured_model.or(existing.configured_model),
        }),
        (existing, incoming) => incoming.or(existing),
    }
}

fn select_primary_cwd(
    left: Option<String>,
    left_started_at: i64,
    right: Option<String>,
    right_started_at: i64,
) -> Option<String> {
    match (left, right) {
        (None, value) | (value, None) => value,
        (Some(left), Some(right)) if left == right => Some(left),
        (Some(left), Some(right)) => {
            if (right_started_at, right.as_str()) < (left_started_at, left.as_str()) {
                Some(right)
            } else {
                Some(left)
            }
        }
    }
}

/// Close the adapter metadata contract into one cwd/project assignment per
/// session. A child with no native cwd may inherit its parent's already-set
/// metadata. Explicit adapter ownership can also join a deleted worktree to a
/// native owner session or checkout root. No source-body record is consulted.
fn settle_projects(output: &mut MetaOutput) {
    let mut resolver = crate::project::ProjectResolver::default();
    let positions: BTreeMap<String, usize> = output
        .sessions
        .iter()
        .enumerate()
        .map(|(index, session)| (session.id.clone(), index))
        .collect();

    for _ in 0..output.sessions.len() {
        let inherited: Vec<Option<String>> = output
            .sessions
            .iter()
            .map(|session| {
                if session.cwd.is_some() {
                    return None;
                }
                session
                    .parent_session_id
                    .as_ref()
                    .and_then(|id| positions.get(id))
                    .and_then(|index| output.sessions[*index].cwd.clone())
                    .or_else(|| {
                        (session.root_session_id != session.id)
                            .then_some(&session.root_session_id)
                            .and_then(|id| positions.get(id))
                            .and_then(|index| output.sessions[*index].cwd.clone())
                    })
            })
            .collect();
        let mut changed = false;
        for (session, cwd) in output.sessions.iter_mut().zip(inherited) {
            if session.cwd.is_none() && cwd.is_some() {
                session.cwd = cwd;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    // Conflicting native ownership facts fail closed to the ordinary cwd
    // resolver. A unique `SameAsSession` may form a chain, so resolve roots
    // first and propagate only already-settled rows. Missing owners and cycles
    // likewise fall back to cwd instead of manufacturing a relationship.
    let hints: Vec<Option<ProjectHint>> = output
        .sessions
        .iter()
        .map(|session| {
            output
                .project_hints
                .get(&session.id)
                .and_then(|hints| (hints.len() == 1).then(|| hints.first().cloned()).flatten())
        })
        .collect();
    let mut resolved: Vec<Option<ProjectRow>> = output
        .sessions
        .iter()
        .zip(&hints)
        .map(|(session, hint)| match hint {
            Some(ProjectHint::Root { root, git_repo }) => Some(resolver.project_from_hint(
                session.cwd.as_deref().unwrap_or(root),
                root,
                git_repo.as_deref(),
            )),
            Some(ProjectHint::SameAsSession { .. }) => None,
            None => session.cwd.as_deref().map(|cwd| resolver.project(cwd)),
        })
        .collect();

    for _ in 0..output.sessions.len() {
        let mut changed = false;
        for index in 0..output.sessions.len() {
            if resolved[index].is_some() {
                continue;
            }
            let Some(ProjectHint::SameAsSession { native_session_id }) = &hints[index] else {
                continue;
            };
            let Some(owner) = positions.get(native_session_id) else {
                continue;
            };
            let Some(mut project) = resolved[*owner].clone() else {
                continue;
            };
            extend_project_roots(
                &mut resolver,
                &mut project,
                output.sessions[index].cwd.as_deref(),
            );
            resolved[index] = Some(project);
            changed = true;
        }
        if !changed {
            break;
        }
    }

    let mut projects = BTreeMap::new();
    for (index, session) in output.sessions.iter_mut().enumerate() {
        let project = resolved[index]
            .take()
            .or_else(|| session.cwd.as_deref().map(|cwd| resolver.project(cwd)));
        session.project_id = project.as_ref().map(|project| project.id.clone());
        if let Some(project) = project {
            merge_project(&mut projects, project);
        }
    }
    output.projects = projects.into_values().collect();
}

fn extend_project_roots(
    resolver: &mut crate::project::ProjectResolver,
    project: &mut ProjectRow,
    cwd: Option<&str>,
) {
    let Some(cwd) = cwd else {
        return;
    };
    let observed = resolver.project(cwd);
    project.root_paths.extend(observed.root_paths);
    project.root_paths.sort();
    project.root_paths.dedup();
    if project.git_repo.is_none() {
        project.git_repo = observed.git_repo;
    }
}

fn merge_project(projects: &mut BTreeMap<String, ProjectRow>, mut row: ProjectRow) {
    let Some(existing) = projects.get_mut(&row.id) else {
        projects.insert(row.id.clone(), row);
        return;
    };
    existing.root_paths.append(&mut row.root_paths);
    existing.root_paths.sort();
    existing.root_paths.dedup();
    existing.name = existing.name.clone().min(row.name);
    existing.git_repo = match (existing.git_repo.take(), row.git_repo) {
        (None, value) | (value, None) => value,
        (Some(left), Some(right)) => Some(left.min(right)),
    };
}

fn stronger_stream_state(left: StreamState, right: StreamState) -> StreamState {
    let rank = |state| match state {
        StreamState::Pending => 0,
        StreamState::Streaming => 1,
        StreamState::Indexed => 2,
    };
    if rank(right) > rank(left) {
        right
    } else {
        left
    }
}

/// Everything the admission of one identified session needs to know about
/// its source, shared by the skim path and the database path.
struct AdmitSource {
    relative_path: String,
    stream_id: String,
    file_format: FileFormat,
    discipline: FileDiscipline,
    driver: StreamDriver,
    size: u64,
    modified_ms: i64,
    /// A skimmed transcript's metadata cut; `None` for snapshot members.
    cut: Option<crate::skim::Cut>,
}

/// A fork that goes on with its origin's subagent has a part of its own under
/// the same native id, told apart by its root.
pub(crate) fn own_part_id(runtime_id: &str, root: &str, native: &str) -> String {
    ids::session_id(runtime_id, &format!("{root}/{native}"))
}

/// The session a source belongs to. The sidecar of a subagent a fork has its
/// own part of goes with the transcript beside it.
fn session_of(
    runtime: &RuntimeRow,
    output: &MetaOutput,
    driver: StreamDriver,
    skim: &SkimResult,
    native: &str,
) -> String {
    skim.root_session_id
        .as_deref()
        .map(|root| own_part_id(&runtime.id, root, native))
        .filter(|own| {
            skim.own_part
                || (driver == StreamDriver::DocumentSnapshot
                    && output.session_positions.contains_key(own))
        })
        .unwrap_or_else(|| ids::session_id(&runtime.id, native))
}

/// Mint canonical ids from native facts and stage the session, project, and
/// source-file rows. Identical semantics for a skimmed transcript and a
/// database-enumerated session.
fn admit_identified(
    runtime: &RuntimeRow,
    output: &mut MetaOutput,
    source: AdmitSource,
    mut skim: SkimResult,
    native_session_id: String,
    instrument: &Instrument,
) {
    let sessions_before = output.sessions.len();
    let session_id = session_of(runtime, output, source.driver, &skim, &native_session_id);
    // A transcript picked by a name that gives its session must hold that
    // session. One that holds another (a copy, a file renamed) is refused
    // alone, before anything of it is kept: no row, no op, no project, no
    // source, no link. The session its content named is judged by its own
    // sources (`verify::settle`).
    if source.driver == StreamDriver::JsonLines
        && output
            .named_sessions
            .get(&source.relative_path)
            .is_some_and(|named| *named != native_session_id)
    {
        output.refused.push((source.relative_path, session_id));
        return;
    }
    output.admission.observe(&runtime.id, &session_id, &skim);
    if output.selection.is_some() {
        output.skims.push(verify::SkimNote {
            relative_path: source.relative_path.clone(),
            driver: source.driver,
            session_id: session_id.clone(),
            native_session_id: native_session_id.clone(),
            cwd: skim.cwd.clone(),
        });
    }

    if skim.ledger_only {
        // No row carries this source's family link, so the source does.
        let tree_parent = skim
            .parent_session_id
            .as_deref()
            .or(skim.root_session_id.as_deref())
            .map(|native| ids::session_id(&runtime.id, native))
            .filter(|parent| parent != &session_id);
        output.files.push(SessionFile {
            input: None,
            ledger_only: true,
            relative_path: source.relative_path,
            stream_id: source.stream_id,
            file_format: source.file_format,
            discipline: source.discipline,
            driver: source.driver,
            session_id,
            native_session_id,
            size: source.size,
            modified_ms: source.modified_ms,
            agent_version: skim.agent_version,
            source_missing: false,
            tree_parent,
            cut_len: source.cut.and_then(|cut| cut.len),
            cut_modified_ms: source.cut.map(|cut| cut.modified_ms),
        });
        return;
    }

    output.ops.extend(
        std::mem::take(&mut skim.ops)
            .into_iter()
            .map(|op| (Some(session_id.clone()), op)),
    );

    if let Some(project) = skim
        .project
        .take()
        .and_then(|hint| canonical_project_hint(&runtime.id, hint))
    {
        output
            .project_hints
            .entry(session_id.clone())
            .or_default()
            .insert(project);
    }

    if let Some(title) = skim.title.take() {
        output.ops.push((
            Some(session_id.clone()),
            IngestOp::SessionTitle(SessionTitleRow {
                session_id: session_id.clone(),
                title,
                kind: skim.title_kind.take().unwrap_or(TitleKind::Explicit),
                at: skim
                    .updated_at
                    .or(skim.started_at)
                    .unwrap_or(source.modified_ms),
            }),
        ));
    }

    let cwd = skim.cwd.take().map(|cwd| ids::normalize_root(&cwd));

    let parent_session_id = skim
        .parent_session_id
        .as_deref()
        .map(|native| ids::session_id(&runtime.id, native));
    let root_session_id = skim
        .root_session_id
        .as_deref()
        .map(|native| ids::session_id(&runtime.id, native))
        .or_else(|| parent_session_id.clone())
        .unwrap_or_else(|| session_id.clone());
    let role = skim.role.unwrap_or(SessionRole::Main);

    // A depth-2 sidecar can name an immediate parent whose own transcript has
    // expired. Materialize the proven root first so both foreign keys remain
    // honest even when only the descendant sidecar survives.
    if let Some(root_native) = skim.root_session_id.as_deref()
        && root_session_id != session_id
        && parent_session_id.as_deref() != Some(root_session_id.as_str())
    {
        output.merge_session(SessionRow {
            id: root_session_id.clone(),
            native_session_id: root_native.to_owned(),
            runtime_id: runtime.id.clone(),
            project_id: None,
            cwd: None,
            parent_session_id: None,
            delegation: None,
            root_session_id: root_session_id.clone(),
            role: SessionRole::Main,
            title: None,
            summary: None,
            started_at: skim.started_at.unwrap_or(source.modified_ms),
            updated_at: source.modified_ms,
            activity: None,
            stream_state: StreamState::Pending,
        });
    }

    // A retained subagent transcript can outlive its parent's transcript.
    // Materialize an honest parent placeholder so the relationship and FK
    // survive GC; a later main skim refines the same deterministic row.
    if let (Some(parent_native), Some(parent_id)) = (
        skim.parent_session_id.as_deref(),
        parent_session_id.as_ref(),
    ) {
        let nested_parent = parent_id != &root_session_id;
        output.merge_session(SessionRow {
            id: parent_id.clone(),
            native_session_id: parent_native.to_owned(),
            runtime_id: runtime.id.clone(),
            project_id: None,
            cwd: None,
            parent_session_id: nested_parent.then(|| root_session_id.clone()),
            delegation: None,
            root_session_id: root_session_id.clone(),
            role: if nested_parent {
                SessionRole::Subagent
            } else {
                SessionRole::Main
            },
            title: None,
            summary: None,
            started_at: skim.started_at.unwrap_or(source.modified_ms),
            updated_at: source.modified_ms,
            activity: None,
            stream_state: StreamState::Pending,
        });
    }

    // One session can span several files (or reappear across runs) —
    // keep the newest skim's view of the mutable fields.
    let row = SessionRow {
        id: session_id.clone(),
        native_session_id: native_session_id.clone(),
        runtime_id: runtime.id.clone(),
        project_id: None,
        cwd,
        parent_session_id,
        delegation: skim.delegation,
        root_session_id,
        role,
        // Ranked title facts are applied after all session rows exist.
        title: None,
        summary: skim.summary,
        started_at: skim.started_at.unwrap_or(source.modified_ms),
        updated_at: skim.updated_at.unwrap_or(source.modified_ms),
        activity: None,
        stream_state: StreamState::Pending,
    };
    output.merge_session(row.clone());
    if source.driver == StreamDriver::JsonLines && row.root_session_id != row.id {
        output.follow_transcript(&row);
    }

    output.files.push(SessionFile {
        input: None,
        ledger_only: false,
        relative_path: source.relative_path,
        stream_id: source.stream_id,
        file_format: source.file_format,
        discipline: source.discipline,
        driver: source.driver,
        session_id,
        native_session_id,
        size: source.size,
        modified_ms: source.modified_ms,
        agent_version: skim.agent_version,
        source_missing: false,
        tree_parent: None,
        cut_len: source.cut.and_then(|cut| cut.len),
        cut_modified_ms: source.cut.map(|cut| cut.modified_ms),
    });
    if output.admission.is_empty() {
        instrument.add(
            Metric::SessionsDiscovered,
            (output.sessions.len() - sessions_before) as u64,
        );
    }
}

fn canonical_project_hint(runtime_id: &str, hint: ProjectHint) -> Option<ProjectHint> {
    match hint {
        ProjectHint::Root { root, git_repo } => {
            let root = ids::normalize_root(&root);
            (!root.is_empty()).then_some(ProjectHint::Root { root, git_repo })
        }
        ProjectHint::SameAsSession { native_session_id } => {
            (!native_session_id.is_empty()).then(|| ProjectHint::SameAsSession {
                native_session_id: ids::session_id(runtime_id, &native_session_id),
            })
        }
    }
}

/// Stage one skimmed source: its meta ops, then its identified session and
/// source row. A document member's source is virtual
/// (`<document-path>#<native-id>`); an unidentified skim is only counted.
#[allow(clippy::too_many_arguments)]
fn admit_skim(
    adapter: &dyn AgentAdapter,
    runtime: &RuntimeRow,
    report: &mut MetaReport,
    output: &mut MetaOutput,
    file: &rosetta_capture::ScannedFile,
    stream: &StreamSpec,
    driver: StreamDriver,
    mut skim: SkimResult,
    member: bool,
    cut: Option<crate::skim::Cut>,
    instrument: &Instrument,
) {
    debug_assert!(inventory::keeps_its_promise(adapter, &stream.id, &skim));
    let Some(native_session_id) = skim.session_id.clone() else {
        if output.admission.excludes_cwd(skim.cwd.as_deref()) {
            return;
        }
        // No session owns these facts. Under a selection they are kept only
        // where the source can be shown to select them: by the folder this
        // source reports, with an id no source can name.
        let selected = output
            .selection
            .as_ref()
            .is_none_or(|selection| selection.selects(verify::NO_SESSION, skim.cwd.as_deref()));
        if !skim.ledger_only && selected {
            output.ops.extend(
                std::mem::take(&mut skim.ops)
                    .into_iter()
                    .map(|op| (None, op)),
            );
        }
        report.files_unidentified += 1;
        instrument.add(Metric::FilesUnidentified, 1);
        return;
    };
    let relative_path = if member {
        format!("{}#{native_session_id}", file.relative_path)
    } else {
        file.relative_path.clone()
    };
    let location = (!member)
        .then(|| adapter.transcript_location(&relative_path))
        .flatten();
    let relative_path = location
        .as_ref()
        .map_or(relative_path, |l| l.logical_path.clone());
    // A refused transcript admits no source; its location then belongs to
    // no source of this pass, least of all the one admitted before it.
    let admitted_before = output.files.len();
    admit_identified(
        runtime,
        output,
        AdmitSource {
            relative_path,
            stream_id: stream.id.clone(),
            file_format: stream.file_format,
            discipline: stream.discipline,
            driver,
            size: file.size,
            modified_ms: file.modified_ms,
            cut,
        },
        skim,
        native_session_id,
        instrument,
    );
    if let Some(location) = location
        && output.files.len() > admitted_before
        && let Some(file) = output.files.last_mut()
    {
        file.input = Some(location.source);
        // Alternate physical encodings use the logical stream's normalizer.
        if let Some(stream) = adapter.layout().matching_stream(&file.relative_path) {
            file.stream_id = stream.id.clone();
        }
    }
}

#[cfg(test)]
#[path = "meta_tests.rs"]
mod tests;
