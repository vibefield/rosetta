//! The cross-launch resume of an interrupted fresh RAM build. Unlike a fresh
//! build, which admits each runtime with its rows final, the resumed build
//! replays its sealed evidence and catches up serially into the canonical RAM
//! generation the read router already targets, reconciles cross-file tool
//! lifecycle once at the end, and leaves provisional timeline ordinals for
//! finalization to renumber. Every readiness decision it makes is therefore
//! withheld here and committed in one step after finalization and the
//! publication fence, before the backup that becomes the installed file: no
//! reader ever sees a non-Pending session whose rows are not final, and a
//! pause that wins before publication leaves its retained RAM view Pending.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rosetta_adapter_support::AgentAdapter;
use rosetta_capture::input::InputSource;
use rosetta_capture::{Ledger, SourceDef};
use rosetta_core::rows::{RuntimeRow, StreamState};
use rosetta_pipeline::{
    IngestOptions, Instrument, MetaReport, Metric, SelectionFor, SessionFile,
    activate_stopped_source, reserve_retired_generation, reserve_unsealed_generation,
};
use rosetta_store::{Store, StoreError, queries};

/// Readiness a resumed build computed and has not committed. Every session
/// stays Pending, its payload hidden from every read route, until
/// [`WithheldReadiness::commit`].
#[derive(Debug, Default)]
pub(super) struct WithheldReadiness {
    /// The last decision per session, in the order replay and catch-up made
    /// them: a later decision replaces an earlier one, as the commits it
    /// stands for would have.
    states: BTreeMap<String, StreamState>,
    /// Sessions whose interrupted source no longer reads into the roster.
    /// Each is held Streaming whatever its other sources decided, as a source
    /// cut short at capture holds its session on a fresh start.
    missing: BTreeSet<String>,
}

impl WithheldReadiness {
    /// Replay's decisions for one runtime's sealed sessions.
    pub(super) fn replayed(&mut self, states: BTreeMap<String, StreamState>) {
        self.states.extend(states);
    }

    /// The map the serial catch-up records its decisions into.
    pub(super) fn caught_up(&mut self) -> &mut BTreeMap<String, StreamState> {
        &mut self.states
    }

    /// Commit every decision in one transaction. Call only once the
    /// projection is reconciled and finalized and publication can no longer
    /// be paused, and before it is staged for installation, so the installed
    /// file carries the same states.
    pub(super) fn commit(self, store: &mut Store) -> Result<(), String> {
        store
            .set_session_stream_states(&self.into_states())
            .map_err(|error| format!("committing resumed readiness: {error}"))?;
        Ok(())
    }

    fn into_states(self) -> Vec<(String, StreamState)> {
        let mut states = self.states;
        for session_id in self.missing {
            states.insert(session_id, StreamState::Streaming);
        }
        states.into_iter().collect()
    }
}

/// Fence each source replay left unsealed against the current roster, before
/// the catch-up rereads it. An excluded session's capture is retired: its raw
/// prefix stays unsealed, and a `rebuild` leaves it out too. A source no
/// longer in the roster that this pass did not read
/// (`MetaReport::considered`: a pass that opens only chosen sessions did not
/// pick it, or picked it and refused it) is retired the same way, and its
/// session keeps what replay left. Any other source no longer in the roster
/// (its file vanished, or its first record no longer identifies a session)
/// is tolerated as a source missing at capture, and closed the way a fresh
/// build closes a file it loses mid-read: its staged prefix activates at its
/// generation and is sealed in the staged ledger, so a `rebuild` of the
/// published archive shows it too, and its session publishes Streaming. One
/// whose file is there and could not be read, or whose session waits for such
/// a file, is closed the same way and is not among the missing: the pass
/// already counts it. A waiting session that hangs under one left out for
/// good is left out with it, as its replayed row says: the file it waits for
/// may be the one that says so. A source whose identity changed still
/// refuses. Returns how many sources were missing.
#[allow(clippy::too_many_arguments)]
pub(super) fn settle_interrupted_sources(
    name: &str,
    adapter: &'static dyn AgentAdapter,
    runtime: &RuntimeRow,
    ledger_dir: &Path,
    store: &mut Store,
    ledger: &mut Ledger,
    unsealed: &BTreeMap<String, (u64, SourceDef)>,
    roster: &[SessionFile],
    meta: &MetaReport,
    opts: &IngestOptions,
    instrument: &Instrument,
    withheld: &mut WithheldReadiness,
) -> Result<usize, String> {
    let mut missing = 0;
    let selection = opts.selection(&runtime.id);
    for (path, (generation, source)) in unsealed {
        // One that waits for a file nobody could read was admitted when this
        // was captured, and closes below like any source not read to its end.
        let waits = meta.waiting_sessions.contains(&source.session_id)
            && !hangs_under_one_left_out(store, meta, &selection, &source.session_id)
                .map_err(|error| error.to_string())?;
        if (meta.excluded_sessions.contains(&source.session_id) && !waits)
            || opts
                .exclude_cwds
                .excludes_session(store, &source.session_id)
                .map_err(|error| error.to_string())?
        {
            // Retire unfinished capture as well as ordinary roster work.
            // Its raw prefix stays unsealed: never certify a complete
            // generation or reread a source the user has excluded.
            reserve_retired_generation(adapter, runtime, store, source, *generation, instrument)
                .map_err(|error| format!("retiring {path} generation: {error}"))?;
            continue;
        }
        // One the roster owes and could not read is no source to read again.
        let readable = |file: &&SessionFile| {
            file.relative_path == *path && !file.input.as_ref().is_some_and(InputSource::is_unread)
        };
        let Some(file) = roster.iter().find(readable) else {
            // Not in the roster. A pass that did not read a source there (it
            // opens only chosen sessions and did not pick this one, or picked
            // it and refused it) leaves it as it is: the file is still on
            // disk and nothing vanished. Its capture is retired as an
            // excluded session's is; the session keeps what replay left. The
            // key is asked as the map holds it, a member's included.
            if !meta.considered(adapter, path) {
                reserve_retired_generation(
                    adapter,
                    runtime,
                    store,
                    source,
                    *generation,
                    instrument,
                )
                .map_err(|error| format!("retiring {path} generation: {error}"))?;
                continue;
            }
            activate_stopped_source(
                adapter,
                runtime,
                ledger_dir,
                store,
                source,
                *generation,
                ledger,
                instrument,
                opts.cancel.as_deref(),
            )
            .map_err(|error| format!("closing vanished {path} generation: {error}"))?;
            withheld.missing.extend(source.projected_session_id());
            let physical = path.split_once('#').map_or(path.as_str(), |(file, _)| file);
            if waits
                || meta
                    .unreadable
                    .iter()
                    .any(|file| file.relative_path == physical)
            {
                continue;
            }
            instrument.add(Metric::FilesMissing, 1);
            missing += 1;
            continue;
        };
        if file.stream_id != source.stream_id || file.native_session_id != source.native_session_id
        {
            return Err(format!(
                "cannot finish {name}: interrupted source {path} changed identity"
            ));
        }
        reserve_unsealed_generation(adapter, runtime, store, file, *generation, instrument)
            .map_err(|error| format!("reserving {path} generation: {error}"))?;
    }
    Ok(missing)
}

/// Whether the retained rows put `session_id` under a session that is left
/// out for more than want of a file. This pass may have left that one out. It
/// may also be in no pass any more, its files deleted, and then `selection`
/// judges the root those rows lead to by what they say of it.
fn hangs_under_one_left_out(
    store: &Store,
    meta: &MetaReport,
    selection: &SelectionFor,
    session_id: &str,
) -> Result<bool, StoreError> {
    let selects = |native: &str, cwd: Option<&str>| match selection {
        SelectionFor::Whole(own) | SelectionFor::Selected(own) => own.selects(native, cwd),
        SelectionFor::Plain | SelectionFor::Nothing => true,
    };
    let mut seen = BTreeSet::new();
    let mut pending = vec![session_id.to_owned()];
    while let Some(id) = pending.pop() {
        let Some(row) = queries::session(store.conn(), &id)? else {
            continue;
        };
        let is_root = row.parent_session_id.is_none() && row.root_session_id == id;
        if is_root && !selects(&row.native_session_id, row.cwd.as_deref()) {
            return Ok(true);
        }
        for above in row
            .parent_session_id
            .into_iter()
            .chain([row.root_session_id])
        {
            if meta.excluded_sessions.contains(&above) && !meta.waiting_sessions.contains(&above) {
                return Ok(true);
            }
            if above != session_id && seen.insert(above.clone()) {
                pending.push(above);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use rosetta_adapter_claude_code::ClaudeCodeAdapter;
    use rosetta_core::IngestOp;
    use rosetta_core::rows::{SessionRole, SessionRow};
    use rosetta_server::ingestion::{IngestionAction, IngestionControl, IngestionControlRequest};
    use rosetta_store::Batch;
    use rusqlite::OpenFlags;

    use super::*;
    use crate::cold_stage::{ColdEnrollment, ServeColdStage};
    use crate::ingestion_control::ColdControl;

    /// The commit point, deterministically. A pause that wins before the
    /// publication fence leaves the reader's RAM generation Pending although
    /// the build reconciled and finalized; a publication past the fence
    /// installs the committed states.
    #[test]
    fn readiness_commits_past_the_publication_fence_and_into_the_installed_file() {
        for paused in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let db = temp.path().join("rosetta.db");
            let ledger = db.with_extension("ledger");
            let uri = format!(
                "file:rosetta-resume-fence-{}-{paused}?mode=memory&cache=shared",
                std::process::id()
            );
            let mut store =
                Store::open_shared_in_memory_for_rebuild_with_assets(&uri, &db).unwrap();
            let reader = rosetta_server::ProjectionReader::shared_memory(&uri).unwrap();
            let probe = rusqlite::Connection::open_with_flags(
                &uri,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
            )
            .unwrap();
            let runtime = crate::runtime_ledger::layout_runtime(&ClaudeCodeAdapter);
            let session = "resumed-session".to_string();
            store
                .apply(&Batch {
                    ops: vec![
                        IngestOp::Runtime(runtime.clone()),
                        IngestOp::SessionMeta(SessionRow {
                            id: session.clone(),
                            native_session_id: session.clone(),
                            runtime_id: runtime.id.clone(),
                            project_id: None,
                            cwd: None,
                            parent_session_id: None,
                            delegation: None,
                            root_session_id: session.clone(),
                            role: SessionRole::Main,
                            title: None,
                            summary: None,
                            started_at: 0,
                            updated_at: 0,
                            activity: None,
                            stream_state: StreamState::Pending,
                        }),
                    ],
                    checkpoints: vec![],
                    source: None,
                })
                .unwrap();
            let mut withheld = WithheldReadiness::default();
            withheld
                .caught_up()
                .insert(session.clone(), StreamState::Indexed);
            let stop = Arc::new(AtomicBool::new(false));
            let control = ColdControl::open(&db, &ledger, false, stop.clone())
                .unwrap()
                .unwrap();
            if paused {
                let run = control.snapshot();
                let reply = control
                    .command(
                        &run.id,
                        &run.index_id,
                        "pause",
                        IngestionAction::Pause,
                        IngestionControlRequest {
                            expected_revision: run.revision,
                        },
                    )
                    .unwrap();
                assert!(reply.accepted);
            }
            let stage = ServeColdStage::open(&ledger, &db, &ColdEnrollment::default()).unwrap();
            let backup = tempfile::Builder::new()
                .suffix(".sqlite")
                .tempfile_in(temp.path())
                .unwrap()
                .into_temp_path();
            let published = super::super::publish_fresh_ram_projection(
                store,
                backup,
                &db,
                stage,
                &reader,
                &Instrument::new(),
                &rosetta_server::DaemonHealth::new(crate::engine::now_ms()),
                &control,
                &stop,
                Some(withheld),
            );
            let state = |conn: &rusqlite::Connection| -> String {
                conn.query_row("SELECT stream_state FROM session", [], |row| row.get(0))
                    .unwrap()
            };
            if paused {
                let error = published.err().expect("a pause wins before the fence");
                assert!(error.contains("fence"), "{error}");
                assert!(!db.exists());
                assert_eq!(state(&probe), "pending");
            } else {
                drop(published.unwrap());
                assert_eq!(state(&rusqlite::Connection::open(&db).unwrap()), "indexed");
            }
        }
    }

    /// The fixture's session (Claude Code 2.1.241, `tool-use`), its project
    /// folder, and a second native id.
    const CHOSEN: &str = "13f3a252-bd0a-415b-a20b-d6d6b139aaa1";
    const PROJECT: &str = "-private-tmp-rosetta-farm-tool-use-project";
    const OTHER: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";
    const STORE: &str = "alpha";

    fn fixture() -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
            "../../groundtruth/claude-code/fixtures/2.1.241/tool-use/claude-config/projects/\
             {PROJECT}/{CHOSEN}.jsonl"
        ));
        std::fs::read_to_string(path).unwrap()
    }

    /// The fixture's working folder.
    const FOLDER: &str = "/private/tmp/rosetta-farm/tool-use/project";
    /// The file that names a project folder's working folder, for [`Indexed`].
    const INDEX: &str = "sessions-index.json";

    /// Claude Code's names, with a project folder told by an index file in it
    /// (`projects/<dir>/sessions-index.json`, `{"folder": <working folder>}`),
    /// as an agent that names its folders by an index does. Every other
    /// answer is Claude Code's own.
    struct Indexed;

    static INDEXED: Indexed = Indexed;

    impl AgentAdapter for Indexed {
        fn kind(&self) -> &'static str {
            ClaudeCodeAdapter.kind()
        }

        fn layout(&self) -> &rosetta_adapter_support::GroundTruthDoc {
            ClaudeCodeAdapter.layout()
        }

        fn stream_driver(&self, stream_id: &str) -> Option<rosetta_adapter_support::StreamDriver> {
            ClaudeCodeAdapter.stream_driver(stream_id)
        }

        fn census_session_streams(&self) -> Option<&'static [&'static str]> {
            ClaudeCodeAdapter.census_session_streams()
        }

        fn cold_admission(&self) -> rosetta_adapter_support::ColdAdmission {
            ClaudeCodeAdapter.cold_admission()
        }

        fn normalizer_version(&self) -> u32 {
            ClaudeCodeAdapter.normalizer_version()
        }

        fn named_path(&self, relative_path: &str) -> Option<rosetta_adapter_support::NamedPath> {
            ClaudeCodeAdapter.named_path(relative_path)
        }

        fn project_take_in(&self) -> rosetta_adapter_support::ProjectTakeIn {
            rosetta_adapter_support::ProjectTakeIn::Names
        }

        fn folder_index_paths(&self, names: &[&str]) -> Vec<String> {
            names
                .iter()
                .filter(|name| {
                    name.strip_prefix("projects/")
                        .and_then(|rest| rest.split_once('/'))
                        .is_some_and(|(_, file)| file == INDEX)
                })
                .map(|name| (*name).to_owned())
                .collect()
        }

        fn folder_of_path(
            &self,
            relative_path: &str,
            index: &rosetta_adapter_support::FolderIndex,
        ) -> Option<String> {
            let dir = relative_path.strip_prefix("projects/")?.split('/').next()?;
            let bytes = index.get(&format!("projects/{dir}/{INDEX}"))?;
            let document: serde_json::Value = serde_json::from_slice(bytes).ok()?;
            document["folder"].as_str().map(str::to_owned)
        }

        fn html_artifact_hints(
            &self,
            ctx: &rosetta_adapter_support::NormalizeCtx,
            publication: &rosetta_core::html_artifacts::HtmlArtifactPublication,
            root: &str,
        ) -> rosetta_adapter_support::html_artifacts::CaptureHints {
            ClaudeCodeAdapter.html_artifact_hints(ctx, publication, root)
        }

        fn html_artifact_record(&self, record: &[u8], path: &str) -> Option<Vec<u8>> {
            ClaudeCodeAdapter.html_artifact_record(record, path)
        }

        fn init_state(&self) -> Option<Box<dyn std::any::Any + Send>> {
            ClaudeCodeAdapter.init_state()
        }

        fn checkpoint_state(
            &self,
            state: Option<&(dyn std::any::Any + Send)>,
        ) -> Result<Option<serde_json::Value>, String> {
            ClaudeCodeAdapter.checkpoint_state(state)
        }

        fn restore_state(
            &self,
            checkpoint: Option<&serde_json::Value>,
        ) -> Result<Option<Box<dyn std::any::Any + Send>>, String> {
            ClaudeCodeAdapter.restore_state(checkpoint)
        }

        fn skim(
            &self,
            stream_id: &str,
            stat: &rosetta_adapter_support::FileStat,
            head: &[u8],
            tail: &[u8],
        ) -> rosetta_adapter_support::SkimResult {
            ClaudeCodeAdapter.skim(stream_id, stat, head, tail)
        }

        fn wants_skim_fallback(
            &self,
            stream_id: &str,
            skim: &rosetta_adapter_support::SkimResult,
        ) -> bool {
            ClaudeCodeAdapter.wants_skim_fallback(stream_id, skim)
        }

        fn absorb_skim_fallback_record(
            &self,
            stream_id: &str,
            record: &[u8],
            skim: &mut rosetta_adapter_support::SkimResult,
        ) -> bool {
            ClaudeCodeAdapter.absorb_skim_fallback_record(stream_id, record, skim)
        }

        fn ingest_line(
            &self,
            ctx: &mut rosetta_adapter_support::NormalizeCtx,
            stream_id: &str,
            line: &[u8],
        ) -> rosetta_adapter_support::LineOutcome {
            ClaudeCodeAdapter.ingest_line(ctx, stream_id, line)
        }

        fn document_size_limit(&self, stream_id: &str, pipeline_limit: usize) -> usize {
            ClaudeCodeAdapter.document_size_limit(stream_id, pipeline_limit)
        }

        fn document_records(
            &self,
            stream_id: &str,
            native_session_id: &str,
            document: &[u8],
        ) -> Vec<Vec<u8>> {
            ClaudeCodeAdapter.document_records(stream_id, native_session_id, document)
        }
    }

    /// An interrupted build of one Claude Code root (the kind's own, under a
    /// temporary home), whose ledger is store `alpha`'s, as a resume finds it.
    struct Interrupted {
        home: tempfile::TempDir,
        root: std::path::PathBuf,
        db: std::path::PathBuf,
        runtime: RuntimeRow,
        /// Claude Code, or [`Indexed`] (its names, folders by an index file).
        adapter: &'static dyn AgentAdapter,
    }

    impl Interrupted {
        fn new() -> Self {
            Self::of(&ClaudeCodeAdapter)
        }

        fn of(adapter: &'static dyn AgentAdapter) -> Self {
            let home = tempfile::tempdir().unwrap();
            let root = home.path().join(".claude");
            let db = home.path().join("rosetta.db");
            Self {
                home,
                root,
                db,
                runtime: crate::runtime_ledger::layout_runtime(&ClaudeCodeAdapter),
                adapter,
            }
        }

        fn ledgers(&self) -> std::path::PathBuf {
            crate::stores::paths::StorePaths::of(&self.db, STORE).ledger
        }

        fn ledger_dir(&self) -> std::path::PathBuf {
            crate::runtime_ledger::ledger_dir(&self.ledgers(), &self.runtime)
        }

        /// The fixture's transcript at `native`'s name, its content naming
        /// session `content` (a byte copy of the fixture when that is the
        /// fixture's own id).
        fn write(&self, native: &str, content: &str) -> String {
            let relative = format!("projects/{PROJECT}/{native}.jsonl");
            let path = self.root.join(&relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, fixture().replace(CHOSEN, content)).unwrap();
            relative
        }

        /// A pass that takes in `sessions` alone, or a plain pass.
        fn options(&self, sessions: Option<&[&str]>) -> IngestOptions {
            self.options_by(sessions.map(|sessions| (sessions, &[][..])))
        }

        /// A pass that takes in `sessions` and the sessions of `projects`
        /// (working folders), or a plain pass.
        fn options_by(&self, chosen: Option<(&[&str], &[&str])>) -> IngestOptions {
            use rosetta_pipeline::{EffectiveSelection, FilterSet, Selections, SourceFilters};
            let selections = chosen.map(|(sessions, projects)| {
                let selection = EffectiveSelection {
                    own: SourceFilters {
                        include: Some(FilterSet {
                            projects: rosetta_pipeline::CwdExclusions::new(
                                projects.iter().map(|folder| (*folder).to_owned()),
                            )
                            .unwrap(),
                            sessions: sessions.iter().map(|id| (*id).to_owned()).collect(),
                        }),
                        exclude: FilterSet::default(),
                    },
                    shadowed_by: Vec::new(),
                    root_read_whole: false,
                };
                Arc::new(
                    [(self.runtime.id.clone(), Arc::new(selection))]
                        .into_iter()
                        .collect::<Selections>(),
                )
            });
            IngestOptions {
                audit_files_per_run: 0,
                selections,
                ..IngestOptions::default()
            }
        }

        /// The build that was interrupted: a plain pass's metadata over every
        /// file, the sources at `sealed` read to their end and sealed, and the
        /// one at `raw_only` captured whole at generation 1 and never sealed.
        fn capture(&self, sealed: &[&str], raw_only: &str) {
            self.capture_under(&self.options(None), sealed, raw_only);
        }

        /// [`Self::capture`] by a pass under `opts`, which picks `raw_only`.
        fn capture_under(&self, opts: &IngestOptions, sealed: &[&str], raw_only: &str) {
            let mut ledger =
                crate::runtime_ledger::open_runtime_ledger(&self.ledgers(), &self.runtime).unwrap();
            let mut store = Store::open_in_memory().unwrap();
            let instrument = Instrument::new();
            let (_, files) = rosetta_pipeline::meta_ingest_into(
                self.adapter,
                &self.runtime,
                &self.root,
                &mut store,
                opts,
                &instrument,
                Some(&mut ledger),
            )
            .unwrap();
            let read: Vec<SessionFile> = files
                .iter()
                .filter(|file| sealed.contains(&file.relative_path.as_str()))
                .cloned()
                .collect();
            assert_eq!(read.len(), sealed.len());
            rosetta_pipeline::stream_backfill_into(
                self.adapter,
                &self.runtime,
                &self.root,
                &mut store,
                &read,
                opts,
                &instrument,
                Some(&mut ledger),
            )
            .unwrap();
            let file = files
                .iter()
                .find(|file| file.relative_path == raw_only)
                .unwrap();
            let source = SourceDef {
                ledger_only: false,
                relative_path: file.relative_path.clone(),
                stream_id: file.stream_id.clone(),
                session_id: file.session_id.clone(),
                native_session_id: file.native_session_id.clone(),
                agent_version: None,
            };
            let bytes = std::fs::read(self.root.join(raw_only)).unwrap();
            let mut records = Vec::new();
            let mut offset = 0_u64;
            for line in bytes.split_inclusive(|byte| *byte == b'\n') {
                let record = line.strip_suffix(b"\n").unwrap_or(line);
                if !record.is_empty() {
                    records.push((offset, record.to_vec()));
                }
                offset += line.len() as u64;
            }
            ledger.append_raw(&source, 1, records).unwrap();
            ledger.flush().unwrap();
        }

        /// The resume: the staged ledger replayed into a fresh projection,
        /// then a pass under `opts`, then the interrupted sources settled.
        fn resume(&self, opts: &IngestOptions) -> Resumed {
            let mut store = Store::open_in_memory().unwrap();
            let instrument = Instrument::new();
            let report = rosetta_pipeline::rebuild_runtime_with_options(
                self.adapter,
                &self.runtime,
                &self.ledger_dir(),
                &mut store,
                &instrument,
                rosetta_pipeline::RebuildOptions {
                    flush_reconciliation: false,
                    withhold_session_health: true,
                    ..rosetta_pipeline::RebuildOptions::default()
                },
            )
            .unwrap();
            let mut withheld = WithheldReadiness::default();
            withheld.replayed(report.session_health.clone());
            let before = Facts::of(&store, &report.unsealed_sources);
            let mut ledger =
                crate::runtime_ledger::open_runtime_ledger(&self.ledgers(), &self.runtime).unwrap();
            let (meta, roster) = rosetta_pipeline::meta_ingest_into(
                self.adapter,
                &self.runtime,
                &self.root,
                &mut store,
                opts,
                &instrument,
                Some(&mut ledger),
            )
            .unwrap();
            let missing = settle_interrupted_sources(
                "claude-code",
                self.adapter,
                &self.runtime,
                &self.ledger_dir(),
                &mut store,
                &mut ledger,
                &report.unsealed_sources,
                &roster,
                &meta,
                opts,
                &instrument,
                &mut withheld,
            )
            .unwrap();
            ledger.flush().unwrap();
            let after = Facts::of(&store, &report.unsealed_sources);
            Resumed {
                missing,
                files_missing: instrument.get(Metric::FilesMissing),
                held_streaming: withheld.missing.clone(),
                before,
                after,
                store,
            }
        }

        /// Whether the ledger seals `path` at any generation.
        fn sealed(&self, path: &str) -> bool {
            rosetta_capture::scan_ledger(&self.ledger_dir())
                .unwrap()
                .entries
                .iter()
                .any(|entry| {
                    matches!(
                        entry,
                        rosetta_capture::LedgerEntry::GenerationComplete { source, .. }
                            if source.relative_path == path
                    )
                })
        }
    }

    /// What a resume left of each interrupted source's session.
    #[derive(Debug, PartialEq)]
    struct Facts {
        /// Per unsealed path: its session's readiness, and its message ids.
        sessions: BTreeMap<String, (Option<String>, Vec<String>)>,
    }

    impl Facts {
        fn of(store: &Store, unsealed: &BTreeMap<String, (u64, SourceDef)>) -> Self {
            let sessions = unsealed
                .iter()
                .map(|(path, (_, source))| {
                    let state = store
                        .conn()
                        .query_row(
                            "SELECT stream_state FROM session WHERE id = ?1",
                            [&source.session_id],
                            |row| row.get(0),
                        )
                        .ok();
                    let mut statement = store
                        .conn()
                        .prepare("SELECT timeline_id FROM message WHERE session_id = ?1 ORDER BY timeline_id")
                        .unwrap();
                    let messages = statement
                        .query_map([&source.session_id], |row| row.get(0))
                        .unwrap()
                        .collect::<Result<Vec<String>, _>>()
                        .unwrap();
                    (path.clone(), (state, messages))
                })
                .collect();
            Self { sessions }
        }
    }

    struct Resumed {
        missing: usize,
        files_missing: u64,
        held_streaming: BTreeSet<String>,
        before: Facts,
        after: Facts,
        store: Store,
    }

    /// What the retired branch leaves of an interrupted source the pass did
    /// not read: not counted missing, nothing of it sealed, its session's
    /// rows and readiness what replay left, and its cursor the reserved
    /// generation and nothing else.
    fn assert_left_as_it_was(run: &Interrupted, resumed: &Resumed, path: &str, session: &str) {
        assert_eq!(resumed.missing, 0);
        assert_eq!(resumed.files_missing, 0);
        assert!(
            !resumed.held_streaming.contains(session),
            "{:?}",
            resumed.held_streaming
        );
        assert!(!run.sealed(path), "the retired prefix stays unsealed");
        assert_eq!(resumed.after, resumed.before);
        let cursor =
            rosetta_store::queries::cursor_state(resumed.store.conn(), &run.runtime.id, path)
                .unwrap()
                .expect("the reservation leaves a cursor row");
        assert_eq!(cursor.active_generation, 0);
        let checkpoint = rosetta_pipeline::PipeCheckpoint::decode(&cursor.checkpoint).unwrap();
        let mut reserved = rosetta_pipeline::PipeCheckpoint::fresh(
            session,
            &checkpoint.stream_id,
            ClaudeCodeAdapter.normalizer_version(),
        );
        reserved.source_generation = 1;
        assert_eq!(checkpoint, reserved);
    }

    /// Case 1. A held session the resuming pass no longer takes in (its
    /// selection names another session now): its interrupted first capture is
    /// on disk, not in the roster, and the pass did not consider it. It is
    /// retired, not closed as vanished.
    #[test]
    fn a_resume_retires_the_capture_of_a_held_session_its_pass_no_longer_takes_in() {
        let run = Interrupted::new();
        let chosen = run.write(CHOSEN, CHOSEN);
        let other = run.write(OTHER, OTHER);
        run.capture(&[&chosen], &other);

        let resumed = run.resume(&run.options(Some(&[CHOSEN])));
        let session = rosetta_core::ids::session_id(&run.runtime.id, OTHER);
        assert_left_as_it_was(&run, &resumed, &other, &session);
        // Its session is still held, as replay left it.
        assert!(resumed.after.sessions[&other].0.is_some());
    }

    /// Case 1, by folder. A session the interrupted pass took in by its
    /// project folder, which an index file names; at the resume that file is
    /// over the bound a pass reads an index file within, so the folder clause
    /// is skipped and the session is not picked, while the pass still opens
    /// the session it takes in by id. Its interrupted first capture is on
    /// disk, not in the roster, and not considered: it is retired, not closed
    /// as vanished.
    #[test]
    fn a_resume_retires_the_capture_of_a_session_its_pass_no_longer_picks_by_folder() {
        let run = Interrupted::of(&INDEXED);
        let chosen = run.write(CHOSEN, CHOSEN);
        let other = run.write(OTHER, OTHER);
        let index = run.root.join(format!("projects/{PROJECT}/{INDEX}"));
        std::fs::write(&index, serde_json::json!({ "folder": FOLDER }).to_string()).unwrap();
        let opts = run.options_by(Some((&[CHOSEN], &[FOLDER])));
        // The interrupted pass picks the other session by its folder alone
        // (`capture_under` finds it among the files the pass picked).
        run.capture_under(&opts, &[&chosen], &other);

        // One byte over the 4 MiB an index file is read within.
        let padding = " ".repeat(4 * 1024 * 1024);
        std::fs::write(
            &index,
            serde_json::json!({ "folder": FOLDER, "padding": padding }).to_string(),
        )
        .unwrap();
        let resumed = run.resume(&opts);
        let session = rosetta_core::ids::session_id(&run.runtime.id, OTHER);
        assert_left_as_it_was(&run, &resumed, &other, &session);
        assert!(resumed.after.sessions[&other].0.is_some());
    }

    /// Case 2. A byte copy of a chosen session's transcript under another
    /// session's name, whose first capture was the interrupted one: the
    /// resuming pass picks it by its name, refuses it (its content names the
    /// chosen session), and does not consider it. It is retired, and the
    /// chosen session is not held Streaming on its account.
    #[test]
    fn a_resume_retires_the_capture_of_a_copy_its_pass_refused() {
        let run = Interrupted::new();
        let chosen = run.write(CHOSEN, CHOSEN);
        let copy = run.write(OTHER, CHOSEN);
        run.capture(&[&chosen], &copy);

        let resumed = run.resume(&run.options(Some(&[CHOSEN, OTHER])));
        let session = rosetta_core::ids::session_id(&run.runtime.id, CHOSEN);
        assert_left_as_it_was(&run, &resumed, &copy, &session);
    }

    /// Case 3. The archive case 2 leaves (the chosen session sealed, the
    /// copy's capture raw-only and never sealed) rebuilds as a store, whether
    /// its record takes the two sessions in or everything (a plain pass).
    #[test]
    fn a_store_rebuilds_an_archive_whose_retired_capture_was_never_sealed() {
        let run = Interrupted::new();
        let chosen = run.write(CHOSEN, CHOSEN);
        let copy = run.write(OTHER, CHOSEN);
        run.capture(&[&chosen], &copy);
        let resumed = run.resume(&run.options(Some(&[CHOSEN, OTHER])));
        assert_eq!(resumed.missing, 0);
        let session = rosetta_core::ids::session_id(&run.runtime.id, CHOSEN);
        let messages = resumed.after.sessions[&copy].1.clone();
        assert!(!messages.is_empty());

        let record = |source: serde_json::Value| {
            crate::stores::parse(
                &serde_json::json!({
                    "format": 2,
                    "stores": [{ "name": STORE, "sources": [source] }],
                    "delete": [],
                })
                .to_string(),
                &run.home.path().join("record.json"),
                &crate::registry(),
                run.home.path(),
            )
            .unwrap()
        };
        for source in [
            serde_json::json!({ "kind": "claude-code" }),
            serde_json::json!({
                "kind": "claude-code",
                "include": { "sessions": [CHOSEN, OTHER] },
            }),
        ] {
            crate::stores::rebuild::rebuild_locked(
                &run.db,
                &record(source),
                STORE,
                None,
                &Instrument::new(),
            )
            .unwrap();
            let rebuilt =
                Store::open(&crate::stores::paths::StorePaths::of(&run.db, STORE).db).unwrap();
            let mut statement = rebuilt
                .conn()
                .prepare(
                    "SELECT timeline_id FROM message WHERE session_id = ?1 ORDER BY timeline_id",
                )
                .unwrap();
            let rebuilt_messages = statement
                .query_map([&session], |row| row.get(0))
                .unwrap()
                .collect::<Result<Vec<String>, _>>()
                .unwrap();
            assert_eq!(rebuilt_messages, messages);
            let cursor =
                rosetta_store::queries::cursor_state(rebuilt.conn(), &run.runtime.id, &copy)
                    .unwrap()
                    .expect("the rebuild reserves the retired generation again");
            assert_eq!(cursor.active_generation, 0);
            assert_eq!(
                rosetta_pipeline::PipeCheckpoint::decode(&cursor.checkpoint)
                    .unwrap()
                    .source_generation,
                1
            );
            assert!(!run.sealed(&copy));
        }
    }

    #[test]
    fn later_decisions_replace_earlier_ones_and_missing_sources_hold_streaming() {
        let mut withheld = WithheldReadiness::default();
        withheld.replayed(BTreeMap::from([
            ("a".to_string(), StreamState::Indexed),
            ("b".to_string(), StreamState::Indexed),
            ("c".to_string(), StreamState::Streaming),
        ]));
        withheld
            .caught_up()
            .insert("a".to_string(), StreamState::Streaming);
        withheld
            .caught_up()
            .insert("c".to_string(), StreamState::Indexed);
        withheld.missing.insert("b".to_string());
        withheld.missing.insert("d".to_string());
        assert_eq!(
            withheld.into_states(),
            [
                ("a".to_string(), StreamState::Streaming),
                ("b".to_string(), StreamState::Streaming),
                ("c".to_string(), StreamState::Indexed),
                ("d".to_string(), StreamState::Streaming),
            ]
        );
    }
}
