//! Grok Build under a source's filters: a pass that takes in chosen sessions,
//! or chosen working folders, picks their files by name and opens no other
//! session's.
//!
//! The conversations are the adapter's own ground-truth fixture (`tool-use`,
//! Grok Build 1.0.5) copied into a temporary root; a second session is the
//! same conversation with its session id rewritten, and each session's
//! summary names the folder it is written under. A subagent's record is
//! written in the shape the adapter's own tests use.
//!
//! "Never opened" is held by file modes: a file the pass must not open is mode
//! 000 for the length of the pass, so any open of it fails the pass.
#![cfg(unix)]

mod locked;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rosetta_adapter_grok::GrokAdapter;
use rosetta_capture::{Ledger, LedgerEntry, scan_ledger};
use rosetta_core::rows::{ProjectRow, RuntimeRow, SessionRow, StreamState};
use rosetta_core::{IngestOp, ids};
use rosetta_pipeline::{
    CwdExclusions, EffectiveSelection, FilterSet, IngestOptions, Instrument, LedgerMetadata,
    MetaReport, PipelineError, Selections, SessionFile, SourceFilters, meta_ingest_into,
    stream_backfill_into,
};
use rosetta_store::{Store, queries};
use serde_json::json;

const KIND: &str = "grok";
const DATA_ROOT: &str = "~/.grok";

/// The fixture's session and the folder it was written under.
const CHOSEN: &str = "01a03752-db6d-7210-a3d4-672b775ae289";
const FIXTURE_FOLDER: &str = "%2Fprivate%2Ftmp%2Frosetta-farm%2Ftool-use%2Fproject";
/// The second session's id, written over the fixture's.
const OTHER: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";
/// The working folder the tests' sessions ran in.
const APP: &str = "/w/app";

fn fixture(file: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
        "../../groundtruth/grok/fixtures/1.0.5/tool-use/grok-home/sessions/\
         {FIXTURE_FOLDER}/{CHOSEN}/{file}"
    ));
    std::fs::read_to_string(path).unwrap()
}

/// A working folder as Grok names it: percent-encoded.
fn encoded(cwd: &str) -> String {
    cwd.replace('%', "%25").replace('/', "%2F")
}

/// One Grok data root, written by the test.
struct World {
    _home: tempfile::TempDir,
    root: PathBuf,
    runtime: RuntimeRow,
}

impl World {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".grok");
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

    /// The fixture's conversation and summary as session `native`, under the
    /// folder `folder` names, its summary saying it ran in `cwd` (and under
    /// `parent`, for a subagent). Returns the two paths.
    fn session_at(
        &self,
        native: &str,
        folder: &str,
        cwd: &str,
        parent: Option<&str>,
    ) -> [String; 2] {
        let dir = format!("sessions/{folder}/{native}");
        let updates = format!("{dir}/updates.jsonl");
        self.write(
            &updates,
            fixture("updates.jsonl").replace(CHOSEN, native).as_bytes(),
        );
        let mut summary: serde_json::Value =
            serde_json::from_str(&fixture("summary.json").replace(CHOSEN, native)).unwrap();
        summary["info"]["cwd"] = json!(cwd);
        if let Some(parent) = parent {
            summary["parent_session_id"] = json!(parent);
        }
        let summary_path = format!("{dir}/summary.json");
        self.write(&summary_path, summary.to_string().as_bytes());
        [updates, summary_path]
    }

    /// A session that ran in `cwd`, under the folder Grok names after it.
    fn session(&self, native: &str, cwd: &str) -> [String; 2] {
        self.session_at(native, &encoded(cwd), cwd, None)
    }

    /// A subagent's record in its parent's folder (the parent ran in `cwd`).
    fn subagent_record(&self, cwd: &str, parent: &str, child: &str, child_cwd: &str) -> String {
        let relative = format!(
            "sessions/{}/{parent}/subagents/{child}/meta.json",
            encoded(cwd)
        );
        self.write(
            &relative,
            json!({
                "child_session_id": child, "parent_session_id": parent,
                "child_cwd": child_cwd, "started_at": "2026-08-25T05:09:40Z",
                "completed_at": "2026-08-25T05:10:00Z", "status": "completed",
            })
            .to_string()
            .as_bytes(),
        );
        relative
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

/// A source alone in its record that takes in these projects and sessions,
/// and leaves out these folders.
fn taking_in_leaving_out(
    projects: &[&str],
    sessions: &[&str],
    left_out: &[&str],
) -> EffectiveSelection {
    EffectiveSelection {
        own: SourceFilters {
            include: Some(filter(projects, sessions)),
            exclude: filter(left_out, &[]),
        },
        shadowed_by: Vec::new(),
        root_read_whole: false,
    }
}

fn taking_in(projects: &[&str], sessions: &[&str]) -> EffectiveSelection {
    taking_in_leaving_out(projects, sessions, &[])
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
            &GrokAdapter,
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
            &GrokAdapter,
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
fn files_of(files: &[SessionFile]) -> BTreeSet<String> {
    files
        .iter()
        .map(|file| {
            file.relative_path
                .split_once('#')
                .map_or(file.relative_path.as_str(), |(path, _)| path)
                .to_owned()
        })
        .collect()
}

fn set<'a>(paths: impl IntoIterator<Item = &'a String>) -> BTreeSet<String> {
    paths.into_iter().cloned().collect()
}

fn natives(ids: &[&str]) -> Vec<String> {
    let mut natives: Vec<String> = ids.iter().map(|id| (*id).to_owned()).collect();
    natives.sort();
    natives
}

fn locked_paths(groups: &[&[String]]) -> Vec<String> {
    groups
        .iter()
        .flat_map(|group| group.iter().cloned())
        .collect()
}

#[test]
fn one_of_two_sessions_is_read_alone_and_keeps_a_whole_reads_ids() {
    let world = World::new();
    let chosen = world.session(CHOSEN, APP);
    let other = world.session(OTHER, APP);
    let other_paths = locked_paths(&[&other]);
    let locked = Locked::new(
        &world.root,
        &other_paths.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    a_whole_read_fails(&world, &locked);

    let mut picked = Run::new();
    let opts = world.options(taking_in(&[], &[CHOSEN]));
    let (report, files) = picked.ingest(&world, &opts).unwrap();
    drop(locked);

    assert_eq!(files_of(&files), set(&chosen));
    assert_eq!(
        report.selected,
        BTreeMap::from([(CHOSEN.to_owned(), world.id(CHOSEN))])
    );
    assert!(report.excluded_sessions.is_empty());
    assert_eq!((report.files_mismatched, report.sessions_not_found), (0, 0));
    assert!(report.selection_notes(KIND).is_empty());

    // The store and the ledger hold nothing of the other session.
    assert_eq!(picked.natives(), natives(&[CHOSEN]));
    assert_eq!(picked.journaled_sessions(), set(&[CHOSEN.to_owned()]));
    let text = picked.ledger_text();
    assert!(text.contains("Run the echo command now."));
    assert!(!text.contains(OTHER));
    for path in &other {
        assert!(
            queries::cursor_state(picked.store.conn(), &world.runtime.id, path)
                .unwrap()
                .is_none(),
            "{path}"
        );
    }

    // Its ids are those of a whole read into a fresh store.
    let mut whole = Run::new();
    whole.ingest(&world, &plain()).unwrap();
    assert_eq!(whole.natives(), natives(&[CHOSEN, OTHER]));
    let id = world.id(CHOSEN);
    let before = picked.identity(&id);
    assert_eq!(before, whole.identity(&id));
    assert!(!before.3.is_empty(), "the session has messages");
    assert_eq!(before.1.cwd.as_deref(), Some(APP));
    assert_eq!(before.1.stream_state, StreamState::Indexed);
}

#[test]
fn a_taken_in_session_brings_its_subagents_and_no_other_tree() {
    let world = World::new();
    let root = world.session(CHOSEN, APP);
    let record = world.subagent_record(APP, CHOSEN, "kid", "/w/app-worktree");
    let kid = world.session_at(
        "kid",
        &encoded("/w/app-worktree"),
        "/w/app-worktree",
        Some(CHOSEN),
    );
    // Another tree, not taken in, whose subagent is named on its own.
    let other = world.session(OTHER, APP);
    // Its child works in the chosen session's own folder: a whole read's
    // project then lists the same folders as the selected read's.
    let other_record = world.subagent_record(APP, OTHER, "other-kid", APP);
    let other_kid = world.session_at("other-kid", &encoded(APP), APP, Some(OTHER));
    let locked_list = locked_paths(&[&other, &other_kid, &[other_record]]);
    let locked = Locked::new(
        &world.root,
        &locked_list.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    a_whole_read_fails(&world, &locked);

    let mut run = Run::new();
    // A child goes where its root goes: naming one whose root is not taken in
    // opens nothing of that tree.
    let opts = world.options(taking_in(&[], &[CHOSEN, "other-kid"]));
    let (report, files) = run.ingest(&world, &opts).unwrap();
    drop(locked);

    let expected: Vec<String> = root.iter().chain(&kid).cloned().chain([record]).collect();
    assert_eq!(files_of(&files), set(&expected));
    assert_eq!(run.natives(), natives(&[CHOSEN, "kid"]));
    assert_eq!(
        report.selected,
        BTreeMap::from([(CHOSEN.to_owned(), world.id(CHOSEN))])
    );
    assert!(report.excluded_sessions.is_empty());
    assert_eq!(report.files_mismatched, 0);
    assert_eq!(report.sessions_not_found, 1);
    let row = run.row(&world.id("kid"));
    assert_eq!(row.parent_session_id, Some(world.id(CHOSEN)));
    assert_eq!(row.root_session_id, world.id(CHOSEN));
    assert!(!run.ledger_text().contains("other-kid"));

    // The child's ids are those of a whole read.
    let mut whole = Run::new();
    whole.ingest(&world, &plain()).unwrap();
    let id = world.id("kid");
    assert_eq!(run.identity(&id), whole.identity(&id));
}

#[test]
fn a_take_in_by_project_opens_only_that_folders_sessions() {
    let world = World::new();
    let here = world.session("here", "/w/a");
    // A folder that only shares a prefix with the project is another one.
    let sibling = world.session("sibling", "/w/a-b");
    // A folder whose encoded name would be too long is named by a slug, and
    // its marker holds the working folder.
    let deep = world.session_at("deep", "long-slug-1f2e3d", "/w/a/deep", None);
    world.write("sessions/long-slug-1f2e3d/.cwd", b"/w/a/deep\n");
    // A slug with no marker names no folder.
    let unmarked = world.session_at("unmarked", "other-slug-9a8b7c", "/w/a/unmarked", None);
    // A folder under the project that the source leaves out.
    let secret = world.session("secret", "/w/a/secret");
    let locked_list = locked_paths(&[&sibling, &unmarked, &secret]);
    let locked = Locked::new(
        &world.root,
        &locked_list.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    a_whole_read_fails(&world, &locked);

    let mut run = Run::new();
    let opts = world.options(taking_in_leaving_out(&["/w/a"], &[], &["/w/a/secret"]));
    let (report, files) = run.ingest(&world, &opts).unwrap();
    drop(locked);

    let expected: Vec<String> = here.iter().chain(&deep).cloned().collect();
    assert_eq!(files_of(&files), set(&expected));
    assert!(!report.project_clause_skipped);
    assert!(report.selection_notes(KIND).is_empty());
    assert_eq!(run.natives(), natives(&["deep", "here"]));
    assert_eq!(
        report.selected,
        BTreeMap::from([
            ("deep".to_owned(), world.id("deep")),
            ("here".to_owned(), world.id("here")),
        ])
    );
    assert_eq!(report.files_mismatched, 0);
    let text = run.ledger_text();
    for left in ["sibling", "unmarked", "secret"] {
        assert!(!text.contains(&format!("\"{left}\"")), "{left}");
    }
}

#[test]
fn a_session_file_whose_content_names_another_session_is_refused_alone() {
    let world = World::new();
    let chosen = world.session(CHOSEN, APP);
    // What a whole read makes of the session, before any copy exists.
    let mut whole = Run::new();
    whole.ingest(&world, &plain()).unwrap();
    // A byte copy of its conversation in a folder that names another session.
    let copy = format!("sessions/{}/{OTHER}/updates.jsonl", encoded(APP));
    std::fs::create_dir_all(world.root.join(&copy).parent().unwrap()).unwrap();
    std::fs::copy(world.root.join(&chosen[0]), world.root.join(&copy)).unwrap();

    let mut run = Run::new();
    // Both are taken in, so the copy is picked by its own name.
    let opts = world.options(taking_in(&[], &[CHOSEN, OTHER]));
    let (report, files) = run.ingest(&world, &opts).unwrap();

    assert_eq!(report.files_mismatched, 1);
    assert_eq!(
        report.selection_notes(KIND),
        ["grok: 1 files picked by name did not match their content; not read"]
    );
    assert_eq!(files_of(&files), set(&chosen));
    assert!(
        queries::cursor_state(run.store.conn(), &world.runtime.id, &copy)
            .unwrap()
            .is_none()
    );
    assert!(!run.ledger_text().contains(&copy));
    // The session it copies keeps its own files: it is withheld from
    // nothing, and is what a whole read makes of it.
    assert!(report.excluded_sessions.is_empty());
    assert_eq!(
        report.selected,
        BTreeMap::from([(CHOSEN.to_owned(), world.id(CHOSEN))])
    );
    assert_eq!(run.natives(), natives(&[CHOSEN]));
    let id = world.id(CHOSEN);
    assert_eq!(run.identity(&id), whole.identity(&id));
}

/// The pruned-parent case. A subagent's own subagent, whose parent's
/// conversation and summary are gone (the agent prunes old sessions), while
/// the parent's folder still holds the child's record.
///
/// Select judges a session on its root by this pass's rows, then the store's,
/// and never by what the names taught the pick. While the parent's record in
/// the root's folder stands, this pass's own rows link the parent to the root,
/// so the child is judged on the taken-in root and kept, as a whole read keeps
/// it. Once that record is gone too, nothing but a name links the parent to
/// the root, and a name is never evidence of ancestry: the child is not even
/// picked, and nothing of it is opened. That is the closed side.
#[test]
fn a_child_whose_parents_conversation_is_gone_is_judged_on_what_the_rows_link() {
    let world = World::new();
    let root = world.session(CHOSEN, APP);
    let parent_record = world.subagent_record(APP, CHOSEN, "gone-parent", APP);
    let child_record = world.subagent_record(APP, "gone-parent", "grandchild", APP);
    let grandchild = world.session_at("grandchild", &encoded(APP), APP, Some("gone-parent"));

    let mut run = Run::new();
    let opts = world.options(taking_in(&[], &[CHOSEN]));
    let (report, files) = run.ingest(&world, &opts).unwrap();
    let expected: Vec<String> = root
        .iter()
        .chain(&grandchild)
        .cloned()
        .chain([parent_record.clone(), child_record.clone()])
        .collect();
    assert_eq!(files_of(&files), set(&expected));
    assert!(report.excluded_sessions.is_empty());
    let row = run.row(&world.id("grandchild"));
    assert_eq!(row.parent_session_id, Some(world.id("gone-parent")));
    assert!(run.ledger_text().contains("grandchild"));
    let mut whole = Run::new();
    whole.ingest(&world, &plain()).unwrap();
    assert_eq!(run.natives(), whole.natives());
    let id = world.id("grandchild");
    assert_eq!(run.identity(&id), whole.identity(&id));

    // The parent's record in the root's folder is gone as well.
    let world = World::new();
    let root = world.session(CHOSEN, APP);
    let child_record = world.subagent_record(APP, "gone-parent", "grandchild", APP);
    let grandchild = world.session_at("grandchild", &encoded(APP), APP, Some("gone-parent"));
    let locked_list = locked_paths(&[&grandchild, &[child_record]]);
    let locked = Locked::new(
        &world.root,
        &locked_list.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    a_whole_read_fails(&world, &locked);
    let mut run = Run::new();
    let (report, files) = run
        .ingest(&world, &world.options(taking_in(&[], &[CHOSEN])))
        .unwrap();
    drop(locked);
    assert_eq!(files_of(&files), set(&root));
    assert_eq!(run.natives(), natives(&[CHOSEN]));
    assert!(report.excluded_sessions.is_empty());
    assert_eq!(report.sessions_not_found, 0);
}

/// The same selection read with its root read whole: what a selected pass
/// must equal.
fn read_whole(selection: EffectiveSelection) -> EffectiveSelection {
    EffectiveSelection {
        root_read_whole: true,
        ..selection
    }
}

/// A subagent's conversation sits in a folder named after the subagent's own
/// working folder. A child goes where its root goes: under a take-in by
/// project, a child of a taken-in root whose own folder is left out is read
/// with its root, as the same filters read whole read it, and is not
/// reported left out.
#[test]
fn a_child_in_a_left_out_folder_of_a_taken_in_root_is_read_with_its_root() {
    let world = World::new();
    let root = world.session(CHOSEN, APP);
    let record = world.subagent_record(APP, CHOSEN, "kid", "/w/app/wt/kid");
    let kid = world.session_at(
        "kid",
        &encoded("/w/app/wt/kid"),
        "/w/app/wt/kid",
        Some(CHOSEN),
    );
    let selection = taking_in_leaving_out(&[APP], &[], &["/w/app/wt"]);
    let mut run = Run::new();
    let (report, files) = run
        .ingest(&world, &world.options(selection.clone()))
        .unwrap();
    let mut whole = Run::new();
    let (whole_report, _) = whole
        .ingest(&world, &world.options(read_whole(selection)))
        .unwrap();
    let id = world.id("kid");
    let expected: Vec<String> = root.iter().chain(&kid).cloned().chain([record]).collect();
    assert_eq!(files_of(&files), set(&expected));
    assert!(!whole_report.excluded_sessions.contains(&id));
    assert!(!report.excluded_sessions.contains(&id), "{report:?}");
    assert!(!whole.message_ids(&id).is_empty());
    assert_eq!(run.message_ids(&id), whole.message_ids(&id));
    assert_eq!(run.natives(), whole.natives());
    assert_eq!(run.identity(&id), whole.identity(&id));
}

/// The other side: a root whose folder is left out keeps its child out, even
/// where the child's own folder is taken in. Nothing of the child is opened.
#[test]
fn a_child_in_a_taken_in_folder_of_a_left_out_root_is_never_opened() {
    let world = World::new();
    let root = world.session(CHOSEN, "/w/app/wt");
    let record = world.subagent_record("/w/app/wt", CHOSEN, "kid", "/w/app/kid");
    let kid = world.session_at("kid", &encoded("/w/app/kid"), "/w/app/kid", Some(CHOSEN));
    let locked_list = locked_paths(&[&root, &kid]);
    let locked = Locked::new(
        &world.root,
        &locked_list.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    a_whole_read_fails(&world, &locked);
    let selection = taking_in_leaving_out(&[APP], &[], &["/w/app/wt"]);
    let mut run = Run::new();
    let (report, files) = run.ingest(&world, &world.options(selection)).unwrap();
    drop(locked);
    assert!(
        files_of(&files).is_disjoint(&set(&locked_list)),
        "{files:?}"
    );
    assert!(!files_of(&files).contains(&record));
    assert!(run.natives().is_empty(), "{:?}", run.natives());
    assert!(!run.ledger_text().contains("kid"));
    assert!(report.excluded_sessions.contains(&world.id(CHOSEN)));
}
