//! Pi under a selection: a session's file is found by its name alone
//! (`agent/sessions/<dir>/<timestamp>_<id>.jsonl`), checked against its
//! header, and no other session's file is opened.
//!
//! The sessions are copies of the 1.5.0 fixture's basic chat, each with a
//! header of its own. "Never opened" is held by file modes: a file the pass
//! must not open is mode 000 for the length of the pass, so any open of it
//! fails the pass.
#![cfg(unix)]

mod locked;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rosetta_adapter_pi::PiAdapter;
use rosetta_capture::{Ledger, LedgerEntry, scan_ledger};
use rosetta_core::ids;
use rosetta_core::rows::{ProjectRow, RuntimeRow, SessionRow};
use rosetta_pipeline::{
    CwdExclusions, EffectiveSelection, FilterSet, IngestOptions, Instrument, MetaReport,
    PipelineError, Selections, SessionFile, SourceFilters, meta_ingest_into, stream_backfill_into,
};
use rosetta_store::{Store, queries};

const DATA_ROOT: &str = "~/.pi";

const FIXTURE: &str = include_str!(
    "../../../groundtruth/pi/fixtures/1.5.0/basic-chat/pi-home/agent/sessions/--tmp-rosetta-farm-basic-chat-project--/2026-11-03T19-35-32-984Z_01a1a2e8-df77-773e-9853-5b4d33679698.jsonl"
);
const FIXTURE_ID: &str = "01a1a2e8-df77-773e-9853-5b4d33679698";

struct World {
    _home: tempfile::TempDir,
    root: PathBuf,
    runtime: RuntimeRow,
}

impl World {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".pi");
        std::fs::create_dir_all(&root).unwrap();
        let runtime = RuntimeRow {
            id: ids::runtime_id("pi", DATA_ROOT),
            kind: "pi".into(),
            data_root: DATA_ROOT.into(),
            enabled: true,
            account: None,
            config: None,
            skills: None,
            versions_seen: None,
            discovered_at: 0,
            label: None,
            provenance: Default::default(),
        };
        Self {
            _home: home,
            root,
            runtime,
        }
    }

    fn id(&self, native: &str) -> String {
        ids::session_id(&self.runtime.id, native)
    }

    /// A session file named for `named` in the folder `dir`, whose header
    /// says `header` (and `parent`'s file, when it is a fork).
    fn session(&self, dir: &str, named: &str, header: &str, parent: Option<&str>) -> String {
        let relative = format!("agent/sessions/{dir}/2026-11-03T19-35-32-984Z_{named}.jsonl");
        let mut lines = FIXTURE.lines();
        let first: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        let mut first = first.as_object().unwrap().clone();
        first.insert("id".into(), header.into());
        first.insert("cwd".into(), format!("/w/{dir}").into());
        if let Some(parent) = parent {
            first.insert(
                "parentSession".into(),
                format!("/home/u/.pi/agent/sessions/{dir}/2026-11-03T19-35-32-984Z_{parent}.jsonl")
                    .into(),
            );
        }
        let mut text = serde_json::Value::Object(first).to_string();
        text.push('\n');
        for line in lines {
            text.push_str(&line.replace(FIXTURE_ID, header));
            text.push('\n');
        }
        let path = self.root.join(&relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        relative
    }

    fn options(&self, include: FilterSet) -> IngestOptions {
        let selection = EffectiveSelection {
            own: SourceFilters {
                include: Some(include),
                exclude: FilterSet::default(),
            },
            shadowed_by: Vec::new(),
            root_read_whole: false,
        };
        IngestOptions {
            selections: Some(Arc::new(
                [(self.runtime.id.clone(), Arc::new(selection))]
                    .into_iter()
                    .collect::<Selections>(),
            )),
            ..plain()
        }
    }
}

fn plain() -> IngestOptions {
    IngestOptions {
        audit_files_per_run: 0,
        ..IngestOptions::default()
    }
}

fn taking_in(projects: &[&str], sessions: &[&str]) -> FilterSet {
    FilterSet {
        projects: CwdExclusions::new(projects.iter().map(|path| (*path).to_owned())).unwrap(),
        sessions: sessions.iter().map(|id| (*id).to_owned()).collect(),
    }
}

/// One projection and one ledger reading a root.
struct Run {
    _dir: tempfile::TempDir,
    ledger_dir: PathBuf,
    ledger: Ledger,
    store: Store,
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
        }
    }

    fn ingest(
        &mut self,
        world: &World,
        opts: &IngestOptions,
    ) -> Result<(MetaReport, Vec<SessionFile>), PipelineError> {
        let instrument = Instrument::new();
        let (report, files) = meta_ingest_into(
            &PiAdapter,
            &world.runtime,
            &world.root,
            &mut self.store,
            opts,
            &instrument,
            Some(&mut self.ledger),
        )?;
        locked::none_met(&instrument)?;
        let streamed = stream_backfill_into(
            &PiAdapter,
            &world.runtime,
            &world.root,
            &mut self.store,
            &files,
            opts,
            &instrument,
            Some(&mut self.ledger),
        )?;
        assert_eq!(streamed.hard_errors, 0);
        locked::none_met(&instrument)?;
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

    /// The sources the ledger holds raw bytes of.
    fn ledger_sources(&self) -> BTreeSet<String> {
        scan_ledger(&self.ledger_dir)
            .unwrap()
            .entries
            .into_iter()
            .filter_map(|entry| match entry {
                LedgerEntry::Raw { source, .. } => Some(source.relative_path),
                _ => None,
            })
            .collect()
    }

    /// A session's row, its project's row and its messages' ids.
    fn identity(&self, session_id: &str) -> (SessionRow, Option<ProjectRow>, Vec<String>) {
        let conn = self.store.conn();
        let row = queries::session(conn, session_id)
            .unwrap()
            .unwrap_or_else(|| panic!("{session_id} is held"));
        let project = queries::all_projects(conn)
            .unwrap()
            .into_iter()
            .find(|project| Some(&project.id) == row.project_id.as_ref());
        let messages = conn
            .prepare("SELECT timeline_id FROM message WHERE session_id = ?1 ORDER BY ordinal")
            .unwrap()
            .query_map([session_id], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        (row, project, messages)
    }
}

/// Files made unreadable for as long as this lives.
struct Locked(Vec<PathBuf>);

impl Locked {
    fn new(root: &Path, relative: &[&str]) -> Self {
        let paths: Vec<PathBuf> = relative.iter().map(|path| root.join(path)).collect();
        for path in &paths {
            set_mode(path, 0o000);
        }
        Self(paths)
    }

    /// Whether mode 000 keeps this user out (a superuser opens such files,
    /// and then the contrast proves nothing).
    fn enforced(&self) -> bool {
        self.0
            .first()
            .is_none_or(|path| std::fs::File::open(path).is_err())
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        for path in &self.0 {
            set_mode(path, 0o644);
        }
    }
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn natives(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

#[test]
fn one_of_two_sessions_is_read_by_its_name_alone_and_keeps_a_whole_reads_ids() {
    let world = World::new();
    let a = world.session("--w-a--", "a", "a", None);
    let b = world.session("--w-b--", "b", "b", None);

    let locked = Locked::new(&world.root, &[&b]);
    if locked.enforced() {
        assert!(
            Run::new().ingest(&world, &plain()).is_err(),
            "a whole read opens the locked file"
        );
    }
    let mut picked = Run::new();
    let (report, files) = picked
        .ingest(&world, &world.options(taking_in(&[], &["a"])))
        .unwrap();
    drop(locked);

    assert_eq!(picked.natives(), natives(&["a"]));
    assert_eq!(
        files
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect::<Vec<_>>(),
        [a.as_str()]
    );
    assert_eq!(picked.ledger_sources(), BTreeSet::from([a.clone()]));
    assert_eq!((report.files_mismatched, report.sessions_not_found), (0, 0));
    assert!(report.selection_notes("pi").is_empty());

    let mut whole = Run::new();
    whole.ingest(&world, &plain()).unwrap();
    assert_eq!(whole.natives(), natives(&["a", "b"]));
    let id = world.id("a");
    let taken = picked.identity(&id);
    assert!(!taken.2.is_empty(), "its messages");
    assert_eq!(taken, whole.identity(&id));
}

#[test]
fn a_file_named_for_a_session_whose_header_names_another_is_refused_alone() {
    let world = World::new();
    world.session("--w-a--", "a", "a", None);
    // A copy of x's file under a's name, beside x's own file.
    let stray = world.session("--w-a--", "a2", "x", None);
    std::fs::rename(
        world.root.join(&stray),
        world
            .root
            .join("agent/sessions/--w-a--/2026-11-03T19-35-33-000Z_a.jsonl"),
    )
    .unwrap();
    world.session("--w-x--", "x", "x", None);

    let mut run = Run::new();
    let (report, _) = run
        .ingest(&world, &world.options(taking_in(&[], &["a"])))
        .unwrap();

    // The chosen session is read from its own file; the copy leaves
    // nothing, and the session it names was not chosen.
    assert_eq!(run.natives(), natives(&["a"]));
    assert_eq!(report.files_mismatched, 1);
    assert!(
        !run.ledger_sources()
            .contains("agent/sessions/--w-a--/2026-11-03T19-35-33-000Z_a.jsonl")
    );
}

#[test]
fn a_file_refused_alone_leaves_the_chosen_session_its_header_names_to_its_own_file() {
    let world = World::new();
    world.session("--w-a--", "a", "a", None);
    // The same copy of x's file under a's name, and x chosen too.
    let stray = world.session("--w-a--", "a2", "x", None);
    std::fs::rename(
        world.root.join(&stray),
        world
            .root
            .join("agent/sessions/--w-a--/2026-11-03T19-35-33-000Z_a.jsonl"),
    )
    .unwrap();
    world.session("--w-x--", "x", "x", None);

    let mut run = Run::new();
    let (report, _) = run
        .ingest(&world, &world.options(taking_in(&[], &["a", "x"])))
        .unwrap();

    // Refused alone: the copy leaves nothing, and the session it names is
    // read from its own file, never withheld with it.
    assert_eq!(run.natives(), natives(&["a", "x"]));
    assert_eq!(report.files_mismatched, 1);
    assert!(report.excluded_sessions.is_empty());
    assert!(
        !run.ledger_sources()
            .contains("agent/sessions/--w-a--/2026-11-03T19-35-33-000Z_a.jsonl")
    );
}

#[test]
fn a_fork_is_found_by_its_own_name_and_never_from_its_parents() {
    let world = World::new();
    world.session("--w-p--", "p", "p", None);
    world.session("--w-p--", "f", "f", Some("p"));

    // Its parent alone: the fork names its parent only inside its header,
    // so a pick by name does not reach it (the closed side; a whole read
    // keeps both).
    let mut parent = Run::new();
    parent
        .ingest(&world, &world.options(taking_in(&[], &["p"])))
        .unwrap();
    assert_eq!(parent.natives(), natives(&["p"]));

    // The fork alone: its name picks its file, and its header says its root
    // is a session the source does not take in, so nothing of it is kept.
    let mut fork = Run::new();
    let (report, _) = fork
        .ingest(&world, &world.options(taking_in(&[], &["f"])))
        .unwrap();
    assert!(fork.natives().is_empty());
    assert!(report.excluded_sessions.contains(&world.id("f")));

    // Both named: the fork keeps the whole read's row, its parent and root.
    let mut both = Run::new();
    both.ingest(&world, &world.options(taking_in(&[], &["p", "f"])))
        .unwrap();
    assert_eq!(both.natives(), natives(&["f", "p"]));
    let mut whole = Run::new();
    whole.ingest(&world, &plain()).unwrap();
    let id = world.id("f");
    assert_eq!(both.identity(&id), whole.identity(&id));
    assert_eq!(both.identity(&id).0.root_session_id, world.id("p"));
}

#[test]
fn a_project_clause_is_said_skipped_and_the_named_sessions_are_still_read() {
    let world = World::new();
    world.session("--w-a--", "a", "a", None);
    let b = world.session("--w-b--", "b", "b", None);
    let locked = Locked::new(&world.root, &[&b]);

    let mut run = Run::new();
    let (report, _) = run
        .ingest(&world, &world.options(taking_in(&["/w/b"], &["a"])))
        .unwrap();
    drop(locked);

    // Pi's folder names are lossy: the clause is not applied, never widened.
    assert!(report.project_clause_skipped);
    assert_eq!(report.selection_notes("pi").len(), 1);
    assert_eq!(run.natives(), natives(&["a"]));
}
