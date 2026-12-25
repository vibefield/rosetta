//! Kimi Code under a source's filters: a pass that takes in chosen sessions,
//! or chosen working folders, picks their files by name, and by Kimi Code's
//! own index of folders, and opens no other session's.
//!
//! The sessions are the adapter's own ground-truth fixture (`subagent`, Kimi
//! Code 0.38.0: a session, its subagent `agent-0` and its state) copied into a
//! temporary root; a second session is the same files with the session id,
//! its workspace and its working folder rewritten.
//!
//! "Never opened" is held by file modes: a file the pass must not open is mode
//! 000 for the length of the pass, so any open of it fails the pass.
#![cfg(unix)]

mod locked;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rosetta_adapter_kimi_code::KimiCodeAdapter;
use rosetta_capture::{Ledger, LedgerEntry, scan_ledger};
use rosetta_core::ids;
use rosetta_core::rows::{ProjectRow, RuntimeRow, SessionRow};
use rosetta_pipeline::{
    CwdExclusions, EffectiveSelection, FilterSet, IngestOptions, Instrument, MetaReport,
    PipelineError, Selections, SessionFile, SourceFilters, meta_ingest_into, stream_backfill_into,
};
use rosetta_store::{Store, queries};
use serde_json::{Value, json};

const KIND: &str = "kimi-code";
const DATA_ROOT: &str = "~/.kimi";

/// The fixture's session and its workspace folder.
const FIXTURE: &str = "session_873ba5dd-4e9d-4733-89a5-a7b411338f94";
const FIXTURE_WORKSPACE: &str = "wd_project_87dbbc8da657";
/// The tests' two sessions.
const CHOSEN: &str = "session_11111111-1111-4111-8111-111111111111";
const OTHER: &str = "session_22222222-2222-4222-8222-222222222222";
/// The workspace the two sessions share, and the working folder it stands for.
const WORKSPACE: &str = "wd_app_0123456789ab";
const APP: &str = "/w/app";

fn fixture(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
        "../../groundtruth/kimi-code/fixtures/0.38.0/subagent/kimi-home/sessions/\
         {FIXTURE_WORKSPACE}/{FIXTURE}/{relative}"
    ));
    std::fs::read_to_string(path).unwrap()
}

/// One Kimi Code data root, written by the test.
struct World {
    _home: tempfile::TempDir,
    root: PathBuf,
    runtime: RuntimeRow,
    workspaces: std::cell::RefCell<BTreeMap<String, String>>,
}

impl World {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".kimi");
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
            workspaces: Default::default(),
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

    fn rewrite(&self, text: &str, native: &str, workspace: &str, cwd: &str) -> String {
        text.replace(FIXTURE, native)
            .replace(FIXTURE_WORKSPACE, workspace)
            .replace("<PROJECT>", cwd)
            .replace("<SCENARIO_DIR>/kimi-home", &self.root.to_string_lossy())
    }

    /// The fixture's session as `native` in `workspace`, run in `cwd`, with
    /// the agents named (each a copy of the fixture's subagent, under the
    /// parent agent given). Returns the main wire, each agent's wire, and the
    /// state, in that order.
    fn session(
        &self,
        native: &str,
        workspace: &str,
        cwd: &str,
        agents: &[(&str, &str)],
    ) -> Vec<String> {
        let dir = format!("sessions/{workspace}/{native}");
        let main = format!("{dir}/agents/main/wire.jsonl");
        self.write(
            &main,
            self.rewrite(&fixture("agents/main/wire.jsonl"), native, workspace, cwd)
                .as_bytes(),
        );
        let mut paths = vec![main];
        let mut state: Value =
            serde_json::from_str(&self.rewrite(&fixture("state.json"), native, workspace, cwd))
                .unwrap();
        let fixture_agent = state["agents"]["agent-0"].clone();
        state["agents"]
            .as_object_mut()
            .unwrap()
            .retain(|agent, _| agent == "main");
        for (agent, parent) in agents {
            let wire = format!("{dir}/agents/{agent}/wire.jsonl");
            self.write(
                &wire,
                self.rewrite(
                    &fixture("agents/agent-0/wire.jsonl"),
                    native,
                    workspace,
                    cwd,
                )
                .replace("agent-0", agent)
                .as_bytes(),
            );
            paths.push(wire);
            let mut entry = fixture_agent.clone();
            entry["homedir"] = json!(format!(
                "{}/{dir}/agents/{agent}",
                self.root.to_string_lossy()
            ));
            entry["parentAgentId"] = json!(parent);
            entry["labels"] = json!({"parentAgentId": parent});
            state["agents"][*agent] = entry;
        }
        let state_path = format!("{dir}/state.json");
        self.write(&state_path, state.to_string().as_bytes());
        paths.push(state_path);
        self.workspaces
            .borrow_mut()
            .insert(workspace.to_owned(), cwd.to_owned());
        paths
    }

    /// `workspaces.json`, listing these workspaces of the ones written.
    fn workspace_index(&self, listed: &[&str]) {
        let workspaces: serde_json::Map<String, Value> = self
            .workspaces
            .borrow()
            .iter()
            .filter(|(workspace, _)| listed.contains(&workspace.as_str()))
            .map(|(workspace, root)| {
                (
                    workspace.clone(),
                    json!({"root": root, "name": "project",
                           "created_at": "2026-08-25T05:39:29.390Z",
                           "last_opened_at": "2026-08-25T05:39:29.390Z"}),
                )
            })
            .collect();
        self.write(
            "workspaces.json",
            json!({"version": 1, "workspaces": workspaces, "deleted_workspace_ids": []})
                .to_string()
                .as_bytes(),
        );
    }

    /// `session_index.jsonl`, one line for each (session, workspace).
    fn session_index(&self, sessions: &[(&str, &str)]) {
        let mut text = String::new();
        for (native, workspace) in sessions {
            let line = json!({
                "sessionId": native,
                "sessionDir": format!("{}/sessions/{workspace}/{native}", self.root.to_string_lossy()),
                "workDir": self.workspaces.borrow()[*workspace],
            });
            text.push_str(&line.to_string());
            text.push('\n');
        }
        self.write("session_index.jsonl", text.as_bytes());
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
            &KimiCodeAdapter,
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
            &KimiCodeAdapter,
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

    /// Everything the ledger holds, rendered with each raw record's path.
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
    fn new(root: &Path, relative: &[String]) -> Self {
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

fn set(groups: &[&[String]]) -> BTreeSet<String> {
    groups
        .iter()
        .flat_map(|group| group.iter().cloned())
        .collect()
}

fn natives(ids: &[&str]) -> Vec<String> {
    let mut natives: Vec<String> = ids.iter().map(|id| (*id).to_owned()).collect();
    natives.sort();
    natives
}

fn agent(session: &str, agent: &str) -> String {
    format!("{session}/agents/{agent}")
}

#[test]
fn one_of_two_sessions_is_read_alone_and_keeps_a_whole_reads_ids() {
    let world = World::new();
    let chosen = world.session(CHOSEN, WORKSPACE, APP, &[("agent-0", "main")]);
    let other = world.session(OTHER, WORKSPACE, APP, &[("agent-0", "main")]);
    let locked = Locked::new(&world.root, &other);
    a_whole_read_fails(&world, &locked);

    let mut picked = Run::new();
    let opts = world.options(taking_in(&[], &[CHOSEN]));
    let (report, files) = picked.ingest(&world, &opts).unwrap();
    drop(locked);

    assert_eq!(files_of(&files), set(&[chosen.as_slice()]));
    assert_eq!(
        report.selected,
        BTreeMap::from([(CHOSEN.to_owned(), world.id(CHOSEN))])
    );
    assert!(report.excluded_sessions.is_empty());
    assert_eq!((report.files_mismatched, report.sessions_not_found), (0, 0));
    assert!(report.selection_notes(KIND).is_empty());
    let kid = agent(CHOSEN, "agent-0");
    assert_eq!(picked.natives(), natives(&[CHOSEN, kid.as_str()]));

    // The store and the ledger hold nothing of the other session.
    assert!(!picked.ledger_text().contains(OTHER));
    for path in &other {
        assert!(
            queries::cursor_state(picked.store.conn(), &world.runtime.id, path)
                .unwrap()
                .is_none(),
            "{path}"
        );
    }

    // Each session's ids are those of a whole read into a fresh store.
    let mut whole = Run::new();
    whole.ingest(&world, &plain()).unwrap();
    assert_eq!(
        whole.natives(),
        natives(&[
            CHOSEN,
            kid.as_str(),
            OTHER,
            agent(OTHER, "agent-0").as_str()
        ])
    );
    for native in [CHOSEN, kid.as_str()] {
        let id = world.id(native);
        let before = picked.identity(&id);
        assert_eq!(before, whole.identity(&id), "{native}");
        assert!(!before.3.is_empty(), "{native} has messages");
    }
    let row = picked.row(&world.id(&kid));
    assert_eq!(row.root_session_id, world.id(CHOSEN));
    assert_eq!(row.cwd.as_deref(), Some(APP));
}

#[test]
fn a_subagent_named_alone_opens_nothing_of_a_tree_not_taken_in() {
    let world = World::new();
    let chosen = world.session(CHOSEN, WORKSPACE, APP, &[]);
    let other = world.session(OTHER, WORKSPACE, APP, &[("agent-0", "main")]);
    let locked = Locked::new(&world.root, &other);
    a_whole_read_fails(&world, &locked);

    let mut run = Run::new();
    let opts = world.options(taking_in(&[], &[CHOSEN, agent(OTHER, "agent-0").as_str()]));
    let (report, files) = run.ingest(&world, &opts).unwrap();
    drop(locked);

    assert_eq!(files_of(&files), set(&[chosen.as_slice()]));
    assert_eq!(run.natives(), natives(&[CHOSEN]));
    assert_eq!(report.sessions_not_found, 1);
    assert!(report.excluded_sessions.is_empty());
}

#[test]
fn a_take_in_by_project_opens_the_folders_its_indexes_name() {
    let world = World::new();
    let here = world.session("session_here", "wd_a_000000000001", "/w/a", &[]);
    // A folder that only shares a prefix with the project is another one.
    let sibling = world.session("session_sibling", "wd_a-b_000000000002", "/w/a-b", &[]);
    // A workspace the workspaces index does not list, named by the session's
    // own line in the session index.
    let sub = world.session("session_sub", "wd_sub_000000000003", "/w/a/sub", &[]);
    // A folder under the project that the source leaves out.
    let secret = world.session(
        "session_secret",
        "wd_secret_000000000004",
        "/w/a/secret",
        &[],
    );
    // A workspace neither index names: its folder is unknown.
    let lost = world.session("session_lost", "wd_lost_000000000005", "/w/a/lost", &[]);
    world.workspace_index(&[
        "wd_a_000000000001",
        "wd_a-b_000000000002",
        "wd_secret_000000000004",
    ]);
    world.session_index(&[("session_sub", "wd_sub_000000000003")]);
    let locked_list: Vec<String> = [&sibling, &secret, &lost]
        .into_iter()
        .flatten()
        .cloned()
        .collect();
    let locked = Locked::new(&world.root, &locked_list);
    a_whole_read_fails(&world, &locked);

    let mut run = Run::new();
    let opts = world.options(taking_in_leaving_out(&["/w/a"], &[], &["/w/a/secret"]));
    let (report, files) = run.ingest(&world, &opts).unwrap();
    drop(locked);

    assert_eq!(files_of(&files), set(&[here.as_slice(), sub.as_slice()]));
    assert!(!report.project_clause_skipped);
    assert!(report.selection_notes(KIND).is_empty());
    assert_eq!(run.natives(), natives(&["session_here", "session_sub"]));
    assert_eq!(
        report.selected,
        BTreeMap::from([
            ("session_here".to_owned(), world.id("session_here")),
            ("session_sub".to_owned(), world.id("session_sub")),
        ])
    );
    let text = run.ledger_text();
    for left in ["session_sibling", "session_secret", "session_lost"] {
        assert!(!text.contains(left), "{left}");
    }

    // With neither index no folder can be told: the clause is skipped and
    // said, and nothing is opened by it.
    let world = World::new();
    let alone = world.session("session_here", "wd_a_000000000001", "/w/a", &[]);
    let locked = Locked::new(&world.root, &alone);
    let mut run = Run::new();
    let (report, files) = run
        .ingest(&world, &world.options(taking_in(&["/w/a"], &[])))
        .unwrap();
    drop(locked);
    assert!(files.is_empty());
    assert!(run.natives().is_empty());
    assert_eq!(report.files_skimmed, 0);
    assert!(report.project_clause_skipped);
    assert_eq!(report.selection_notes(KIND).len(), 1);
}

/// The pruned-parent case. A subagent whose parent agent's wire is gone (the
/// agent prunes old work), while the session's state still names both.
///
/// Select judges a session on its root by this pass's rows, then the store's,
/// and never by what the names taught the pick. Every file of a Kimi Code
/// subagent sits in its root session's folder, and the state that names the
/// gone parent sits there too and links it to the root, so this pass's own
/// rows link the parent to the root: the child is judged on the taken-in root
/// and kept, as a whole read keeps it. The closed side (a child judged on a
/// parent no row links to a root, and withheld) is not reached by this
/// agent's layout.
#[test]
fn a_child_whose_parents_wire_is_gone_is_judged_on_the_root_its_folder_names() {
    let world = World::new();
    let paths = world.session(
        CHOSEN,
        WORKSPACE,
        APP,
        &[("agent-0", "main"), ("agent-1", "agent-0")],
    );
    // The parent agent's wire is gone.
    let gone = agent(CHOSEN, "agent-0");
    let gone_wire = format!("sessions/{WORKSPACE}/{CHOSEN}/agents/agent-0/wire.jsonl");
    let kept: Vec<String> = paths
        .into_iter()
        .filter(|path| *path != gone_wire)
        .collect();
    std::fs::rename(
        world.root.join(&gone_wire),
        world.root.join(format!("{gone_wire}.pruned")),
    )
    .unwrap();

    let mut run = Run::new();
    let (report, files) = run
        .ingest(&world, &world.options(taking_in(&[], &[CHOSEN])))
        .unwrap();
    assert_eq!(files_of(&files), set(&[kept.as_slice()]));
    assert!(report.excluded_sessions.is_empty());
    let child = agent(CHOSEN, "agent-1");
    assert!(run.natives().contains(&child), "{:?}", run.natives());
    let row = run.row(&world.id(&child));
    assert_eq!(row.root_session_id, world.id(CHOSEN));
    // The gone parent stands as the session the state names.
    assert!(run.natives().contains(&gone), "{:?}", run.natives());

    // A whole read makes the same of it.
    let mut whole = Run::new();
    whole.ingest(&world, &plain()).unwrap();
    assert_eq!(run.natives(), whole.natives());
    let id = world.id(&child);
    assert_eq!(run.identity(&id), whole.identity(&id));
}
