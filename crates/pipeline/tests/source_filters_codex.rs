//! Codex under a source's filters: a pass that takes in chosen threads, or
//! chosen working folders, finds their rollouts by name and their rows,
//! children and folders in the state database read in place, and opens no
//! other thread's rollout.
//!
//! The conversation is the adapter's own ground-truth fixture (`basic-chat`,
//! Codex 0.149.1) copied into a temporary root: its rollout and its state
//! database. Every other thread is the same rollout with its thread id
//! rewritten, under its own name, and a row of the state database copied
//! from the fixture's own, with its working folder and the parent it names.
//!
//! "Never opened" is held by file modes: a file the pass must not open is mode
//! 000 for the length of the pass, so any open of it fails the pass.
#![cfg(unix)]

mod locked;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rosetta_adapter_codex::CodexAdapter;
use rosetta_capture::{Ledger, LedgerEntry, scan_ledger};
use rosetta_core::ids;
use rosetta_core::rows::{ProjectRow, RuntimeRow, SessionRow};
use rosetta_pipeline::{
    CwdExclusions, EffectiveSelection, FilterSet, IngestOptions, Instrument, MetaReport,
    PipelineError, Selections, SessionFile, SourceFilters, meta_ingest_into, stream_backfill_into,
};
use rosetta_store::{Store, queries};

const KIND: &str = "codex";
const DATA_ROOT: &str = "~/.codex";

/// The fixture's thread, and the folder it ran in.
const CHOSEN: &str = "01a036c5-6e18-73f3-8c07-d4430763840b";
const FIXTURE_CWD: &str = "/private/tmp/rosetta-farm/basic-chat/project";
/// The fixture rollout's folder and the name's part before the thread.
const DAY: &str = "sessions/2026/08/24";
const STEM: &str = "rollout-2026-08-24T19-35-03-";

/// A second thread, made from the fixture's.
const OTHER: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../groundtruth/codex/fixtures/0.149.1/basic-chat/codex-home")
}

fn rollout_of(thread: &str) -> String {
    format!("{DAY}/{STEM}{thread}.jsonl")
}

/// A thread's parent as a subagent's `source` names it.
fn spawned_by(parent: &str) -> String {
    serde_json::json!({"subagent": {"thread_spawn": {"parent_thread_id": parent, "depth": 1}}})
        .to_string()
}

/// One Codex data root, written by the test.
struct World {
    _home: tempfile::TempDir,
    root: PathBuf,
    runtime: RuntimeRow,
    added: std::cell::Cell<i64>,
}

impl World {
    /// The fixture's rollout and state database, and nothing else.
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".codex");
        std::fs::create_dir_all(root.join(DAY)).unwrap();
        std::fs::copy(
            fixture().join(rollout_of(CHOSEN)),
            root.join(rollout_of(CHOSEN)),
        )
        .unwrap();
        for file in ["state_5.sqlite", "state_5.sqlite-wal"] {
            std::fs::copy(fixture().join(file), root.join(file)).unwrap();
        }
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
            added: std::cell::Cell::new(0),
        }
    }

    fn id(&self, native: &str) -> String {
        ids::session_id(&self.runtime.id, native)
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.root.join("state_5.sqlite")).unwrap()
    }

    /// A thread made from the fixture's: its rollout (unless `rollout` is
    /// false), whose opening record names `parent` as Codex names a spawned
    /// thread's, and its row, which says it ran in `cwd` with this `source`.
    /// Returns its rollout's path.
    fn thread(
        &self,
        thread: &str,
        cwd: &str,
        source: &str,
        parent: Option<&str>,
        rollout: bool,
    ) -> String {
        let relative = rollout_of(thread);
        if rollout {
            let text = std::fs::read_to_string(fixture().join(rollout_of(CHOSEN)))
                .unwrap()
                .replace(CHOSEN, thread)
                .replace(FIXTURE_CWD, cwd);
            let (first, rest) = text.split_once('\n').unwrap();
            let mut opening: serde_json::Value = serde_json::from_str(first).unwrap();
            if let Some(parent) = parent {
                opening["payload"]["parent_thread_id"] = serde_json::json!(parent);
            }
            std::fs::write(self.root.join(&relative), format!("{opening}\n{rest}")).unwrap();
        }
        self.added.set(self.added.get() + 1);
        let conn = self.db();
        conn.execute(
            "CREATE TEMP TABLE copied AS SELECT * FROM threads WHERE id = ?1",
            [CHOSEN],
        )
        .unwrap();
        conn.execute(
            "UPDATE copied SET id = ?1, cwd = ?2, source = ?3, created_at = created_at + ?4,
                 rollout_path = replace(rollout_path, ?5, ?1)",
            rusqlite::params![thread, cwd, source, self.added.get() * 60, CHOSEN],
        )
        .unwrap();
        conn.execute_batch("INSERT INTO threads SELECT * FROM copied; DROP TABLE copied;")
            .unwrap();
        relative
    }

    /// Codex records that `parent` spawned `child`.
    fn edge(&self, parent: &str, child: &str) {
        self.db()
            .execute(
                "INSERT INTO thread_spawn_edges VALUES (?1, ?2, 'completed')",
                [parent, child],
            )
            .unwrap();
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
            &CodexAdapter,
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
        let streamed = stream_backfill_into(
            &CodexAdapter,
            &world.runtime,
            &world.root,
            &mut self.store,
            &files,
            opts,
            &self.instrument,
            Some(&mut self.ledger),
        )?;
        assert_eq!(streamed.hard_errors, 0);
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

    /// Every raw record the ledger holds, with its path.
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
    /// session: its runtime's, its own row, its project's row, and its
    /// messages'.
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

/// The files the pass rostered sources from: a database's member is rostered
/// as `<path>#<native id>`, and counts as its file.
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

fn natives(ids: &[&str]) -> Vec<String> {
    let mut natives: Vec<String> = ids.iter().map(|id| (*id).to_owned()).collect();
    natives.sort();
    natives
}

#[test]
fn one_of_two_threads_is_read_alone_and_keeps_a_whole_reads_ids() {
    let world = World::new();
    let other = world.thread(OTHER, "/w/b", "exec", None, true);
    let locked = Locked::new(&world.root, &[&other]);
    a_whole_read_fails(&world, &locked);

    let mut run = Run::new();
    let (report, files) = run
        .ingest(&world, &world.options(taking_in(&[], &[CHOSEN])))
        .unwrap();
    drop(locked);
    assert_eq!(
        files_of(&files),
        BTreeSet::from([rollout_of(CHOSEN), "state_5.sqlite".to_owned()])
    );
    assert_eq!((report.files_mismatched, report.sessions_not_found), (0, 0));
    assert!(report.selection_notes(KIND).is_empty());
    assert_eq!(run.natives(), natives(&[CHOSEN]));
    assert!(
        !run.ledger_text().contains(OTHER),
        "nothing of the other thread"
    );

    // Every source the pass rostered is one it considered, by the path it is
    // rostered by; the other thread's rollout and row are not.
    for file in &files {
        assert!(
            report.considered(&CodexAdapter, &file.relative_path),
            "{}",
            file.relative_path
        );
    }
    assert!(!report.considered(&CodexAdapter, &rollout_of(OTHER)));
    assert!(!report.considered(&CodexAdapter, &format!("state_5.sqlite#{OTHER}")));

    let mut whole = Run::new();
    whole.ingest(&world, &plain()).unwrap();
    assert_eq!(whole.natives(), natives(&[CHOSEN, OTHER]));
    let id = world.id(CHOSEN);
    assert!(!whole.message_ids(&id).is_empty());
    assert_eq!(run.identity(&id), whole.identity(&id));
}

#[test]
fn a_take_in_by_project_finds_its_threads_by_the_folder_column() {
    let world = World::new();
    let other = world.thread(OTHER, "/w/b", "exec", None, true);
    let sibling = world.thread(
        "sibling",
        "/private/tmp/rosetta-farm/basic-chat-b",
        "exec",
        None,
        true,
    );
    let locked = Locked::new(&world.root, &[&other, &sibling]);
    a_whole_read_fails(&world, &locked);

    let mut run = Run::new();
    let (report, files) = run
        .ingest(
            &world,
            &world.options(taking_in(&["/private/tmp/rosetta-farm/basic-chat"], &[])),
        )
        .unwrap();
    drop(locked);
    assert!(!report.project_clause_skipped);
    assert!(report.selection_notes(KIND).is_empty());
    assert!(files_of(&files).contains(&rollout_of(CHOSEN)));
    assert_eq!(run.natives(), natives(&[CHOSEN]));
    let mut whole = Run::new();
    whole.ingest(&world, &plain()).unwrap();
    let id = world.id(CHOSEN);
    assert_eq!(run.identity(&id), whole.identity(&id));
}

#[test]
fn a_taken_in_thread_brings_the_children_codex_recorded_and_no_other_tree() {
    let world = World::new();
    // A child by a spawn edge (its row names no parent: its rollout's opening
    // record does, as Codex writes a spawned thread's), a child by its source,
    // a grandchild, and another root with a child of its own.
    let by_edge = world.thread("child-edge", FIXTURE_CWD, "exec", Some(CHOSEN), true);
    world.edge(CHOSEN, "child-edge");
    let by_source = world.thread(
        "child-source",
        FIXTURE_CWD,
        &spawned_by(CHOSEN),
        Some(CHOSEN),
        true,
    );
    let grandchild = world.thread(
        "grandchild",
        FIXTURE_CWD,
        &spawned_by("child-edge"),
        Some("child-edge"),
        true,
    );
    let other = world.thread(OTHER, "/w/b", "exec", None, true);
    let others_child = world.thread(
        "others-child",
        "/w/b",
        &spawned_by(OTHER),
        Some(OTHER),
        true,
    );
    let locked = Locked::new(&world.root, &[&other, &others_child]);
    a_whole_read_fails(&world, &locked);

    let mut run = Run::new();
    let (report, files) = run
        .ingest(&world, &world.options(taking_in(&[], &[CHOSEN])))
        .unwrap();
    drop(locked);
    let rollouts: BTreeSet<String> = files_of(&files)
        .into_iter()
        .filter(|path| path.starts_with(DAY))
        .collect();
    assert_eq!(
        rollouts,
        BTreeSet::from([rollout_of(CHOSEN), by_edge, by_source, grandchild])
    );
    assert!(report.excluded_sessions.is_empty());
    let tree = ["child-edge", "child-source", "grandchild", CHOSEN];
    assert_eq!(run.natives(), natives(&tree));
    let text = run.ledger_text();
    assert!(!text.contains(OTHER) && !text.contains("others-child"));

    let mut whole = Run::new();
    whole.ingest(&world, &plain()).unwrap();
    for native in tree {
        let id = world.id(native);
        assert_eq!(run.identity(&id), whole.identity(&id), "{native}");
    }
}

#[test]
fn a_child_whose_parents_rollout_is_gone_is_judged_on_what_the_rows_link() {
    let world = World::new();
    // The middle thread's rollout is gone; its row in the state database
    // still links it to the chosen root, and its child to it.
    world.thread(
        "gone-parent",
        FIXTURE_CWD,
        &spawned_by(CHOSEN),
        Some(CHOSEN),
        false,
    );
    let grandchild = world.thread(
        "grandchild",
        FIXTURE_CWD,
        &spawned_by("gone-parent"),
        Some("gone-parent"),
        true,
    );

    let mut run = Run::new();
    let (report, files) = run
        .ingest(&world, &world.options(taking_in(&[], &[CHOSEN])))
        .unwrap();
    assert!(files_of(&files).contains(&grandchild), "{files:?}");
    assert!(report.excluded_sessions.is_empty(), "{report:?}");
    let mut whole = Run::new();
    whole.ingest(&world, &plain()).unwrap();
    assert_eq!(run.natives(), whole.natives());
    let id = world.id("grandchild");
    assert_eq!(
        run.row(&id).parent_session_id,
        Some(world.id("gone-parent"))
    );
    assert_eq!(run.identity(&id), whole.identity(&id));
}

#[test]
fn an_archived_rollout_is_its_threads_by_name_and_considered_by_its_rostered_path() {
    let world = World::new();
    let other = world.thread(OTHER, "/w/b", "exec", None, true);
    // The chosen thread's rollout moves to the archive, where Codex files it
    // under the same name.
    std::fs::create_dir_all(world.root.join("archived_sessions")).unwrap();
    std::fs::rename(
        world.root.join(rollout_of(CHOSEN)),
        world
            .root
            .join(format!("archived_sessions/{STEM}{CHOSEN}.jsonl")),
    )
    .unwrap();
    let locked = Locked::new(&world.root, &[&other]);

    let mut run = Run::new();
    let (report, files) = run
        .ingest(&world, &world.options(taking_in(&[], &[CHOSEN])))
        .unwrap();
    drop(locked);
    assert_eq!(run.natives(), natives(&[CHOSEN]));
    assert!(!run.message_ids(&world.id(CHOSEN)).is_empty());
    for file in &files {
        assert!(
            report.considered(&CodexAdapter, &file.relative_path),
            "{}",
            file.relative_path
        );
    }
    // A rollout is rostered by its logical path; each of its forms is asked
    // by the same name.
    assert!(report.considered(&CodexAdapter, &rollout_of(CHOSEN)));
    assert!(report.considered(
        &CodexAdapter,
        &format!("archived_sessions/{STEM}{CHOSEN}.jsonl.zst")
    ));
    assert!(!report.considered(
        &CodexAdapter,
        &format!("archived_sessions/{STEM}{OTHER}.jsonl")
    ));
}
