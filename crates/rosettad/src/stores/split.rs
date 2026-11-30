//! Today's index becomes stores (the split).
//!
//! At the first start of a record of stores over a data root that holds a
//! single-store index (a projection at `--db` and no `<db>.stores/split.json`),
//! each store the record names is built from the OLD LEDGER, never from the
//! agents' files alone: a session whose file the agent has since removed is
//! still in the ledger, and only the ledger can give it to a store.
//!
//! 1. The old projection is served read-only as `_legacy`, last in order, so
//!    every session it holds answers while the stores are built; ownership
//!    prefers a store over it as soon as the store joins.
//! 2. In the daemon's build turn, ONE pass plans and copies: per runtime
//!    ledger it reads every metadata batch for the session facts (native id,
//!    cwd, root, project), gives each top-level session to the first store
//!    whose selection takes it (a child goes with its root), then copies each
//!    raw record, document and generation seal into the ledger of the store
//!    that owns its session, and each metadata batch filtered to that store:
//!    an op that names a session goes with it; a project goes to the stores
//!    that hold a session of it; the runtime row, an asset and a drift go to
//!    every store that holds a session of the runtime. A session no store
//!    takes is copied nowhere and counted (`unassigned_sessions`).
//! 3. Each store's projection is then rebuilt from its own ledger
//!    (`stores::rebuild`), its cursors written at this build's normalizer
//!    versions with their files' tails, so its warm start reads no source
//!    again; the store's folder gets `split-done`, and the store joins.
//! 4. Once every store the split builds has joined (or left the split: a
//!    reload retired it, or a delete removed it, before it joined), the end
//!    runs on a thread of its own after the daemon is ready, never before:
//!    the count is taken while `_legacy` still answers, then `_legacy` leaves
//!    the hub and the served set, the old set is moved under
//!    `<db>.stores/.legacy/` (never the lock, never `.stores`, never the
//!    parent), and `<db>.stores/split.json` records the end. An end that
//!    fails is said, `_legacy` is served again from wherever its projection
//!    is, and the next start ends the split. The remnant is kept until it is
//!    deleted by name (`POST /api/stores/_legacy/delete`, refused while the
//!    split runs); nothing ever writes to it.
//!
//! Interrupted, the next start finds no `split.json` and redoes every store
//! that has no `split-done`: a folder the split began (`split-started`) is
//! removed and built again, so a half-copied ledger is never kept. The old
//! set is only read, so it is byte for byte what it was. Whatever of the old
//! set is still at today's paths, or under `.legacy` with no `split.json`
//! (an end stopped part way), the split is running: the end moves what is
//! left. The split is one way: no older daemon reads the data root
//! afterwards.
//!
//! The end counts `unassigned_sessions` from the disk, never from the copy
//! alone: every top-level session of the old projection or the old ledger
//! that no store's projection holds. A start that only ends the split, a
//! store kept as it was, a record changed between two starts of one split:
//! each is counted the same. When part of the old set cannot be read (a
//! runtime ledger passed over, a staged generation, a segment that ends in
//! damage, so its later entries reached no store) and the count found
//! nothing, it says one, so the remnant is never taken for empty.
//!
//! A runtime ledger the copy cannot name or read is passed over with a line:
//! its sessions stay in the remnant and are counted. A store the copy cannot
//! write fails alone (it keeps `split-started`, so the next start builds it
//! again, and what it had copied is removed at once); the others are built
//! and join. Before it copies, the split measures the stores' volume: one
//! with less room than the old set's size copies nothing that start, so a
//! disk is never filled by a copy that cannot finish.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use rosetta_capture::{Ledger, LedgerEntry, SourceDef, visit_ledger};
use rosetta_core::IngestOp;
use rosetta_pipeline::{LEDGER_META_SCHEMA_VERSION, LedgerMetadata};
use rosetta_protocol::{LegacyState, LegacyStore, SplitState, StoreSplit};
use rosetta_server::StoreSelection;
use serde_json::json;

use crate::runtime_ledger::{ledger_runtimes_each, open_runtime_ledger};
use crate::stores::Record;
use crate::stores::paths::{LegacyPaths, StorePaths, stores_root};
use crate::stores::selection_impl::RecordSelection;
use crate::stores::set::Stores;

/// `<db>.stores/split.json`: the split's end.
pub(crate) const SPLIT_FILE: &str = "split.json";
/// In a store's folder: the split began building it here.
const STARTED: &str = "split-started";
/// In a store's folder: the split built it, and its projection is in place.
const DONE: &str = "split-done";

/// Where the split stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The stores are being built; `_legacy` is served.
    Running,
    /// This daemon finished it: the remnant is under `.legacy`.
    Done,
    /// An earlier daemon finished it.
    Kept,
}

#[derive(Debug)]
struct State {
    phase: Phase,
    /// Stores rebuilt from their copy.
    built: BTreeSet<String>,
    /// Stores rebuilt and joined.
    joined: BTreeSet<String>,
    /// While running, what the copy's plan gave no store; at the end, the
    /// count from the disk.
    unassigned: u64,
    /// Whether `_legacy` is in the served set.
    legacy_served: bool,
    /// The remnant's size, once measured.
    legacy_bytes: Option<u64>,
    /// What the copy of this start read of the old ledger.
    ledgered: Option<Ledgered>,
    /// Stores this start builds that left the split before they joined.
    dropped: BTreeSet<String>,
    /// The end was begun (it is begun once a start).
    ending: bool,
}

/// The old ledger's top-level sessions, as a walk of it found them.
#[derive(Debug, Clone, Default)]
struct Ledgered {
    roots: BTreeSet<String>,
    /// A runtime ledger the walk could not name or read.
    unread: bool,
    /// A segment that ends in damage (a frame whose checksum fails, a
    /// corrupt container): what follows it in that segment reached no store.
    torn: bool,
}

/// What the copy gave the stores this start builds.
#[derive(Debug, Clone, Default)]
pub(crate) struct Copied {
    /// The stores the copy gave a ledger.
    pub(crate) stores: BTreeSet<String>,
    /// The stores the copy could not write, with the error: each fails alone.
    pub(crate) failed: BTreeMap<String, String>,
}

/// The split of this start, shared by the stores' engine threads, the list
/// and the delete door.
#[derive(Debug)]
pub(crate) struct Split {
    db: PathBuf,
    legacy_ledger: PathBuf,
    /// Every store the record names, in order: each is built now, or was by
    /// an earlier start.
    total: Vec<String>,
    /// The stores this start builds.
    builds: BTreeSet<String>,
    state: Mutex<State>,
    /// The copy, made once by the first store that gets the build turn.
    copy: Mutex<Option<Copied>>,
}

/// The old index's ledger: today's function of `--db`.
pub(crate) fn legacy_ledger(db: &Path) -> PathBuf {
    db.with_extension("ledger")
}

/// Look at the data root before any engine starts: the split this start runs,
/// a remnant an earlier start left, or nothing. The caller holds the home's
/// projection lock.
pub(crate) fn run_if_needed(db: &Path, record: &Record) -> Result<Option<Split>, String> {
    if record.format1.is_some() {
        return Ok(None);
    }
    // A recovery of an incomplete first projection that a start interrupted
    // is finished before the split decides anything: the set it names is
    // retired whole, and the split is decided on what is left.
    if crate::sidecar(db, ".restart.json").exists() {
        match crate::recovery::restart_incomplete_projection(db, &legacy_ledger(db)) {
            Ok(Some(recovery)) => println!(
                "recovery: archived incomplete projection at {} before the split",
                recovery.path.display()
            ),
            Ok(None) => {}
            Err(error) => {
                println!(
                    "split: not run; the interrupted recovery of {} did not finish: {error}",
                    db.display()
                );
                return Ok(None);
            }
        }
    }
    let root = stores_root(db);
    let legacy = LegacyPaths::of(db, &legacy_ledger(db));
    if root.join(SPLIT_FILE).exists() {
        if !legacy.folder.is_dir() {
            return Ok(None);
        }
        return Ok(Some(Split::new(db, record, BTreeSet::new(), Phase::Kept)));
    }
    if !left_behind(db, &legacy) {
        return Ok(None);
    }
    let mut builds = BTreeSet::new();
    for store in &record.stores {
        let Some(folder) = StorePaths::of(db, &store.name).folder else {
            continue;
        };
        if folder.join(DONE).is_file() {
            continue;
        }
        if folder.join(STARTED).is_file() {
            // Half built by a start that did not finish: built again whole.
            std::fs::remove_dir_all(&folder).map_err(|error| {
                format!(
                    "removing the half-built store {}: {error}",
                    folder.display()
                )
            })?;
        } else if folder_holds_anything(&folder) {
            println!(
                "store {:?}: its folder was there before the split; it is kept as it is",
                store.name
            );
            continue;
        }
        builds.insert(store.name.clone());
    }
    println!(
        "split: the index at {} becomes {} stores ({} to build); it is served as _legacy meanwhile",
        db.display(),
        record.stores.len(),
        builds.len()
    );
    Ok(Some(Split::new(db, record, builds, Phase::Running)))
}

/// Whether anything of an old index is left for a split to take: its
/// projection or its ledger (or a staged generation of it) at today's
/// paths, or an end that began moving it under `.legacy`.
fn left_behind(db: &Path, legacy: &LegacyPaths) -> bool {
    let ledger = legacy_ledger(db);
    db.is_file()
        || ledger.is_dir()
        || crate::cold_stage::staged_path(&ledger).is_ok_and(|staged| staged.is_dir())
        || legacy.folder.is_dir()
}

fn folder_holds_anything(folder: &Path) -> bool {
    std::fs::read_dir(folder).is_ok_and(|mut entries| entries.next().is_some())
}

impl Split {
    fn new(db: &Path, record: &Record, builds: BTreeSet<String>, phase: Phase) -> Self {
        let legacy_bytes = (phase == Phase::Kept)
            .then(|| folder_bytes(&LegacyPaths::of(db, &legacy_ledger(db)).folder));
        Self {
            db: db.to_path_buf(),
            legacy_ledger: legacy_ledger(db),
            total: record
                .stores
                .iter()
                .map(|store| store.name.clone())
                .collect(),
            builds,
            state: Mutex::new(State {
                phase,
                built: BTreeSet::new(),
                joined: BTreeSet::new(),
                unassigned: 0,
                legacy_served: false,
                legacy_bytes,
                ledgered: None,
                dropped: BTreeSet::new(),
                ending: false,
            }),
            copy: Mutex::new(None),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the stores are still being built.
    pub(crate) fn running(&self) -> bool {
        self.state().phase == Phase::Running
    }

    /// The old projection, served as `_legacy` while the split runs: at
    /// today's path, or under `.legacy` when an end began moving the set.
    pub(crate) fn legacy_db(&self) -> PathBuf {
        self.projection_now().unwrap_or_else(|| self.db.clone())
    }

    /// Where the old projection is now, if anywhere.
    fn projection_now(&self) -> Option<PathBuf> {
        if self.db.is_file() {
            return Some(self.db.clone());
        }
        let moved = self.moved(&self.db)?;
        moved.is_file().then_some(moved)
    }

    /// Where the old ledger is now: at today's path, or under `.legacy`.
    fn ledger_now(&self) -> PathBuf {
        if self.legacy_ledger.is_dir() {
            return self.legacy_ledger.clone();
        }
        self.moved(&self.legacy_ledger)
            .filter(|moved| moved.is_dir())
            .unwrap_or_else(|| self.legacy_ledger.clone())
    }

    /// Where the end moves `part` of the old set.
    fn moved(&self, part: &Path) -> Option<PathBuf> {
        Some(
            LegacyPaths::of(&self.db, &self.legacy_ledger)
                .folder
                .join(part.file_name()?),
        )
    }

    /// Whether `_legacy` is in the served set (the hub's order ends with it).
    pub(crate) fn legacy_served(&self) -> bool {
        self.state().legacy_served
    }

    pub(crate) fn set_legacy_served(&self, served: bool) {
        self.state().legacy_served = served;
    }

    /// Whether this start builds store `name` from the old ledger.
    pub(crate) fn builds(&self, name: &str) -> bool {
        self.builds.contains(name)
    }

    /// Whether `name` still waits for its copy and its rebuild: listed
    /// `splitting`.
    pub(crate) fn splitting(&self, name: &str) -> bool {
        let state = self.state();
        self.builds(name)
            && state.phase == Phase::Running
            && !state.built.contains(name)
            && !state.dropped.contains(name)
    }

    /// Whether an engine of store `name` started now is built by the split:
    /// it is one this start builds, and it has not left the split (a store
    /// a reload names again after it left starts as any new store does).
    pub(crate) fn building(&self, name: &str) -> bool {
        self.builds(name) && !self.state().dropped.contains(name)
    }

    /// The copy into every store this start builds, made by the first caller
    /// (in the build turn of store `turn`); a later caller is given its
    /// outcome. Answers the stores the copy gave a ledger, and those it
    /// could not write.
    pub(crate) fn copy_once(&self, record: &Record, stop: &AtomicBool, turn: &str) -> Copied {
        let mut copy = self.copy.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(outcome) = copy.as_ref() {
            return outcome.clone();
        }
        let outcome = self.copy(record, stop, turn);
        // A stopped copy is made again by the next store to get the turn, or
        // at the next start; it begins each store's ledger again.
        if !stop.load(Ordering::SeqCst) {
            *copy = Some(outcome.clone());
        }
        outcome
    }

    fn copy(&self, record: &Record, stop: &AtomicBool, turn: &str) -> Copied {
        self.copy_with(record, stop, turn, free_bytes(&stores_root(&self.db)))
    }

    /// The copy, with the bytes free on the stores' volume (`None` where the
    /// platform does not say).
    fn copy_with(
        &self,
        record: &Record,
        stop: &AtomicBool,
        turn: &str,
        free: Option<u64>,
    ) -> Copied {
        println!(
            "split: copying the old ledger into the stores, in the build turn of store {turn:?}"
        );
        let selections: Vec<(String, RecordSelection)> = record
            .stores
            .iter()
            .map(|store| (store.name.clone(), RecordSelection::of(record, &store.name)))
            .collect();
        let mut copied = Copied::default();
        let mut ledgered = Ledgered::default();
        let ledger = self.ledger_now();
        if !ledger.is_dir() {
            println!(
                "split: no ledger at {}; every store is built from its sources",
                ledger.display()
            );
            self.state().ledgered = Some(ledgered);
            return copied;
        }
        // Nothing of this start is built yet: a store ledger here is a
        // stopped copy's, begun again.
        for name in &self.builds {
            let begun = StorePaths::of(&self.db, name).ledger;
            if begun.exists()
                && let Err(error) = std::fs::remove_dir_all(&begun)
            {
                copied.failed.insert(
                    name.clone(),
                    format!("split: beginning {} again: {error}", begun.display()),
                );
            }
        }
        // Each store's copy and its rebuilt projection are written beside the
        // old set, which stays until the end: a volume with less room than
        // the old set's size copies nothing this start.
        if let Some(free) = free
            && let Err(short) = room(self.old_set_bytes(), free)
        {
            println!(
                "split: {short}; nothing is copied this start, the old index stays served, and the next start measures again"
            );
            for name in &self.builds {
                println!("store {name:?}: {short}; it is built again at the next start");
                copied
                    .failed
                    .insert(name.clone(), format!("split: {short}"));
            }
            return copied;
        }
        let runtimes = match ledger_runtimes_each(&ledger, &crate::registry(), None) {
            Ok(runtimes) => runtimes,
            Err(error) => {
                println!("split: {error}; the old ledger stays in the remnant");
                ledgered.unread = true;
                self.state().ledgered = Some(ledgered);
                return copied;
            }
        };
        let mut unassigned = 0;
        for entry in runtimes {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    println!("split: {error}; its sessions stay in the remnant");
                    ledgered.unread = true;
                    continue;
                }
            };
            let (facts, torn) = match session_facts(&entry.dir, stop) {
                Ok(read) => read,
                Err(_) if stop.load(Ordering::SeqCst) => return copied,
                Err(error) => {
                    println!("{error}; its sessions stay in the remnant");
                    ledgered.unread = true;
                    continue;
                }
            };
            if torn {
                say_torn(&entry.dir);
                ledgered.torn = true;
            }
            ledgered.roots.extend(
                facts
                    .iter()
                    .filter(|(id, fact)| **id == fact.root)
                    .map(|(id, _)| id.clone()),
            );
            let plan = Plan::of(&entry.runtime.id, &facts, &selections);
            unassigned += plan.unassigned;
            let mut ledgers: BTreeMap<usize, Ledger> = BTreeMap::new();
            for &store in &plan.stores {
                let name = &selections[store].0;
                if !self.building(name) || copied.failed.contains_key(name) {
                    continue;
                }
                match self.begin(name, &entry.runtime) {
                    Ok(ledger) => {
                        ledgers.insert(store, ledger);
                        copied.stores.insert(name.clone());
                    }
                    Err(error) => {
                        copied.failed.insert(name.clone(), error);
                    }
                }
            }
            if ledgers.is_empty() {
                continue;
            }
            let mut failed: BTreeMap<usize, String> = BTreeMap::new();
            let walked = visit_ledger::<Failed, _>(&entry.dir, |item| {
                if stop.load(Ordering::SeqCst) {
                    return Err(Failed("the split was stopped".to_string()));
                }
                plan.copy(item, &mut ledgers, &mut failed).map_err(Failed)
            });
            if stop.load(Ordering::SeqCst) {
                return copied;
            }
            if !torn && walked.as_ref().is_ok_and(|visit| visit.torn_segments > 0) {
                say_torn(&entry.dir);
                ledgered.torn = true;
            }
            for (store, mut ledger) in ledgers {
                if let Err(error) = ledger.flush() {
                    failed.entry(store).or_insert_with(|| error.to_string());
                }
            }
            if let Err(Failed(error)) = walked {
                // Every store that took from this runtime holds part of it.
                for &store in &plan.stores {
                    failed.entry(store).or_insert_with(|| error.clone());
                }
            }
            for (store, error) in failed {
                let name = &selections[store].0;
                if copied.stores.contains(name) {
                    copied.failed.insert(
                        name.clone(),
                        format!("split: copying {}: {error}", entry.dir.display()),
                    );
                }
            }
        }
        // What a failed store had copied is removed at once (its folder keeps
        // `split-started`): a copy that failed on a full disk never keeps the
        // disk full until the next start.
        for (name, error) in &copied.failed {
            let begun = StorePaths::of(&self.db, name).ledger;
            let freed = if begun.is_dir() {
                let bytes = folder_bytes(&begun);
                match std::fs::remove_dir_all(&begun) {
                    Ok(()) => format!("; what it had copied is removed ({bytes} bytes freed)"),
                    Err(remove) => {
                        format!(
                            "; what it had copied stays at {}: {remove}",
                            begun.display()
                        )
                    }
                }
            } else {
                String::new()
            };
            println!("store {name:?}: {error}{freed}; it is built again at the next start");
            copied.stores.remove(name);
        }
        let mut state = self.state();
        state.unassigned = unassigned;
        state.ledgered = Some(ledgered);
        copied
    }

    /// Store `name`'s folder, marked begun, and its ledger of `runtime`.
    fn begin(
        &self,
        name: &str,
        runtime: &rosetta_core::rows::RuntimeRow,
    ) -> Result<Ledger, String> {
        let paths = StorePaths::of(&self.db, name);
        let folder = paths.folder.as_ref().expect("a named store has a folder");
        std::fs::create_dir_all(folder)
            .map_err(|error| format!("creating {}: {error}", folder.display()))?;
        std::fs::write(folder.join(STARTED), b"")
            .map_err(|error| format!("marking {}: {error}", folder.display()))?;
        open_runtime_ledger(&paths.ledger, runtime)
    }

    /// Store `name` was rebuilt from its copy: marked, so a later start never
    /// builds it again.
    pub(crate) fn built(&self, name: &str) -> Result<(), String> {
        let folder = StorePaths::of(&self.db, name)
            .folder
            .expect("a named store has a folder");
        std::fs::create_dir_all(&folder)
            .and_then(|()| std::fs::write(folder.join(DONE), b""))
            .map_err(|error| format!("marking {}: {error}", folder.display()))?;
        self.state().built.insert(name.to_string());
        Ok(())
    }

    /// Store `name` joined.
    pub(crate) fn joined(&self, name: &str) {
        let mut state = self.state();
        if state.phase == Phase::Running && self.builds(name) && !state.dropped.contains(name) {
            state.joined.insert(name.to_string());
        }
    }

    /// Store `name` left the split before it joined: a reload retired it, or
    /// a delete removed it, and its engine is stopped. The split no longer
    /// waits for it, and it is counted in neither `stores_done` nor
    /// `stores_total`; a session it was to hold is counted at the end unless
    /// another store holds it.
    pub(crate) fn dropped(&self, name: &str) {
        let mut state = self.state();
        if state.phase == Phase::Running && self.builds(name) && !state.joined.contains(name) {
            state.dropped.insert(name.to_string());
        }
    }

    /// Whether the end is due, the first time it is: every store this start
    /// builds has joined or left the split (at once when it builds none).
    /// The caller then ends the split; an end that fails is not begun again
    /// by this start.
    pub(crate) fn take_end(&self) -> bool {
        let mut state = self.state();
        let settled = self
            .builds
            .iter()
            .all(|name| state.joined.contains(name) || state.dropped.contains(name));
        if state.phase != Phase::Running || state.ending || !settled {
            return false;
        }
        state.ending = true;
        true
    }

    /// The end's count, taken before anything moves and while `_legacy` is
    /// still served. `None` when `stop` came first: nothing has moved, and
    /// the next start ends the split.
    pub(crate) fn count_for_end(&self, stop: &AtomicBool) -> Option<u64> {
        let unassigned = self.count_unassigned(stop)?;
        (!stop.load(Ordering::SeqCst)).then_some(unassigned)
    }

    /// The end, once `_legacy` left the hub and the served set: the old set
    /// moves under `.legacy`, then `split.json` records the end with
    /// `unassigned` (`count_for_end`).
    pub(crate) fn finish(&self, unassigned: u64) -> Result<(), String> {
        let stores: Vec<String> = {
            let state = self.state();
            self.total
                .iter()
                .filter(|name| !state.dropped.contains(*name))
                .cloned()
                .collect()
        };
        let legacy = LegacyPaths::of(&self.db, &self.legacy_ledger);
        std::fs::create_dir_all(&legacy.folder)
            .map_err(|error| format!("creating {}: {error}", legacy.folder.display()))?;
        for (from, to) in &legacy.moves {
            if std::fs::symlink_metadata(from).is_err() {
                continue;
            }
            std::fs::rename(from, to).map_err(|error| {
                format!("moving {} to {}: {error}", from.display(), to.display())
            })?;
        }
        sync_directory(&legacy.folder)?;
        if let Some(parent) = self.db.parent() {
            sync_directory(parent)?;
        }
        let root = stores_root(&self.db);
        let end = json!({
            "format": 1,
            "unassigned_sessions": unassigned,
            "stores": stores,
        });
        let temp = root.join(format!(".{SPLIT_FILE}.tmp"));
        std::fs::write(&temp, serde_json::to_vec_pretty(&end).unwrap_or_default())
            .and_then(|()| std::fs::rename(&temp, root.join(SPLIT_FILE)))
            .map_err(|error| format!("writing {}: {error}", root.join(SPLIT_FILE).display()))?;
        sync_directory(&root)?;
        let bytes = folder_bytes(&legacy.folder);
        let mut state = self.state();
        state.phase = Phase::Done;
        state.unassigned = unassigned;
        state.legacy_bytes = Some(bytes);
        println!(
            "milestone: split-done stores={} unassigned_sessions={unassigned}",
            stores.len()
        );
        Ok(())
    }

    /// The top-level sessions of the old set that no store's projection
    /// holds: of the old projection, wherever it is now, and of the old
    /// ledger (as this start's copy read it, or read now when no copy ran).
    /// When part of the old set could not be read and nothing was found, the
    /// count is one: the remnant is never taken for one that holds nothing.
    /// `None` when `stop` came during the read of the old ledger.
    fn count_unassigned(&self, stop: &AtomicBool) -> Option<u64> {
        let mut old = BTreeSet::new();
        let projection = match self.projection_now() {
            None => Read::Absent,
            Some(path) => match top_level_sessions(&path) {
                Ok(ids) => {
                    old.extend(ids);
                    Read::Whole
                }
                Err(error) => {
                    println!("split: counting the old projection: {error}");
                    Read::Unreadable
                }
            },
        };
        let cached = self.state().ledgered.clone();
        let ledgered = match cached {
            Some(ledgered) => ledgered,
            None => self.read_ledger(stop)?,
        };
        old.extend(ledgered.roots.iter().cloned());
        let ledger = self.ledger_now();
        let staged = crate::cold_stage::staged_path(&self.legacy_ledger).is_ok_and(|staged| {
            staged.is_dir() || self.moved(&staged).is_some_and(|moved| moved.is_dir())
        });
        // A projection read whole does not make the count complete: a runtime
        // ledger passed over or a staged generation can hold a session it
        // does not, and a segment that ends in damage leaves its later
        // entries (a session's later turns among them) in no store, while
        // the store holds the session by its id.
        let complete = !ledgered.torn
            && match projection {
                Read::Whole | Read::Absent => !ledgered.unread && !staged,
                Read::Unreadable => ledger.is_dir() && !ledgered.unread,
            };
        let held = self.held_sessions();
        let mut unassigned = old.difference(&held).count() as u64;
        if !complete && unassigned == 0 {
            println!(
                "split: part of the old index could not be read; its remnant is counted as holding a session no store took"
            );
            unassigned = 1;
        }
        Some(unassigned)
    }

    /// Every runtime ledger of the old ledger, read for its top-level
    /// sessions alone (a start that ends the split without copying). `None`
    /// when `stop` came first.
    fn read_ledger(&self, stop: &AtomicBool) -> Option<Ledgered> {
        let mut ledgered = Ledgered::default();
        let ledger = self.ledger_now();
        if !ledger.is_dir() {
            return Some(ledgered);
        }
        let Ok(runtimes) = ledger_runtimes_each(&ledger, &crate::registry(), None) else {
            ledgered.unread = true;
            return Some(ledgered);
        };
        for entry in runtimes {
            let read = entry.and_then(|entry| {
                session_facts(&entry.dir, stop).map(|(facts, torn)| (entry.dir, facts, torn))
            });
            match read {
                Ok((dir, facts, torn)) => {
                    if torn {
                        say_torn(&dir);
                        ledgered.torn = true;
                    }
                    ledgered.roots.extend(
                        facts
                            .into_iter()
                            .filter(|(id, fact)| *id == fact.root)
                            .map(|(id, _)| id),
                    );
                }
                Err(_) if stop.load(Ordering::SeqCst) => return None,
                Err(error) => {
                    println!("split: counting the old ledger: {error}");
                    ledgered.unread = true;
                }
            }
        }
        Some(ledgered)
    }

    /// The bytes of the old set the stores are built from (the projection
    /// with its sidecars, the ledger, the search sidecar, the media members),
    /// wherever each part is now. A staged generation is not copied.
    fn old_set_bytes(&self) -> u64 {
        let staged = crate::cold_stage::staged_path(&self.legacy_ledger).ok();
        LegacyPaths::of(&self.db, &self.legacy_ledger)
            .moves
            .iter()
            .filter(|(from, _)| staged.as_ref() != Some(from))
            .map(|(from, to)| {
                let part = if std::fs::symlink_metadata(from).is_ok() {
                    from
                } else {
                    to
                };
                match std::fs::metadata(part) {
                    Ok(meta) if meta.is_dir() => folder_bytes(part),
                    Ok(meta) => meta.len(),
                    Err(_) => 0,
                }
            })
            .sum()
    }
    /// Every session id a store folder's projection holds.
    fn held_sessions(&self) -> BTreeSet<String> {
        let mut held = BTreeSet::new();
        for name in Stores::folders(&stores_root(&self.db)) {
            let db = StorePaths::of(&self.db, &name).db;
            if !db.is_file() {
                continue;
            }
            match session_ids(&db, "SELECT id FROM session") {
                Ok(ids) => held.extend(ids),
                Err(error) => println!("split: reading store {name:?}: {error}"),
            }
        }
        held
    }

    /// `legacy` of `GET /api/stores`.
    pub(crate) fn legacy(&self) -> Option<LegacyStore> {
        let state = self.state();
        match state.phase {
            Phase::Running => Some(LegacyStore {
                state: LegacyState::Serving,
                bytes: None,
            }),
            Phase::Done | Phase::Kept => LegacyPaths::of(&self.db, &self.legacy_ledger)
                .folder
                .is_dir()
                .then_some(LegacyStore {
                    state: LegacyState::Kept,
                    bytes: state.legacy_bytes,
                }),
        }
    }

    /// `split` of `GET /api/stores`.
    pub(crate) fn progress(&self) -> Option<StoreSplit> {
        let state = self.state();
        let split_state = match state.phase {
            Phase::Running => SplitState::Running,
            Phase::Done => SplitState::Done,
            Phase::Kept => return None,
        };
        // Over the stores still in the split: one that left it before it
        // joined is counted in neither figure.
        let built_before = self.total.len() - self.builds.len();
        Some(StoreSplit {
            state: split_state,
            stores_done: u32::try_from(built_before + state.joined.len()).unwrap_or(u32::MAX),
            stores_total: u32::try_from(self.total.len() - state.dropped.len()).unwrap_or(u32::MAX),
            unassigned_sessions: state.unassigned,
        })
    }
}

/// What a session's metadata says, for the split's choice of its store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    pub(crate) native: String,
    pub(crate) cwd: Option<String>,
    pub(crate) root: String,
    pub(crate) project: Option<String>,
}

/// Every session's facts in one runtime ledger: the last metadata row of
/// each session wins, as in the projection. Answers too whether a segment
/// ended in damage.
fn session_facts(dir: &Path, stop: &AtomicBool) -> Result<(BTreeMap<String, Facts>, bool), String> {
    let mut facts = BTreeMap::new();
    let visit = visit_ledger::<Failed, _>(dir, |entry| {
        if stop.load(Ordering::SeqCst) {
            return Err(Failed("the split was stopped".to_string()));
        }
        if let LedgerEntry::Meta { payload, .. } = entry {
            let meta =
                LedgerMetadata::decode(&payload).map_err(|error| Failed(error.to_string()))?;
            for op in meta.ops {
                if let IngestOp::SessionMeta(row) = op {
                    facts.insert(
                        row.id,
                        Facts {
                            native: row.native_session_id,
                            cwd: row.cwd,
                            root: row.root_session_id,
                            project: row.project_id,
                        },
                    );
                }
            }
        }
        Ok(())
    })
    .map_err(|Failed(error)| format!("split: reading {}: {error}", dir.display()))?;
    Ok((facts, visit.torn_segments > 0))
}

/// The line for a runtime ledger with a segment that ends in damage.
fn say_torn(dir: &Path) {
    println!(
        "split: a segment of {} ends in damage; what follows it there reached no store, and the remnant keeps it",
        dir.display()
    );
}

/// Whether a volume with `free` bytes has room for what the split writes
/// beside an old set of `needed` bytes (each store's copy of its part of the
/// ledger, then its projection and search rebuilt: about the old set's size
/// again). Answers why not.
pub(crate) fn room(needed: u64, free: u64) -> Result<(), String> {
    if free >= needed {
        return Ok(());
    }
    Err(format!(
        "the stores need about {needed} bytes beside the old index and its volume has {free} free"
    ))
}

/// The bytes free to this user on the volume that holds `path`, where the
/// platform says (macOS); elsewhere unknown, and the copy is not measured.
#[cfg(target_os = "macos")]
fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `path` is NUL-terminated and outlives the call; `stat` is a
    // plain C struct the call fills.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    Some(stat.f_bavail.saturating_mul(u64::from(stat.f_bsize)))
}

#[cfg(not(target_os = "macos"))]
fn free_bytes(_path: &Path) -> Option<u64> {
    None
}
/// How a part of the old set was read for the count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Read {
    Absent,
    Whole,
    Unreadable,
}

/// The top-level session ids of the projection at `db`, read only.
fn top_level_sessions(db: &Path) -> Result<Vec<String>, String> {
    session_ids(db, "SELECT id FROM session WHERE id = root_session_id")
}

fn session_ids(db: &Path, sql: &str) -> Result<Vec<String>, String> {
    let conn = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("opening {}: {error}", db.display()))?;
    let mut statement = conn
        .prepare(sql)
        .map_err(|error| format!("reading {}: {error}", db.display()))?;
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(|error| format!("reading {}: {error}", db.display()))
}

/// A ledger walk's error: the ledger's own, or the split's.
struct Failed(String);

impl From<rosetta_capture::CaptureError> for Failed {
    fn from(error: rosetta_capture::CaptureError) -> Self {
        Self(error.to_string())
    }
}

/// One runtime's sessions given to the stores (by index into the record's
/// stores), and how its ledger's entries follow them.
#[derive(Debug, Default)]
pub(crate) struct Plan {
    /// Session id (roots and children) → store.
    pub(crate) owner: BTreeMap<String, usize>,
    /// Project id → the stores that hold a session of it.
    pub(crate) projects: BTreeMap<String, BTreeSet<usize>>,
    /// The stores that hold a session of this runtime.
    pub(crate) stores: BTreeSet<usize>,
    /// Top-level sessions no store takes.
    pub(crate) unassigned: u64,
}

impl Plan {
    /// Each top-level session goes to the first store whose selection takes
    /// it (the record's selections already leave out what an earlier store
    /// takes); a child goes with its root, never by its own facts.
    pub(crate) fn of<S: StoreSelection>(
        runtime: &str,
        facts: &BTreeMap<String, Facts>,
        selections: &[(String, S)],
    ) -> Self {
        let mut plan = Self::default();
        for (id, fact) in facts.iter().filter(|(id, fact)| **id == fact.root) {
            match selections.iter().position(|(_, selection)| {
                selection.selects(runtime, &fact.native, fact.cwd.as_deref())
            }) {
                Some(store) => {
                    plan.owner.insert(id.clone(), store);
                }
                None => plan.unassigned += 1,
            }
        }
        for (id, fact) in facts.iter().filter(|(id, fact)| **id != fact.root) {
            if let Some(&store) = plan.owner.get(&fact.root) {
                plan.owner.insert(id.clone(), store);
            }
        }
        for (id, &store) in &plan.owner {
            plan.stores.insert(store);
            if let Some(project) = facts.get(id).and_then(|fact| fact.project.clone()) {
                plan.projects.entry(project).or_default().insert(store);
            }
        }
        plan
    }

    fn owner_of(&self, source: &SourceDef) -> Option<usize> {
        self.owner.get(&source.session_id).copied()
    }

    /// The stores an op goes to: a session's op with its session; a project
    /// to the stores holding a session of it; the runtime row, an asset and a
    /// drift to every store that holds a session of the runtime.
    pub(crate) fn op_stores(&self, op: &IngestOp) -> BTreeSet<usize> {
        if let Some(session) = op.named_session() {
            return self.owner.get(session).copied().into_iter().collect();
        }
        match op {
            IngestOp::Project(project) => {
                self.projects.get(&project.id).cloned().unwrap_or_default()
            }
            _ => self.stores.clone(),
        }
    }

    /// A metadata batch, filtered per store: `(store, schema version,
    /// payload)`. A batch whose every op and requirement goes to one store
    /// keeps its own bytes.
    pub(crate) fn route_meta(
        &self,
        schema_version: u32,
        payload: &str,
    ) -> Result<Vec<(usize, u32, String)>, String> {
        let meta = LedgerMetadata::decode(payload).map_err(|error| error.to_string())?;
        let (count, requirements) = (meta.ops.len(), meta.required_sources.len());
        let mut ops: BTreeMap<usize, Vec<IngestOp>> = BTreeMap::new();
        let mut required: BTreeMap<usize, Vec<_>> = BTreeMap::new();
        for op in meta.ops {
            for store in self.op_stores(&op) {
                ops.entry(store).or_default().push(op.clone());
            }
        }
        for requirement in meta.required_sources {
            if let Some(&store) = self.owner.get(&requirement.session_id) {
                required.entry(store).or_default().push(requirement);
            }
        }
        let stores: BTreeSet<usize> = ops.keys().chain(required.keys()).copied().collect();
        if let [store] = stores.iter().copied().collect::<Vec<_>>()[..]
            && ops.get(&store).map_or(0, Vec::len) == count
            && required.get(&store).map_or(0, Vec::len) == requirements
        {
            return Ok(vec![(store, schema_version, payload.to_string())]);
        }
        stores
            .into_iter()
            .map(|store| {
                let batch = LedgerMetadata {
                    ops: ops.remove(&store).unwrap_or_default(),
                    required_sources: required.remove(&store).unwrap_or_default(),
                };
                serde_json::to_string(&batch)
                    .map(|text| (store, LEDGER_META_SCHEMA_VERSION, text))
                    .map_err(|error| error.to_string())
            })
            .collect()
    }

    /// One ledger entry into the ledger of the store it belongs to, when this
    /// start builds that store (`ledgers` holds only those). A store whose
    /// ledger refuses a write leaves `ledgers` for `failed`; the others go
    /// on. An entry that cannot be read is an error of the walk.
    fn copy(
        &self,
        entry: LedgerEntry,
        ledgers: &mut BTreeMap<usize, Ledger>,
        failed: &mut BTreeMap<usize, String>,
    ) -> Result<(), String> {
        match entry {
            LedgerEntry::Raw {
                source,
                generation,
                start_offset,
                payload,
            } => {
                if let Some(store) = self.owner_of(&source) {
                    write(ledgers, failed, store, |ledger| {
                        ledger.append_raw(&source, generation, [(start_offset, payload)])
                    });
                }
            }
            LedgerEntry::Document {
                source,
                generation,
                start_offset,
                document,
            } => {
                if let Some(store) = self.owner_of(&source) {
                    write(ledgers, failed, store, |ledger| {
                        ledger.append_document(&source, generation, start_offset, document)
                    });
                }
            }
            LedgerEntry::GenerationComplete {
                source,
                generation,
                normalizer_version,
                normalized_clean,
            } => {
                if let Some(store) = self.owner_of(&source) {
                    write(ledgers, failed, store, |ledger| {
                        ledger.complete_generation(
                            &source,
                            generation,
                            normalizer_version,
                            normalized_clean,
                        )
                    });
                }
            }
            LedgerEntry::Meta {
                schema_version,
                payload,
            } => {
                for (store, version, text) in self.route_meta(schema_version, &payload)? {
                    write(ledgers, failed, store, |ledger| {
                        ledger.append_meta(version, &text)
                    });
                }
            }
        }
        Ok(())
    }
}

/// One write into store `store`'s ledger, when it is still copied to.
fn write<T>(
    ledgers: &mut BTreeMap<usize, Ledger>,
    failed: &mut BTreeMap<usize, String>,
    store: usize,
    op: impl FnOnce(&mut Ledger) -> Result<T, rosetta_capture::CaptureError>,
) {
    let Some(ledger) = ledgers.get_mut(&store) else {
        return;
    };
    if let Err(error) = op(ledger) {
        failed.insert(store, error.to_string());
        ledgers.remove(&store);
    }
}

/// The bytes of every file under `folder`.
fn folder_bytes(folder: &Path) -> u64 {
    std::fs::read_dir(folder)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| match entry.file_type() {
                    Ok(kind) if kind.is_dir() => folder_bytes(&entry.path()),
                    Ok(_) => entry.metadata().map_or(0, |meta| meta.len()),
                    Err(_) => 0,
                })
                .sum()
        })
        .unwrap_or(0)
}

fn sync_directory(path: &Path) -> Result<(), String> {
    std::fs::File::open(path)
        .and_then(|folder| folder.sync_all())
        .map_err(|error| format!("syncing {}: {error}", path.display()))
}

#[cfg(test)]
#[path = "split_tests.rs"]
mod tests;
