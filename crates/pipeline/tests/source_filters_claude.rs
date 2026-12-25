//! Claude Code under a source's filters: a pass that takes in chosen sessions
//! picks their files by name and opens no other session's.
//!
//! The sessions are the adapter's own ground-truth fixture (`tool-use`, Claude
//! Code 2.1.241) copied into a temporary root; a second session is the same
//! transcript with its session id rewritten. A subagent's transcript, its
//! sidecar and a workflow run's files are written in the shapes the adapter's
//! own tests use.
//!
//! "Never opened" is held by file modes: a file the pass must not open is mode
//! 000 for the length of the pass, so any open of it fails the pass.
#![cfg(unix)]

mod locked;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rosetta_adapter_claude_code::ClaudeCodeAdapter;
use rosetta_capture::{Ledger, LedgerEntry, scan_ledger};
use rosetta_core::rows::{ProjectRow, RuntimeRow, SessionRow, StreamState};
use rosetta_core::{IngestOp, ids};
use rosetta_pipeline::{
    CwdExclusions, EffectiveSelection, FilterSet, IngestOptions, Instrument, LedgerMetadata,
    MetaReport, PipelineError, Selections, SessionFile, SourceFilters, meta_ingest_into,
    stream_backfill_into,
};
use rosetta_store::{Store, queries};
use serde_json::{Value, json};

const KIND: &str = "claude-code";
const DATA_ROOT: &str = "~/.claude";

/// The fixture's session, its project folder and the working folder its
/// records carry.
const CHOSEN: &str = "13f3a252-bd0a-415b-a20b-d6d6b139aaa1";
const PROJECT: &str = "-private-tmp-rosetta-farm-tool-use-project";
const CWD: &str = "/private/tmp/rosetta-farm/tool-use/project";
/// The second session's id, written over the fixture's.
const OTHER: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";

fn fixture() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
        "../../groundtruth/claude-code/fixtures/2.1.241/tool-use/claude-config/projects/\
         {PROJECT}/{CHOSEN}.jsonl"
    ));
    std::fs::read_to_string(path).unwrap()
}

/// One Claude Code data root, written by the test.
struct World {
    _home: tempfile::TempDir,
    root: PathBuf,
    runtime: RuntimeRow,
}

impl World {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".claude");
        std::fs::create_dir_all(&root).unwrap();
        Self {
            _home: home,
            root,
            runtime: RuntimeRow {
                id: ids::runtime_id(KIND, DATA_ROOT),
                kind: KIND.into(),
                data_root: DATA_ROOT.into(),
                enabled: true,
                account: None,
                config: None,
                skills: None,
                versions_seen: None,
                discovered_at: 0,
                label: None,
                provenance: Default::default(),
            },
        }
    }

    fn id(&self, native: &str) -> String {
        ids::session_id(&self.runtime.id, native)
    }

    fn write(&self, relative: &str, bytes: &[u8]) {
        let path = self.root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn write_records(&self, relative: &str, records: &[Value]) {
        let mut bytes = Vec::new();
        for record in records {
            serde_json::to_writer(&mut bytes, record).unwrap();
            bytes.push(b'\n');
        }
        self.write(relative, &bytes);
    }

    /// The fixture's transcript as session `native`, at the path the agent
    /// gives it, in the fixture's working folder.
    fn transcript(&self, native: &str) -> String {
        self.transcript_in(native, CWD)
    }

    /// The fixture's transcript as session `native` that worked in `cwd`,
    /// under the project folder the agent names after it.
    fn transcript_in(&self, native: &str, cwd: &str) -> String {
        let relative = format!("projects/{}/{native}.jsonl", cwd.replace('/', "-"));
        self.write(
            &relative,
            fixture()
                .replace(CHOSEN, native)
                .replace(CWD, cwd)
                .as_bytes(),
        );
        relative
    }

    /// A subagent's transcript, in its root session's folder under `dir`.
    fn subagent(&self, root: &str, dir: &str, child: &str, body: &str) -> String {
        let relative = format!("projects/{PROJECT}/{root}/{dir}/agent-{child}.jsonl");
        let record = |kind: &str, uuid: String, parent: Option<String>, message: Value| {
            json!({
                "type": kind, "uuid": uuid, "parentUuid": parent,
                "sessionId": root, "agentId": child, "isSidechain": true,
                "timestamp": "2026-08-25T02:36:00.000Z", "version": "2.1.241",
                "cwd": CWD, "gitBranch": "HEAD", "userType": "external",
                "message": message,
            })
        };
        self.write_records(
            &relative,
            &[
                record(
                    "user",
                    format!("{child}-ask"),
                    None,
                    json!({"role": "user", "content": body}),
                ),
                record(
                    "assistant",
                    format!("{child}-answer"),
                    Some(format!("{child}-ask")),
                    json!({
                        "id": format!("msg-{child}"), "role": "assistant", "type": "message",
                        "model": "claude-opus-5",
                        "content": [{"type": "text", "text": format!("{body}, answered")}],
                        "stop_reason": "end_turn", "stop_sequence": null,
                    }),
                ),
            ],
        );
        relative
    }

    /// A subagent's sidecar beside its transcript.
    fn sidecar(&self, root: &str, dir: &str, child: &str, document: Value) -> String {
        let relative = format!("projects/{PROJECT}/{root}/{dir}/agent-{child}.meta.json");
        self.write(&relative, document.to_string().as_bytes());
        relative
    }

    /// A workflow run's snapshot and its journal, which name `worker`.
    fn workflow(&self, root: &str, run: &str, worker: &str) -> (String, String) {
        let snapshot = format!("projects/{PROJECT}/{root}/workflows/{run}.json");
        self.write(
            &snapshot,
            json!({
                "runId": run, "status": "completed", "workflowName": "Review",
                "startTime": 1_787_625_360_000_u64, "timestamp": "2026-08-25T02:36:01.000Z",
            })
            .to_string()
            .as_bytes(),
        );
        let journal = format!("projects/{PROJECT}/{root}/subagents/workflows/{run}/journal.jsonl");
        self.write_records(
            &journal,
            &[json!({"type": "started", "key": "reader", "agentId": worker})],
        );
        (snapshot, journal)
    }

    fn options(&self, selection: EffectiveSelection) -> IngestOptions {
        IngestOptions {
            audit_files_per_run: 0,
            selections: Some(Arc::new(
                [(self.runtime.id.clone(), Arc::new(selection))]
                    .into_iter()
                    .collect::<Selections>(),
            )),
            ..IngestOptions::default()
        }
    }
}

fn plain() -> IngestOptions {
    IngestOptions {
        audit_files_per_run: 0,
        ..IngestOptions::default()
    }
}

fn filter(projects: &[&str], sessions: &[&str]) -> FilterSet {
    FilterSet {
        projects: CwdExclusions::new(projects.iter().map(|path| (*path).to_owned())).unwrap(),
        sessions: sessions.iter().map(|id| (*id).to_owned()).collect(),
    }
}

/// A source alone in its record that takes in these projects and sessions.
fn taking_in(projects: &[&str], sessions: &[&str]) -> EffectiveSelection {
    EffectiveSelection {
        own: SourceFilters {
            include: Some(filter(projects, sessions)),
            exclude: FilterSet::default(),
        },
        shadowed_by: Vec::new(),
        root_read_whole: false,
    }
}

/// One projection and one ledger reading a [`World`].
struct Run {
    _dir: tempfile::TempDir,
    ledger_dir: PathBuf,
    ledger: Ledger,
    store: Store,
    instrument: Instrument,
}

impl Run {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ledger_dir = dir.path().join("ledger");
        Self {
            ledger: Ledger::open(&ledger_dir).unwrap(),
            _dir: dir,
            ledger_dir,
            store: Store::open_in_memory().unwrap(),
            instrument: Instrument::new(),
        }
    }

    fn meta(
        &mut self,
        world: &World,
        opts: &IngestOptions,
    ) -> Result<(MetaReport, Vec<SessionFile>), PipelineError> {
        let met = meta_ingest_into(
            &ClaudeCodeAdapter,
            &world.runtime,
            &world.root,
            &mut self.store,
            opts,
            &self.instrument,
            Some(&mut self.ledger),
        )?;
        locked::none_met(&self.instrument)?;
        Ok(met)
    }

    /// The metadata phase, then every source it rostered read to its end.
    fn ingest(
        &mut self,
        world: &World,
        opts: &IngestOptions,
    ) -> Result<(MetaReport, Vec<SessionFile>), PipelineError> {
        let (report, files) = self.meta(world, opts)?;
        stream_backfill_into(
            &ClaudeCodeAdapter,
            &world.runtime,
            &world.root,
            &mut self.store,
            &files,
            opts,
            &self.instrument,
            Some(&mut self.ledger),
        )?;
        locked::none_met(&self.instrument)?;
        self.ledger.flush()?;
        Ok((report, files))
    }

    fn natives(&self) -> Vec<String> {
        let mut natives: Vec<_> = queries::all_sessions(self.store.conn())
            .unwrap()
            .into_iter()
            .map(|row| row.native_session_id)
            .collect();
        natives.sort();
        natives
    }

    fn row(&self, session_id: &str) -> SessionRow {
        queries::session(self.store.conn(), session_id)
            .unwrap()
            .unwrap()
    }

    fn message_ids(&self, session_id: &str) -> Vec<String> {
        self.store
            .conn()
            .prepare("SELECT timeline_id FROM message WHERE session_id = ?1 ORDER BY ordinal")
            .unwrap()
            .query_map([session_id], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// Everything the ledger holds, rendered: raw records with their paths,
    /// and each metadata batch as it was journaled.
    fn ledger_text(&self) -> String {
        scan_ledger(&self.ledger_dir)
            .unwrap()
            .entries
            .into_iter()
            .map(|entry| match entry {
                LedgerEntry::Raw {
                    source, payload, ..
                } => format!(
                    "raw {} {}",
                    source.relative_path,
                    String::from_utf8_lossy(&payload)
                ),
                LedgerEntry::Meta { payload, .. } => format!("meta {payload}"),
                other => format!("{other:?}"),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The native id of every session a journaled metadata batch names.
    fn journaled_sessions(&self) -> BTreeSet<String> {
        let mut natives = BTreeSet::new();
        for entry in scan_ledger(&self.ledger_dir).unwrap().entries {
            if let LedgerEntry::Meta { payload, .. } = entry {
                for op in LedgerMetadata::decode(&payload).unwrap().ops {
                    if let IngestOp::SessionMeta(row) = op {
                        natives.insert(row.native_session_id);
                    }
                }
            }
        }
        natives
    }

    /// The ids a whole read and a selected read must agree on for one
    /// session: its runtime's, its own row (session and project ids among
    /// it), its project's row, and its messages'.
    fn identity(
        &self,
        session_id: &str,
    ) -> (Vec<String>, SessionRow, Option<ProjectRow>, Vec<String>) {
        let conn = self.store.conn();
        let row = self.row(session_id);
        let project = queries::all_projects(conn)
            .unwrap()
            .into_iter()
            .find(|project| Some(&project.id) == row.project_id.as_ref());
        (
            queries::all_runtimes(conn)
                .unwrap()
                .into_iter()
                .map(|runtime| runtime.id)
                .collect(),
            row,
            project,
            self.message_ids(session_id),
        )
    }
}

/// Files made unreadable for as long as this lives. Any open of one fails.
struct Locked {
    paths: Vec<PathBuf>,
    /// Whether mode 000 keeps this user out. A superuser opens such files,
    /// and then the contrast proves nothing.
    enforced: bool,
}

impl Locked {
    fn new(root: &Path, relative: &[&str]) -> Self {
        let paths: Vec<PathBuf> = relative.iter().map(|path| root.join(path)).collect();
        for path in &paths {
            set_mode(path, 0o000);
        }
        let enforced = paths
            .first()
            .is_none_or(|path| std::fs::File::open(path).is_err());
        Self { paths, enforced }
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        for path in &self.paths {
            set_mode(path, 0o644);
        }
    }
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// The control of every "never opened" proof: a pass with no selection reads
/// the whole root, and so fails on the first file it cannot open.
fn a_whole_read_fails(world: &World, locked: &Locked) {
    if locked.enforced {
        assert!(
            Run::new().meta(world, &plain()).is_err(),
            "a whole read opens the locked files"
        );
    }
}

/// The files the pass rostered sources from: a document's member is
/// rostered as `<path>#<native id>`, and counts as its file.
fn files_of(files: &[SessionFile]) -> BTreeSet<&str> {
    files
        .iter()
        .map(|file| {
            file.relative_path
                .split_once('#')
                .map_or(file.relative_path.as_str(), |(path, _)| path)
        })
        .collect()
}

fn set(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|path| (*path).to_owned()).collect()
}

fn owned(files: BTreeSet<&str>) -> BTreeSet<String> {
    files.into_iter().map(str::to_owned).collect()
}

fn natives(ids: &[&str]) -> Vec<String> {
    let mut natives: Vec<String> = ids.iter().map(|id| (*id).to_owned()).collect();
    natives.sort();
    natives
}

#[test]
fn one_of_two_sessions_is_read_alone_and_keeps_a_whole_reads_ids() {
    let world = World::new();
    let chosen = world.transcript(CHOSEN);
    let other = world.transcript(OTHER);
    let locked = Locked::new(&world.root, &[&other]);
    a_whole_read_fails(&world, &locked);

    let mut picked = Run::new();
    let opts = world.options(taking_in(&[], &[CHOSEN]));
    let (report, files) = picked.ingest(&world, &opts).unwrap();
    drop(locked);

    assert_eq!(owned(files_of(&files)), set(&[&chosen]));
    assert_eq!((report.files_matched, report.files_skimmed), (1, 1));
    assert_eq!(
        report.selected,
        BTreeMap::from([(CHOSEN.to_owned(), world.id(CHOSEN))])
    );
    assert!(report.excluded_sessions.is_empty());
    assert_eq!((report.files_mismatched, report.sessions_not_found), (0, 0));
    assert!(report.selection_notes(KIND).is_empty());

    // The store and the ledger hold nothing of the other session.
    assert_eq!(picked.natives(), natives(&[CHOSEN]));
    assert_eq!(picked.journaled_sessions(), set(&[CHOSEN]));
    let text = picked.ledger_text();
    assert!(text.contains("rosetta-mock"));
    assert!(!text.contains(OTHER));
    assert!(
        queries::cursor_state(picked.store.conn(), &world.runtime.id, &other)
            .unwrap()
            .is_none()
    );

    // Its ids are those of a whole read into a fresh store.
    let mut whole = Run::new();
    whole.ingest(&world, &plain()).unwrap();
    assert_eq!(whole.natives(), natives(&[CHOSEN, OTHER]));
    let id = world.id(CHOSEN);
    let before = picked.identity(&id);
    assert_eq!(before, whole.identity(&id));
    assert!(before.2.is_some(), "the session has a project");
    assert!(!before.3.is_empty(), "and messages");
    assert_eq!(before.1.stream_state, StreamState::Indexed);
}

#[test]
fn a_taken_in_session_brings_its_subagents_and_workflow_runs_and_no_other_tree() {
    let world = World::new();
    let root = world.transcript(CHOSEN);
    let kid = world.subagent(CHOSEN, "subagents", "kid", "kid body");
    let kid_sidecar = world.sidecar(CHOSEN, "subagents", "kid", json!({"agentType": "Explore"}));
    let (snapshot, journal) = world.workflow(CHOSEN, "wf_review", "worker");
    let worker = world.subagent(
        CHOSEN,
        "subagents/workflows/wf_review",
        "worker",
        "worker body",
    );
    // Another tree, not taken in, whose subagent is named on its own.
    let other = world.transcript(OTHER);
    let other_kid = world.subagent(OTHER, "subagents/task", "other-kid", "other kid body");
    let other_sidecar = world.sidecar(
        OTHER,
        "subagents/task",
        "other-kid",
        json!({"agentType": "Explore"}),
    );
    let locked = Locked::new(&world.root, &[&other, &other_kid, &other_sidecar]);
    a_whole_read_fails(&world, &locked);

    let mut run = Run::new();
    // A child goes where its root goes: naming one whose root is not taken in
    // opens nothing of that tree.
    let opts = world.options(taking_in(&[], &[CHOSEN, "other-kid"]));
    let (report, files) = run.ingest(&world, &opts).unwrap();
    drop(locked);

    assert_eq!(
        owned(files_of(&files)),
        set(&[&root, &kid, &kid_sidecar, &snapshot, &journal, &worker])
    );
    assert_eq!(run.natives(), natives(&[CHOSEN, "kid", "worker"]));
    assert_eq!(
        report.selected,
        BTreeMap::from([(CHOSEN.to_owned(), world.id(CHOSEN))])
    );
    assert!(report.excluded_sessions.is_empty());
    assert_eq!(report.files_mismatched, 0);
    assert_eq!(report.sessions_not_found, 1);
    for child in ["kid", "worker"] {
        let row = run.row(&world.id(child));
        assert_eq!(row.parent_session_id, Some(world.id(CHOSEN)), "{child}");
        assert_eq!(row.root_session_id, world.id(CHOSEN), "{child}");
    }
    let text = run.ledger_text();
    assert!(text.contains("kid body") && text.contains("worker body"));
    assert!(!text.contains("other kid body") && !text.contains(OTHER));

    // The child's ids are those of a whole read.
    let mut whole = Run::new();
    whole.ingest(&world, &plain()).unwrap();
    let id = world.id("kid");
    assert_eq!(run.identity(&id), whole.identity(&id));
}

#[test]
fn a_byte_copy_of_a_chosen_sessions_transcript_under_another_name_is_refused_alone() {
    let world = World::new();
    let chosen = world.transcript(CHOSEN);
    // What a whole read makes of the session, before any copy exists.
    let mut whole = Run::new();
    whole.ingest(&world, &plain()).unwrap();
    // A byte copy of its transcript under a name that gives another session:
    // a backup, or a copy made by hand.
    let copy = format!("projects/{PROJECT}/{OTHER}.jsonl");
    std::fs::copy(world.root.join(&chosen), world.root.join(&copy)).unwrap();

    let mut run = Run::new();
    // Both names are taken in, so the copy is picked by its own name.
    let opts = world.options(taking_in(&[], &[CHOSEN, OTHER]));
    let (report, files) = run.ingest(&world, &opts).unwrap();

    // The copy is refused and counted, and nothing of it is kept.
    assert_eq!(report.files_skimmed, 2);
    assert_eq!(report.files_mismatched, 1);
    assert_eq!(
        report.selection_notes(KIND),
        ["claude-code: 1 files picked by name did not match their content; not read"]
    );
    assert_eq!(owned(files_of(&files)), set(&[&chosen]));
    assert!(
        queries::cursor_state(run.store.conn(), &world.runtime.id, &copy)
            .unwrap()
            .is_none()
    );
    assert!(!run.ledger_text().contains(&copy));
    // The session it copies keeps its own transcript: it is withheld from
    // nothing, and is what a whole read makes of it.
    assert!(report.excluded_sessions.is_empty());
    assert_eq!(report.sessions_not_found, 0);
    assert_eq!(
        report.selected,
        BTreeMap::from([(CHOSEN.to_owned(), world.id(CHOSEN))])
    );
    assert_eq!(run.natives(), natives(&[CHOSEN]));
    let id = world.id(CHOSEN);
    assert_eq!(run.identity(&id), whole.identity(&id));
}

#[test]
fn a_take_in_by_project_applies_only_where_the_whole_root_is_read() {
    let world = World::new();
    let here = world.transcript_in(CHOSEN, CWD);
    let elsewhere = world.transcript_in(OTHER, "/private/tmp/rosetta-farm/elsewhere");

    // Alone, a project opens nothing: the agent's folder names cannot be read
    // back, and the pass says so.
    let locked = Locked::new(&world.root, &[&here, &elsewhere]);
    a_whole_read_fails(&world, &locked);
    let mut run = Run::new();
    let (report, files) = run
        .ingest(&world, &world.options(taking_in(&[CWD], &[])))
        .unwrap();
    assert!(files.is_empty());
    assert_eq!(report.files_skimmed, 0);
    assert!(report.project_clause_skipped);
    assert_eq!(
        report.selection_notes(KIND),
        [
            "claude-code: folders are not named by this agent; a take-in by project applies \
             only while its whole folder is read; sessions only"
        ]
    );
    assert!(run.natives().is_empty());
    drop(locked);

    // Beside a session, the session alone is read.
    let locked = Locked::new(&world.root, &[&here]);
    let mut run = Run::new();
    let (report, files) = run
        .ingest(&world, &world.options(taking_in(&[CWD], &[OTHER])))
        .unwrap();
    drop(locked);
    assert_eq!(owned(files_of(&files)), set(&[&elsewhere]));
    assert!(report.project_clause_skipped);
    assert_eq!(run.natives(), natives(&[OTHER]));

    // Where another source reads the root whole, the project applies on the
    // working folder each transcript records.
    let mut selection = taking_in(&[CWD], &[]);
    selection.root_read_whole = true;
    let mut run = Run::new();
    let (report, _) = run.ingest(&world, &world.options(selection)).unwrap();
    assert!(!report.project_clause_skipped);
    assert!(report.selection_notes(KIND).is_empty());
    assert_eq!(
        report.selected,
        BTreeMap::from([(CHOSEN.to_owned(), world.id(CHOSEN))])
    );
    assert_eq!(report.excluded_sessions, BTreeSet::from([world.id(OTHER)]));
    assert_eq!(run.natives(), natives(&[CHOSEN]));
    assert!(!run.ledger_text().contains(OTHER));
}

/// The pruned-parent case. A teammate's sidecar names as its parent another
/// subagent whose own files are gone (the agent prunes old transcripts).
/// Select judges a session on its root by this pass's rows, then the store's,
/// and never by what the names taught the pick. Here the content itself links
/// the missing parent to the root: the sidecar sits in the root's folder and
/// says so, and every record of the teammate's transcript carries the root's
/// id. So the teammate is judged on the taken-in root and kept, as a whole
/// read keeps it. The closed side (a child judged on a parent no row links to
/// a root, and withheld) is not reached by this agent's layout.
#[test]
fn a_child_whose_parents_files_are_gone_is_judged_on_the_root_its_own_content_names() {
    let world = World::new();
    let root = world.transcript(CHOSEN);
    let member = world.subagent(CHOSEN, "subagents", "member", "member body");
    let sidecar = world.sidecar(
        CHOSEN,
        "subagents",
        "member",
        json!({
            "agentType": "general-purpose", "taskKind": "in_process_teammate",
            "teamName": "crew", "name": "member", "parentAgentId": "gone-worker",
        }),
    );

    let mut run = Run::new();
    let opts = world.options(taking_in(&[], &[CHOSEN]));
    let (report, files) = run.ingest(&world, &opts).unwrap();

    assert_eq!(owned(files_of(&files)), set(&[&root, &member, &sidecar]));
    assert!(report.excluded_sessions.is_empty());
    assert_eq!(report.files_mismatched, 0);
    let row = run.row(&world.id("member"));
    assert_eq!(row.parent_session_id, Some(world.id("gone-worker")));
    assert_eq!(row.root_session_id, world.id(CHOSEN));
    // The parent stands only as the place the row's link points to.
    let parent = run.row(&world.id("gone-worker"));
    assert_eq!(parent.root_session_id, world.id(CHOSEN));
    assert!(run.ledger_text().contains("member body"));

    // A whole read makes the same of it.
    let mut whole = Run::new();
    whole.ingest(&world, &plain()).unwrap();
    assert_eq!(run.natives(), whole.natives());
    let id = world.id("member");
    assert_eq!(run.identity(&id), whole.identity(&id));
}
