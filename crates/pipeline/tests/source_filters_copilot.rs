//! Copilot under a selection: a session's folder is found by its name alone
//! (`session-state/<id>/`), and the session store every session shares is
//! read in place by statements bound to the chosen sessions, never copied.
//!
//! The sessions are copies of the 1.0.105 fixture's basic chat, each with an
//! id of its own; the store is a copy of that fixture's own store, with the
//! usage rows of both sessions added to the fixture session's. "Never
//! opened" is held by file modes: a file the pass must not open is mode 000
//! for the length of the pass, so any open of it fails the pass.
#![cfg(unix)]

mod locked;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rosetta_adapter_copilot::CopilotAdapter;
use rosetta_capture::{Ledger, LedgerEntry, scan_ledger};
use rosetta_core::ids;
use rosetta_core::rows::{ProjectRow, RuntimeRow, SessionRow};
use rosetta_pipeline::{
    CwdExclusions, EffectiveSelection, FilterSet, IngestOptions, Instrument, MetaReport, Metric,
    PipelineError, Selections, SessionFile, SourceFilters, meta_ingest_into, stream_backfill_into,
};
use rosetta_store::{Store, queries};

const DATA_ROOT: &str = "~/.copilot";
const FIXTURE_HOME: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../groundtruth/copilot/fixtures/1.0.105/basic-chat/copilot-home"
);
const FIXTURE_ID: &str = "5cc9107d-6207-43c8-af86-17bf0ed4af79";
const A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
const B: &str = "bbbbbbbb-0000-4000-8000-000000000002";

struct World {
    _home: tempfile::TempDir,
    root: PathBuf,
    runtime: RuntimeRow,
}

impl World {
    /// The fixture's own store, and sessions `A` and `B` beside it, each
    /// with metered usage rows in the store.
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".copilot");
        std::fs::create_dir_all(&root).unwrap();
        let fixture = Path::new(FIXTURE_HOME);
        std::fs::copy(
            fixture.join("session-store.db"),
            root.join("session-store.db"),
        )
        .unwrap();
        let conn = rusqlite::Connection::open(root.join("session-store.db")).unwrap();
        conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
        for (n, session) in [A, B, A, B].iter().enumerate() {
            conn.execute(
                "INSERT INTO assistant_usage_events
                     (session_id, turn_index, model, input_tokens, output_tokens,
                      total_nano_aiu, created_at)
                 VALUES (?1, ?2, 'gpt-5.6-terra', 100, 10, 1000, ?3)",
                rusqlite::params![session, n as i64, format!("2026-11-03T19:2{n}:00.000Z")],
            )
            .unwrap();
        }
        drop(conn);
        for (session, cwd) in [(A, "/w/a"), (B, "/w/b")] {
            for file in ["events.jsonl", "workspace.yaml"] {
                let text = std::fs::read_to_string(
                    fixture.join(format!("session-state/{FIXTURE_ID}/{file}")),
                )
                .unwrap()
                .replace(FIXTURE_ID, session)
                .replace("<PROJECT>", cwd);
                let path = root.join(format!("session-state/{session}/{file}"));
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            }
        }
        let runtime = RuntimeRow {
            id: ids::runtime_id("copilot", DATA_ROOT),
            kind: "copilot".into(),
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

    fn ingest(
        &mut self,
        world: &World,
        opts: &IngestOptions,
    ) -> Result<(MetaReport, Vec<SessionFile>), PipelineError> {
        let (report, files) = meta_ingest_into(
            &CopilotAdapter,
            &world.runtime,
            &world.root,
            &mut self.store,
            opts,
            &self.instrument,
            Some(&mut self.ledger),
        )?;
        locked::none_met(&self.instrument)?;
        let streamed = stream_backfill_into(
            &CopilotAdapter,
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

    /// The sources the ledger holds raw bytes of, and those bytes rendered.
    fn ledger(&self) -> (BTreeSet<String>, String) {
        let mut sources = BTreeSet::new();
        let mut text = String::new();
        for entry in scan_ledger(&self.ledger_dir).unwrap().entries {
            if let LedgerEntry::Raw {
                source, payload, ..
            } = entry
            {
                text.push_str(&String::from_utf8_lossy(&payload));
                sources.insert(source.relative_path);
            }
        }
        (sources, text)
    }

    fn metric(&self, metric: Metric) -> u64 {
        self.instrument.snapshot().get(metric)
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
    fn new(root: &Path, relative: &[String]) -> Self {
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

fn b_folder() -> Vec<String> {
    ["events.jsonl", "workspace.yaml"]
        .map(|file| format!("session-state/{B}/{file}"))
        .to_vec()
}

#[test]
fn one_of_two_sessions_is_read_by_its_folder_and_the_store_in_place() {
    let world = World::new();
    let locked = Locked::new(&world.root, &b_folder());
    if locked.enforced() {
        assert!(
            Run::new().ingest(&world, &plain()).is_err(),
            "a whole read opens the locked files"
        );
    }
    let mut picked = Run::new();
    let (report, files) = picked
        .ingest(&world, &world.options(taking_in(&[], &[A])))
        .unwrap();
    drop(locked);

    assert_eq!(picked.natives(), [A]);
    assert_eq!((report.files_mismatched, report.sessions_not_found), (0, 0));
    assert!(report.selection_notes("copilot").is_empty());
    // The store was read in place, the chosen session's rows alone.
    assert_eq!(picked.metric(Metric::SqliteCopies), 0);
    assert!(picked.metric(Metric::SqliteInPlaceReads) > 0);
    assert_eq!(picked.metric(Metric::SqliteFullscanSteps), 0);
    let rostered: BTreeSet<&str> = files
        .iter()
        .map(|file| file.relative_path.as_str())
        .collect();
    assert!(rostered.contains(format!("session-store.db#{A}").as_str()));
    let (sources, text) = picked.ledger();
    for source in &sources {
        assert!(source.contains(A), "{source}");
    }
    assert!(!text.contains(B) && !text.contains(FIXTURE_ID), "{text}");

    // A whole read copies the store, and gives the chosen session the same
    // row, project and messages.
    let mut whole = Run::new();
    whole.ingest(&world, &plain()).unwrap();
    assert!(whole.metric(Metric::SqliteCopies) > 0);
    assert!(whole.natives().contains(&B.to_owned()));
    let id = world.id(A);
    let taken = picked.identity(&id);
    assert!(!taken.2.is_empty(), "its messages");
    assert_eq!(taken, whole.identity(&id));
}

#[test]
fn a_project_clause_is_said_skipped_and_the_named_session_is_still_read() {
    let world = World::new();
    let locked = Locked::new(&world.root, &b_folder());

    let mut run = Run::new();
    let (report, _) = run
        .ingest(&world, &world.options(taking_in(&["/w/b"], &[A])))
        .unwrap();
    drop(locked);

    // Nothing on disk is keyed by a working folder: the clause is not
    // applied, never widened.
    assert!(report.project_clause_skipped);
    assert_eq!(report.selection_notes("copilot").len(), 1);
    assert_eq!(run.natives(), [A]);
}
