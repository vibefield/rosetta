//! The daemon's stores as its transport reads and changes them: the list of
//! store folders, the sessions one store owns, and the reload and the delete,
//! which it hands on (`reload.rs`, `delete.rs`) under the enrollment mutex.
//!
//! The list is of FOLDERS, not of the record: every folder under
//! `<db>.stores` whose name does not begin with a dot is a row. The record's
//! stores come first in its order, then the folders it neither names nor
//! deletes (retired: served read-only, no engine), in name order. A folder the
//! record names in `delete` reads `deleting` until it is gone.
//!
//! A daemon of one store has a control too ([`Stores::home`]): it lists its
//! one store in format 1 with the sources its engine reads (what the file, the
//! flags and the roll call made of the agents' roots, as the engine says it in
//! [`Reading`]), lists that store's sessions, and refuses a reload and a
//! delete, as a state with no control would.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rosetta_protocol::{
    DeleteStoreResponse, ReloadResponse, StoreRow, StoreSession, StoreSessionsResponse,
    StoreSource, StoreSourceState, StoreState, StoresResponse,
};
use rosetta_search::{SearchBackend, SearchState};
use rosetta_server::{
    ControlError, DaemonHealth, FootprintSource, HOME_STORE, Hub, IngestPhase, ProjectionReader,
    StoreControl, StoreSet,
};

use crate::engine::now_ms;
use crate::enroll::RuntimeTarget;
use crate::runtime_ledger::is_layout_root;
use crate::stores::Record;
use crate::stores::paths::{LEGACY, stores_root};
use crate::stores::spec::StoreSpec;
use crate::stores::split::Split;

/// The most sessions one page of [`StoreControl::sessions`] answers.
pub(crate) const MAX_SESSIONS_PAGE: usize = 5_000;

/// Where a store's engine is in its life, as the daemon saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Life {
    /// Its engine runs and has not handed the transport its parts yet.
    Starting,
    /// Its engine serves; its state is its ingest's (`building` or `live`).
    Serving,
    /// Its engine returned an error; the text is the error.
    Failed(String),
    /// Its projection is rebuilt from its ledger before its engine opens it,
    /// while the other stores serve.
    Rebuilding,
    /// It is being deleted: its engine is stopped and it leaves the hub, the
    /// served set and its folder, in that order.
    Deleting,
}

/// What the daemon keeps of a store it serves, to answer for it.
#[derive(Clone)]
pub(crate) struct Served {
    pub(crate) projection: Arc<ProjectionReader>,
    pub(crate) search: Arc<dyn SearchBackend>,
    /// `None` for a retired store, which runs no engine.
    pub(crate) health: Option<Arc<DaemonHealth>>,
    pub(crate) footprint: Option<FootprintSource>,
}

struct Entry {
    life: Life,
    served: Option<Served>,
    /// The engine's stop flags once the daemon knows them (its parts, or its
    /// rebuild's flag while it rebuilds).
    running: Option<Running>,
    /// Whether an engine was started for the store and has not ended yet.
    engine: bool,
    /// Whether the controller stopped that engine (a delete, or a reload that
    /// starts it again or retires it): its end is no failure and does not end
    /// the daemon.
    bidden: bool,
    /// A reload added a source to the store or widened what one takes in, and
    /// no engine started after that reload has finished its inventory yet.
    owed: Option<Owed>,
    /// A new selection the running engine took and has not answered yet: it
    /// is still reading what the selection admits.
    reselecting: Option<Pending>,
    /// The running engine could not take a new selection in: the next reload
    /// starts it again.
    restart: bool,
}

impl Entry {
    fn new(life: Life) -> Self {
        Self {
            life,
            served: None,
            running: None,
            engine: false,
            bidden: false,
            owed: None,
            reselecting: None,
            restart: false,
        }
    }

    /// The answer of the selection the engine was reading, once it has come:
    /// read whole, it settles every inventory owed before it was asked; an
    /// engine that could not take it in is started again by the next reload.
    fn poll_reselect(&mut self, name: &str) {
        let Some(pending) = &self.reselecting else {
            return;
        };
        match pending.answer.try_recv() {
            Ok(Ok(_)) => {
                if self.owed.as_ref().is_some_and(|owed| owed.at < pending.at) {
                    self.owed = None;
                }
                self.reselecting = None;
            }
            Ok(Err(error)) => {
                eprintln!(
                    "store {name:?}: its engine could not take the new selection in ({error}); the next reload starts it again"
                );
                self.reselecting = None;
                self.restart = true;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            // The engine ended first: the engine after it reads under the
            // record, and an owed inventory settles on it.
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.reselecting = None,
        }
    }
}

/// A new selection's answer still to come, and when it was asked (in the
/// order of [`Stores::asks`]).
struct Pending {
    at: u64,
    answer: std::sync::mpsc::Receiver<crate::stores::reselect::Answer>,
}

/// What a running engine made of a new selection by the reload's deadline.
pub(crate) enum Reselected {
    /// Each runner's answer: what it found and admitted.
    Answered(Vec<(String, rosetta_pipeline::live::Reselect)>),
    /// The engine took the selection and still reads what it admits; it
    /// answers later, and an inventory owed before the ask settles then.
    Reading,
}

/// An inventory a reload owes a store: until an engine that started after the
/// reload has finished it, the store's `canonical_ready` reads false while its
/// state stays its own. The health that served when the reload asked never
/// settles it: that engine read under the record before.
struct Owed {
    before: Option<Arc<DaemonHealth>>,
    /// When it was owed, in the order of [`Stores::asks`].
    at: u64,
}

impl Owed {
    /// Whether the engine serving now started after the reload, has
    /// finished its inventory and reads live: until then the store reads
    /// `live` and not canonical. A store held read-only between two engines
    /// has no health, so it has not.
    fn settled(&self, served: Option<&Served>, hub: &Hub) -> bool {
        let Some(health) = served.and_then(|served| served.health.as_ref()) else {
            return false;
        };
        if self
            .before
            .as_ref()
            .is_some_and(|before| Arc::ptr_eq(before, health))
        {
            return false;
        }
        let ingest = health.snapshot(hub, now_ms()).ingest;
        ingest.metadata_ready_at.is_some() && ingest.phase == IngestPhase::Live
    }
}

/// A reload's ask of the daemon: start `store`'s engine (its store is new, or
/// its selection changed) under `record`; the answer says whether it started.
pub(crate) struct StartRequest {
    pub(crate) store: StoreSpec,
    pub(crate) record: Arc<Record>,
    pub(crate) reply: std::sync::mpsc::Sender<Result<(), String>>,
}

/// What a store's start answers once the daemon has begun to stop.
pub(crate) const STOPPING: &str = "the daemon is stopping";

/// How the daemon stops one store's engine: its stop flag, and cold
/// control's cancel flag with it; and where its engine takes a reload's new
/// selection while it runs live (`None` while it rebuilds).
#[derive(Clone)]
pub(crate) struct Running {
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) cancel: Option<Arc<AtomicBool>>,
    pub(crate) reselect: Option<std::sync::mpsc::Sender<crate::stores::reselect::ReselectRequest>>,
}

impl Running {
    fn raise(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::SeqCst);
        }
    }
}

/// The sources an engine reads, as it says them once this start's consent is
/// settled (and again when a roll call grants more): one per runtime it
/// reads, in its census order. Empty until then.
#[derive(Default)]
pub(crate) struct Reading(Mutex<Vec<StoreSource>>);

impl Reading {
    /// What the engine reads now: `targets` it was given consent for.
    pub(crate) fn say<'a>(&self, targets: impl Iterator<Item = &'a RuntimeTarget>) {
        let sources = targets
            .map(|target| StoreSource {
                kind: target.kind().to_string(),
                root: target
                    .is_enrolled()
                    .then(|| target.runtime.data_root.clone()),
                runtime_id: target.id().to_string(),
                label: target.label.clone(),
                state: if target.root.is_dir() {
                    StoreSourceState::Active
                } else {
                    StoreSourceState::Missing
                },
            })
            .collect();
        *lock(&self.0) = sources;
    }

    fn sources(&self) -> Vec<StoreSource> {
        lock(&self.0).clone()
    }
}

/// The store set's controller, which the transport holds as its
/// [`StoreControl`].
pub(crate) struct Stores {
    /// `<db>.stores`.
    root: PathBuf,
    /// `--db`.
    db: PathBuf,
    /// The home the record's roots resolve against, for a record read again.
    home: PathBuf,
    record: Mutex<Record>,
    hub: Arc<Hub>,
    entries: Mutex<BTreeMap<String, Entry>>,
    /// Signalled whenever an engine ends, joins or hands its stop flags.
    ended: Condvar,
    /// The served set the transport routes through, once it binds.
    set: Mutex<Option<Arc<StoreSet>>>,
    /// Where a reload asks the daemon to start an engine; `None` once the
    /// daemon stops taking them.
    starts: Mutex<Option<std::sync::mpsc::Sender<StartRequest>>>,
    /// Held by a reload and a delete for as long as they change the set.
    enrollment: Mutex<()>,
    /// The daemon was asked to stop: a reload or a delete that has not begun
    /// answers `shutting_down`, and no store starts any more.
    stopping: AtomicBool,
    /// A daemon of one store: what its engine reads, which its one row lists
    /// as its sources. `None` for a record of stores, whose rows list the
    /// record's sources.
    reading: Option<Arc<Reading>>,
    /// Orders the inventories owed and the selections asked, so an answer
    /// settles only what was owed before it was asked.
    asks: AtomicU64,
    /// The split of a single-store index into these stores, or the remnant
    /// it left (`stores::split`).
    split: Option<Arc<Split>>,
}

impl Stores {
    /// The one store of a daemon of one store, `_home`, served into `hub`;
    /// its sources are what its engine says it reads.
    pub(crate) fn home(db: &Path, hub: Arc<Hub>, reading: Arc<Reading>) -> Self {
        let record = Record {
            path: PathBuf::new(),
            format: crate::enroll::ENROLLMENT_FORMAT,
            stores: vec![StoreSpec {
                name: HOME_STORE.to_string(),
                sources: Vec::new(),
            }],
            delete: Vec::new(),
            warnings: Vec::new(),
            format1: None,
        };
        Self {
            reading: Some(reading),
            ..Self::new(db, record, hub)
        }
    }

    /// The stores of `record`, served from `db`'s store folder into `hub`.
    pub(crate) fn new(db: &Path, record: Record, hub: Arc<Hub>) -> Self {
        let entries = record
            .stores
            .iter()
            .map(|store| (store.name.clone(), Entry::new(Life::Starting)))
            .collect();
        Self {
            root: stores_root(db),
            db: db.to_path_buf(),
            home: PathBuf::new(),
            record: Mutex::new(record),
            hub,
            entries: Mutex::new(entries),
            ended: Condvar::new(),
            set: Mutex::new(None),
            starts: Mutex::new(None),
            enrollment: Mutex::new(()),
            stopping: AtomicBool::new(false),
            reading: None,
            asks: AtomicU64::new(0),
            split: None,
        }
    }

    /// The split this start runs, or the remnant an earlier one left.
    pub(crate) fn with_split(mut self, split: Option<Arc<Split>>) -> Self {
        self.split = split;
        self
    }

    pub(crate) fn split(&self) -> Option<&Arc<Split>> {
        self.split.as_ref()
    }

    /// The home the record's roots resolve against when it is read again.
    pub(crate) fn with_home(mut self, home: &Path) -> Self {
        self.home = home.to_path_buf();
        self
    }

    /// `<db>.stores`.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// The `--db` path the stores live under.
    pub(crate) fn root_db(&self) -> PathBuf {
        self.db.clone()
    }

    /// The record as it reads on disk now, at the path the daemon started
    /// from.
    pub(crate) fn reread(&self) -> Result<Record, String> {
        let path = lock(&self.record).path.clone();
        crate::stores::load(&path, &crate::registry(), &self.home)
    }

    /// The served set the transport routes through, from its bind on.
    pub(crate) fn attach_set(&self, set: Arc<StoreSet>) {
        *lock(&self.set) = Some(set);
    }

    pub(crate) fn served_set(&self) -> Option<Arc<StoreSet>> {
        lock(&self.set).clone()
    }

    /// Where the daemon takes start requests.
    pub(crate) fn take_starts(&self, starts: std::sync::mpsc::Sender<StartRequest>) {
        *lock(&self.starts) = Some(starts);
    }

    /// The daemon takes no more start requests.
    pub(crate) fn close_starts(&self) {
        *lock(&self.starts) = None;
    }

    /// The daemon was asked to stop.
    pub(crate) fn raise_stopping(&self) {
        self.stopping.store(true, Ordering::SeqCst);
    }

    /// Whether the daemon was asked to stop.
    pub(crate) fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// Ask the daemon to start `store`'s engine under `record`, and wait for
    /// its answer. Once the daemon stops taking starts the answer is
    /// [`STOPPING`].
    pub(crate) fn start_engine(&self, store: StoreSpec, record: Arc<Record>) -> Result<(), String> {
        if self.is_stopping() {
            return Err(STOPPING.to_string());
        }
        let (reply, answer) = std::sync::mpsc::channel();
        let sent = lock(&self.starts).as_ref().is_some_and(|starts| {
            starts
                .send(StartRequest {
                    store,
                    record,
                    reply,
                })
                .is_ok()
        });
        if !sent {
            return Err(STOPPING.to_string());
        }
        answer.recv().unwrap_or_else(|_| Err(STOPPING.to_string()))
    }

    /// Whether `name`'s engine runs and reads live: it serves, it handed how
    /// it is stopped and reselected, its ingest is past its first reading and
    /// its inventory is done (a warm engine says live before its inventory,
    /// and takes a new selection only in its live loop, after it).
    pub(crate) fn engine_live(&self, name: &str) -> bool {
        lock(&self.entries).get(name).is_some_and(|entry| {
            entry.engine
                && entry.life == Life::Serving
                && entry
                    .running
                    .as_ref()
                    .is_some_and(|running| running.reselect.is_some())
                && entry
                    .served
                    .as_ref()
                    .and_then(|served| served.health.as_ref())
                    .is_some_and(|health| {
                        let ingest = health.snapshot(&self.hub, now_ms()).ingest;
                        ingest.phase == IngestPhase::Live && ingest.metadata_ready_at.is_some()
                    })
        })
    }

    /// Whether `name`'s engine could not take a new selection in, so the
    /// next reload starts it again.
    pub(crate) fn restart_due(&self, name: &str) -> bool {
        lock(&self.entries)
            .get(name)
            .is_some_and(|entry| entry.restart)
    }

    /// Take in the answers of new selections that engines read past a
    /// reload's wait.
    pub(crate) fn poll_reselects(&self) {
        for (name, entry) in lock(&self.entries).iter_mut() {
            entry.poll_reselect(name);
        }
    }

    /// Whether `name`'s engine runs (it may still be starting).
    pub(crate) fn engine_running(&self, name: &str) -> bool {
        lock(&self.entries)
            .get(name)
            .is_some_and(|entry| entry.engine)
    }

    /// Whether `name`'s projection is being rebuilt from its ledger.
    pub(crate) fn rebuilding(&self, name: &str) -> bool {
        lock(&self.entries)
            .get(name)
            .is_some_and(|entry| entry.life == Life::Rebuilding)
    }

    /// Whether `name` failed by an error of its own.
    pub(crate) fn failed(&self, name: &str) -> bool {
        lock(&self.entries)
            .get(name)
            .is_some_and(|entry| matches!(entry.life, Life::Failed(_)))
    }

    /// A start of `name` the controller asked failed: it is listed `failed`
    /// with `error`, unless its own engine already said why.
    pub(crate) fn start_failed(&self, name: &str, error: &str) {
        let mut entries = lock(&self.entries);
        let entry = entries
            .entry(name.to_string())
            .or_insert_with(|| Entry::new(Life::Starting));
        if !matches!(entry.life, Life::Failed(_)) {
            entry.life = Life::Failed(error.to_string());
        }
    }

    /// Hand `name`'s running engine `selections`, and wait for what each of
    /// its runners found until `deadline` (the reload's own wait). An engine
    /// that has taken the ask by then and still reads what it admits answers
    /// later: [`Reselected::Reading`], and the answer settles the store's
    /// owed inventory when it comes. An engine that does not take the ask out
    /// of its inbox within `take` (and is not still reading an earlier one),
    /// that ended, or whose answer is an error, is an error: the caller starts
    /// it again.
    pub(crate) fn reselect_engine(
        &self,
        name: &str,
        selections: rosetta_pipeline::Selections,
        deadline: Instant,
        take: Duration,
    ) -> Result<Reselected, String> {
        let (inbox, earlier) = {
            let mut entries = lock(&self.entries);
            let entry = entries
                .get_mut(name)
                .ok_or_else(|| format!("store {name:?}: its engine does not run live"))?;
            entry.poll_reselect(name);
            let inbox = entry
                .running
                .as_ref()
                .and_then(|running| running.reselect.clone())
                .ok_or_else(|| format!("store {name:?}: its engine does not run live"))?;
            (inbox, entry.reselecting.is_some())
        };
        let taken = Arc::new(AtomicBool::new(false));
        let (reply, answer) = std::sync::mpsc::channel();
        let at = self.asks.fetch_add(1, Ordering::SeqCst);
        inbox
            .send(crate::stores::reselect::ReselectRequest {
                selections,
                reply,
                taken: taken.clone(),
            })
            .map_err(|_| format!("store {name:?}: its engine ended"))?;
        let asked = Instant::now();
        loop {
            match answer.recv_timeout(Duration::from_millis(20)) {
                Ok(found) => return found.map(Reselected::Answered),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(format!("store {name:?}: its engine ended"));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
            let now = Instant::now();
            // Taken, or behind an earlier selection the engine still reads:
            // the engine is at work on it.
            if now >= deadline && (earlier || taken.load(Ordering::SeqCst)) {
                if let Some(entry) = lock(&self.entries).get_mut(name) {
                    entry.reselecting = Some(Pending { at, answer });
                }
                return Ok(Reselected::Reading);
            }
            if !earlier && !taken.load(Ordering::SeqCst) && now.duration_since(asked) >= take {
                return Err(format!(
                    "store {name:?}: its engine did not take the new selection in within {} s",
                    take.as_secs()
                ));
            }
        }
    }

    /// The inventory a reload owed `name` is done: its engine read what the
    /// reload added before it answered.
    pub(crate) fn settle_owed(&self, name: &str) {
        if let Some(entry) = lock(&self.entries).get_mut(name) {
            entry.owed = None;
        }
    }

    /// Wait, at most until `deadline`, for `name`'s engine to join the served
    /// set (it handed its parts and the daemon serves them), or to begin the
    /// rebuild of a projection on another schema (it joins once rebuilt).
    /// `false` when it ended first or the deadline came.
    pub(crate) fn wait_joined(&self, name: &str, deadline: Instant) -> bool {
        let mut entries = lock(&self.entries);
        loop {
            match entries.get(name) {
                Some(entry)
                    if entry.engine
                        && matches!(entry.life, Life::Serving | Life::Rebuilding)
                        && entry.running.is_some() =>
                {
                    return true;
                }
                Some(entry) if entry.engine => {}
                _ => return false,
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let slice = (deadline - now).min(Duration::from_millis(50));
            entries = self
                .ended
                .wait_timeout(entries, slice)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// A reload added a source to `name` or widened what one takes in: its
    /// `canonical_ready` reads false until an engine started after now has
    /// finished its inventory under the new record. Asked again, the mark
    /// waits for the engine after this ask.
    pub(crate) fn owe_inventory(&self, name: &str) {
        let mut entries = lock(&self.entries);
        let entry = entries
            .entry(name.to_string())
            .or_insert_with(|| Entry::new(Life::Starting));
        let before = entry
            .served
            .as_ref()
            .and_then(|served| served.health.clone());
        let at = self.asks.fetch_add(1, Ordering::SeqCst);
        entry.owed = Some(Owed { before, at });
    }

    /// The record the daemon runs from now on.
    pub(crate) fn replace_record(&self, record: Record) {
        *lock(&self.record) = record;
    }

    /// Every store the daemon serves, in the hub's order: the record's
    /// stores, then the folders it neither names nor deletes.
    pub(crate) fn served_order(&self) -> Vec<String> {
        let record = lock(&self.record);
        let mut names: Vec<String> = record
            .stores
            .iter()
            .map(|store| store.name.clone())
            .collect();
        names.extend(Self::retired(&self.root, &record));
        // The old index while the split serves it: last, so every store
        // that holds a session of it owns that session.
        if self
            .split
            .as_ref()
            .is_some_and(|split| split.legacy_served())
        {
            names.push(LEGACY.to_string());
        }
        names
    }

    /// An engine was started for `name`.
    pub(crate) fn engine_started(&self, name: &str) {
        let mut entries = lock(&self.entries);
        let entry = entries
            .entry(name.to_string())
            .or_insert_with(|| Entry::new(Life::Starting));
        entry.engine = true;
        entry.running = None;
        entry.bidden = false;
        // A selection the engine before was reading is that engine's.
        entry.reselecting = None;
        entry.restart = false;
    }

    /// How to stop `name`'s engine, as the daemon learnt it. A store being
    /// deleted is stopped at once.
    pub(crate) fn running(&self, name: &str, running: Running) {
        let mut entries = lock(&self.entries);
        let entry = entries
            .entry(name.to_string())
            .or_insert_with(|| Entry::new(Life::Starting));
        if entry.life == Life::Deleting {
            running.raise();
        }
        entry.running = Some(running);
        drop(entries);
        self.ended.notify_all();
    }

    /// `name`'s engine ended.
    pub(crate) fn engine_ended(&self, name: &str) {
        if let Some(entry) = lock(&self.entries).get_mut(name) {
            entry.engine = false;
            entry.running = None;
        }
        self.ended.notify_all();
    }

    /// Whether the controller stopped `name`'s engine, or is deleting it.
    pub(crate) fn bidden(&self, name: &str) -> bool {
        lock(&self.entries)
            .get(name)
            .is_some_and(|entry| entry.bidden || entry.life == Life::Deleting)
    }

    /// Whether `name` is being deleted, so its engine must not join.
    pub(crate) fn is_deleting(&self, name: &str) -> bool {
        lock(&self.entries)
            .get(name)
            .is_some_and(|entry| entry.life == Life::Deleting)
    }

    /// Stop `name`'s engine and wait, at most `wait`, until it has ended: its
    /// writer finished its current commit and its workers were joined. A store
    /// with no engine (retired, or ended) has nothing to stop.
    pub(crate) fn stop_engine(&self, name: &str, wait: Duration) -> Result<(), String> {
        let deadline = Instant::now() + wait;
        let mut entries = lock(&self.entries);
        if let Some(entry) = entries.get_mut(name).filter(|entry| entry.engine) {
            entry.bidden = true;
        }
        loop {
            let Some(entry) = entries.get(name).filter(|entry| entry.engine) else {
                return Ok(());
            };
            // Raised at every wake: flags a joining engine hands later are
            // raised too.
            if let Some(running) = &entry.running {
                running.raise();
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(format!(
                    "store {name:?}: its engine did not stop within {} s",
                    wait.as_secs()
                ));
            }
            let slice = (deadline - now).min(Duration::from_millis(100));
            entries = self
                .ended
                .wait_timeout(entries, slice)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// The figures a delete answers for `name`: the top-level sessions it
    /// owns and its folder's size, `None` when it was never measured.
    pub(crate) fn figures(&self, name: &str) -> (u64, Option<u64>) {
        let record = lock(&self.record);
        let entries = lock(&self.entries);
        let row = self.row(name, &record, &entries);
        (row.sessions, row.bytes)
    }

    /// `name` is no longer served: what the daemon kept to answer for it is
    /// dropped (its projection reader and search with it).
    pub(crate) fn take_served(&self, name: &str) {
        if let Some(entry) = lock(&self.entries).get_mut(name) {
            entry.served = None;
        }
    }

    /// `name` is gone: it leaves the list and the record the daemon runs.
    pub(crate) fn forget(&self, name: &str) {
        lock(&self.entries).remove(name);
        lock(&self.record).stores.retain(|store| store.name != name);
    }

    /// Whether this is a daemon of one store, which reads its sets from no
    /// record of stores.
    fn one_store(&self) -> bool {
        lock(&self.record).format == crate::enroll::ENROLLMENT_FORMAT
    }

    /// The record the daemon runs.
    pub(crate) fn record(&self) -> Record {
        lock(&self.record).clone()
    }

    /// The enrollment mutex: a reload and a delete hold it while they change
    /// the set.
    pub(crate) fn enrollment(&self) -> MutexGuard<'_, ()> {
        lock(&self.enrollment)
    }

    pub(crate) fn hub(&self) -> &Arc<Hub> {
        &self.hub
    }

    pub(crate) fn set_life(&self, name: &str, life: Life) {
        lock(&self.entries)
            .entry(name.to_string())
            .or_insert_with(|| Entry::new(Life::Starting))
            .life = life;
    }

    /// `name` serves: its engine handed the transport its parts, or (a
    /// retired folder) it was opened read-only.
    pub(crate) fn serve(&self, name: &str, served: Served) {
        let mut entries = lock(&self.entries);
        let entry = entries
            .entry(name.to_string())
            .or_insert_with(|| Entry::new(Life::Serving));
        if matches!(entry.life, Life::Starting | Life::Rebuilding) {
            entry.life = Life::Serving;
        }
        entry.served = Some(served);
        drop(entries);
        self.ended.notify_all();
    }

    /// Store folders under `<db>.stores` whose names begin with no dot, in
    /// name order. A missing root has none.
    pub(crate) fn folders(root: &Path) -> Vec<String> {
        let Ok(read) = std::fs::read_dir(root) else {
            return Vec::new();
        };
        let mut names: Vec<String> = read
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| !name.starts_with('.'))
            .collect();
        names.sort();
        names
    }

    /// Folders the record neither names in `stores` nor in `delete`: served
    /// read-only, with no engine.
    pub(crate) fn retired(root: &Path, record: &Record) -> Vec<String> {
        Self::folders(root)
            .into_iter()
            .filter(|name| record.store(name).is_none() && !record.delete.contains(name))
            .collect()
    }

    fn row(&self, name: &str, record: &Record, entries: &BTreeMap<String, Entry>) -> StoreRow {
        let spec = record.store(name);
        let entry = entries.get(name);
        let served = entry.and_then(|entry| entry.served.as_ref());
        let deleting = entry.is_some_and(|entry| entry.life == Life::Deleting);
        // A store the record names that a reload owes an inventory is not
        // canonical yet: a source it added or widened is still being listed.
        let owes = spec.is_some()
            && entry
                .and_then(|entry| entry.owed.as_ref())
                .is_some_and(|owed| !owed.settled(served, &self.hub));
        let state = if deleting || record.delete.iter().any(|deleted| deleted == name) {
            StoreState::Deleting
        } else if spec.is_none() && record.format != crate::enroll::ENROLLMENT_FORMAT {
            // A folder no engine reads: retired, or failed when it could not
            // be read and so serves nothing.
            match entry.map(|entry| &entry.life) {
                Some(Life::Failed(_)) if served.is_none() => StoreState::Failed,
                _ => StoreState::Retired,
            }
        } else if self
            .split
            .as_ref()
            .is_some_and(|split| split.splitting(name))
            && !matches!(entry.map(|entry| &entry.life), Some(Life::Failed(_)))
        {
            StoreState::Splitting
        } else {
            match entry.map(|entry| &entry.life) {
                None | Some(Life::Starting) => StoreState::Starting,
                Some(Life::Rebuilding) => StoreState::Rebuilding,
                Some(Life::Deleting) => StoreState::Deleting,
                Some(Life::Failed(_)) => StoreState::Failed,
                // A store a reload owes an inventory stays live while it reads
                // what the reload added: its `canonical_ready` says the reading
                // is under way.
                Some(Life::Serving) if owes => StoreState::Live,
                Some(Life::Serving) => match served.and_then(|served| served.health.as_ref()) {
                    Some(health)
                        if health.snapshot(&self.hub, now_ms()).ingest.phase
                            != IngestPhase::Live =>
                    {
                        StoreState::Building
                    }
                    _ => StoreState::Live,
                },
            }
        };
        let sources = match &self.reading {
            Some(reading) if name == HOME_STORE => Some(reading.sources()),
            _ => None,
        };
        let sources = sources.unwrap_or_else(|| {
            spec.map(|spec| {
                spec.sources
                    .iter()
                    .map(|source| StoreSource {
                        kind: source.kind().to_string(),
                        root: source.root.clone(),
                        runtime_id: source.runtime_id.clone(),
                        label: source.label.clone(),
                        state: if source.missing {
                            StoreSourceState::Missing
                        } else {
                            StoreSourceState::Active
                        },
                    })
                    .collect()
            })
            .unwrap_or_default()
        });
        let storage = served
            .and_then(|served| served.footprint.as_ref())
            .and_then(|footprint| footprint().storage);
        StoreRow {
            name: name.to_string(),
            state,
            named: spec.is_some(),
            sources,
            sessions: self.hub.owned_count(name) as u64,
            bytes: storage.as_ref().map(|storage| {
                storage.record_bytes
                    + storage.archive_bytes
                    + storage.search_bytes
                    + storage.media_bytes
            }),
            measured_at: storage.as_ref().map(|storage| storage.measured_at),
            canonical_ready: !owes && served.is_some_and(|served| served.projection.is_published()),
            search: served.map_or_else(SearchState::building, |served| served.search.state()),
            error: match entry.map(|entry| &entry.life) {
                Some(Life::Failed(error)) => Some(error.clone()),
                _ => None,
            },
        }
    }

    /// Whether `name` is a store this daemon answers for.
    fn knows(&self, name: &str, record: &Record) -> bool {
        if record.format == crate::enroll::ENROLLMENT_FORMAT {
            return name == HOME_STORE;
        }
        record.store(name).is_some() || Self::folders(&self.root).iter().any(|it| it == name)
    }
}

impl StoreControl for Stores {
    fn list(&self) -> StoresResponse {
        let record = lock(&self.record);
        let mut entries = lock(&self.entries);
        // An inventory a reload owed, once finished, is forgotten: a later
        // start of the engine for another reason owes none. A selection an
        // engine read past its reload's wait settles it when its answer comes.
        for (name, entry) in entries.iter_mut() {
            entry.poll_reselect(name);
            if entry
                .owed
                .as_ref()
                .is_some_and(|owed| owed.settled(entry.served.as_ref(), &self.hub))
            {
                entry.owed = None;
            }
        }
        let names: Vec<String> = if record.format == crate::enroll::ENROLLMENT_FORMAT {
            vec![HOME_STORE.to_string()]
        } else {
            let folders = Self::folders(&self.root);
            let mut names: Vec<String> = record
                .stores
                .iter()
                .map(|store| store.name.clone())
                .collect();
            names.extend(
                folders
                    .into_iter()
                    .filter(|name| record.store(name).is_none()),
            );
            names
        };
        StoresResponse {
            format: record.format,
            stores: names
                .iter()
                .map(|name| self.row(name, &record, &entries))
                .collect(),
            legacy: self.split.as_ref().and_then(|split| split.legacy()),
            split: self.split.as_ref().and_then(|split| split.progress()),
        }
    }

    fn sessions(
        &self,
        name: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<StoreSessionsResponse, ControlError> {
        if !(1..=MAX_SESSIONS_PAGE).contains(&limit) {
            return Err(ControlError::Invalid(format!(
                "limit must be 1 to {MAX_SESSIONS_PAGE}"
            )));
        }
        let after = match cursor {
            None => None,
            Some(cursor) => Some(
                cursor
                    .strip_prefix(CURSOR)
                    .filter(|after| !after.is_empty())
                    .ok_or_else(|| ControlError::Invalid("bad cursor".to_string()))?
                    .to_string(),
            ),
        };
        if !self.knows(name, &lock(&self.record)) {
            return Err(ControlError::NotFound(format!("no store named {name:?}")));
        }
        let runtimes: BTreeMap<String, (String, String)> = self
            .hub
            .runtimes()
            .into_iter()
            .map(|runtime| (runtime.id, (runtime.kind, runtime.data_root)))
            .collect();
        let mut owned: Vec<_> = self
            .hub
            .sessions()
            .into_iter()
            .filter(|session| session.id == session.root_session_id)
            .filter(|session| {
                after
                    .as_deref()
                    .is_none_or(|after| session.id.as_str() > after)
            })
            .filter(|session| self.hub.owner(&session.id).as_deref() == Some(name))
            .collect();
        owned.sort_by(|left, right| left.id.cmp(&right.id));
        let more = owned.len() > limit;
        owned.truncate(limit);
        let next = more
            .then(|| owned.last().map(|last| format!("{CURSOR}{}", last.id)))
            .flatten();
        let sessions = owned
            .into_iter()
            .map(|session| {
                let (kind, data_root) = runtimes
                    .get(&session.runtime_id)
                    .cloned()
                    .unwrap_or_default();
                StoreSession {
                    kind,
                    root: (!data_root.is_empty() && !is_layout_root(&data_root))
                        .then_some(data_root),
                    runtime_id: session.runtime_id,
                    native_session_id: session.native_session_id,
                    session_id: session.id,
                    cwd: session.cwd,
                    first_at: (session.started_at > 0).then_some(session.started_at),
                    last_at: (session.updated_at > 0).then_some(session.updated_at),
                    bytes: None,
                }
            })
            .collect();
        Ok(StoreSessionsResponse {
            name: name.to_string(),
            sessions,
            next,
        })
    }

    fn reload(&self, wait: Duration) -> Result<ReloadResponse, ControlError> {
        if self.one_store() {
            return Err(ControlError::Invalid(
                "this daemon reads its sets from a file of format 1; a reload needs a record of stores"
                    .to_string(),
            ));
        }
        crate::stores::reload::apply(self, wait)
    }

    fn delete(&self, name: &str) -> Result<DeleteStoreResponse, ControlError> {
        if self.one_store() {
            return Err(if name == HOME_STORE {
                ControlError::Invalid(
                    "the home store is deleted with its data root, never alone".to_string(),
                )
            } else {
                ControlError::NotFound(format!("no store named {name:?}"))
            });
        }
        crate::stores::delete::delete(self, name)
    }
}

/// A sessions cursor: this prefix, then the last session id answered.
const CURSOR: &str = "after:";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
#[path = "set_tests.rs"]
mod tests;
