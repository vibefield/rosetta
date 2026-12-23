//! A daemon of several stores: a record of stores (format 2) served by one
//! engine per store, each in its own folder (`<db>.stores/<name>/`) on its own
//! writer thread, all behind ONE transport, ONE hub and ONE ready line.
//!
//! The order of a start:
//! 1. `--ledger` is refused (each store keeps its ledger beside its
//!    projection), then the daemon takes its home lock (`<db>.lock`) for its
//!    whole life, so two daemons never serve one data root;
//! 2. the record's deletions are swept and a single-store index is looked at,
//!    before any engine starts (`stores::delete`, `stores::split`);
//! 3. the hub learns every store it serves, in order (the record's stores,
//!    then the folders it no longer names, which are served read-only; one
//!    whose projection cannot be read is listed `failed` and serves nothing);
//! 4. each named store's engine starts on its own thread, opens its store and
//!    hands the transport its parts, then waits; a store whose folder cannot
//!    be made or whose projection cannot be read is listed `failed` with its
//!    error, and the others start;
//! 5. once every engine has handed its parts the transport binds, ONCE, and
//!    says ready; an engine that fails before that fails the daemon with its
//!    own error; then every engine goes on, and a fresh build waits for the
//!    daemon's one turn (`serve::turn`);
//! 6. the roll call (`/api/discoveries`) is the census of every registered
//!    kind's own root, published once, and never armed: a record of stores
//!    never waits for consent, so the enable route answers 400;
//! 7. one stop signal stops every engine; the daemon joins every writer
//!    thread, then stops the transport, removes its announcement and lets the
//!    home lock go.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use rosetta_pipeline::{Instrument, LiveOptions, SliceBudget};
use rosetta_search::{Fts5SidecarSearch, SearchBackend};
use rosetta_server::{
    AppState, ConsentGate, ExportRoot, Hub, HubConfig, ProjectionReader, StoreHandle, StoreSet,
    router,
};

use crate::Flags;
use crate::engine::now_ms;
use crate::enroll::Enrollment;
use crate::stores::engine::{self, EngineParts, EngineSpec, Transport};
use crate::stores::paths::{LEGACY, StorePaths, stores_root};
use crate::stores::set::{Life, Running, Served, StartRequest, Stores};
use crate::stores::spec::StoreSpec;
use crate::stores::split::Split;
use crate::stores::{Record, delete, split};

use super::turn::Turns;

/// What the daemon of a record of stores is given by `serve`.
pub(crate) struct Daemon {
    pub(crate) flags: Flags,
    pub(crate) started: Instant,
    pub(crate) db: PathBuf,
    pub(crate) record: Record,
    pub(crate) addr: SocketAddr,
    pub(crate) live: LiveOptions,
    pub(crate) slice_budget: Option<SliceBudget>,
    pub(crate) auth: Arc<rosetta_server::AuthPolicy>,
    pub(crate) export_root: Option<ExportRoot>,
}

/// What an engine hands the daemon, once its store is open.
struct Handed {
    name: String,
    parts: EngineParts,
    /// The daemon's answer: `Ok` once the transport serves, or why it will
    /// not.
    go: mpsc::Sender<Result<(), String>>,
}

enum Word {
    Ready(Box<Handed>),
    /// The store's projection is on another schema: it is rebuilt from its
    /// ledger before its engine starts, and the daemon serves without it
    /// meanwhile. The flag stops the rebuild.
    Rebuilding(String, Arc<AtomicBool>),
    Ended(String, Result<(), String>),
}

/// An engine the controller stopped may end with an error (a start it was
/// refused): that is the controller's doing, not a failure of the store.
trait FilterDeleted {
    fn filter_deleted(self, deleted: bool) -> Result<(), String>;
}

impl FilterDeleted for Result<(), String> {
    fn filter_deleted(self, deleted: bool) -> Result<(), String> {
        if deleted { Ok(()) } else { self }
    }
}

/// How often a daemon that waits for no engine looks at its stop signal.
const STOP_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// The stop flags one stop signal sets: every engine's that handed its parts,
/// and every rebuild's.
type StopFlags = Arc<Mutex<Vec<(Arc<AtomicBool>, Option<Arc<AtomicBool>>)>>>;

/// One engine's side of the shared transport: `start` hands its parts to the
/// daemon and waits until the daemon serves them all; `stop` and `close`
/// leave the transport to the daemon, which stops it once every engine has
/// ended.
struct StoreTransport {
    name: String,
    daemon: mpsc::Sender<Word>,
}

impl Transport for StoreTransport {
    fn start(&mut self, parts: &EngineParts) -> Result<(), String> {
        let (go, answer) = mpsc::channel();
        let handed = Handed {
            name: self.name.clone(),
            parts: EngineParts {
                db: parts.db.clone(),
                projection: parts.projection.clone(),
                search: parts.search.clone(),
                health: parts.health.clone(),
                consent: parts.consent.clone(),
                boost: parts.boost.clone(),
                commands: parts.commands.clone(),
                warmed: parts.warmed,
                stop: parts.stop.clone(),
                cancel: parts.cancel.clone(),
                footprint: parts.footprint.clone(),
                reading: parts.reading.clone(),
                reselect: parts.reselect.clone(),
            },
            go,
        };
        self.daemon
            .send(Word::Ready(Box::new(handed)))
            .map_err(|_| "the daemon stopped before it served".to_string())?;
        answer
            .recv()
            .unwrap_or_else(|_| Err("the daemon stopped before it served".to_string()))
    }

    fn stop(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn close(&mut self) {}
}

/// Serve a record of stores until a stop signal, or until every engine ends.
pub(crate) fn serve_stores(daemon: Daemon) -> Result<(), String> {
    let Daemon {
        flags,
        started,
        db,
        record,
        addr,
        live,
        slice_budget,
        auth,
        export_root,
    } = daemon;
    if flags.ledger.is_some() {
        return Err(
            "serve: --ledger names one ledger; a record of stores keeps each store's ledger beside its projection"
                .to_string(),
        );
    }
    let _home_lock = crate::projection_lock(&db)?;
    let root = stores_root(&db);
    std::fs::create_dir_all(&root)
        .map_err(|error| format!("creating {}: {error}", root.display()))?;
    delete::sweep_at_start(&root, &record)?;
    // A split with nothing left to build (each store was built by an earlier
    // start) is served as any running split is, and ends after the daemon is
    // ready (`spawn_end`): its count may read the whole old ledger, and its
    // end may fail, neither before the ready line.
    let split = split::run_if_needed(&db, &record)?.map(Arc::new);

    let hub = Arc::new(Hub::new(HubConfig::default(), now_ms() as u64));
    let retired = Stores::retired(&root, &record);
    let mut served_names: Vec<String> = record
        .stores
        .iter()
        .map(|store| store.name.clone())
        .collect();
    served_names.extend(retired.iter().cloned());
    let legacy = split.as_ref().filter(|split| split.running());
    if legacy.is_some() {
        served_names.push(LEGACY.to_string());
    }
    hub.set_stores(served_names);
    let stores = Arc::new(
        Stores::new(&db, record.clone(), hub.clone())
            .with_home(&flags.home)
            .with_split(split.clone()),
    );
    let mut retired_handles = Vec::new();
    if let Some(split) = legacy {
        match serve_read_only(&split.legacy_db(), LEGACY, &hub, &stores) {
            Ok(Some(handle)) => {
                split.set_legacy_served(true);
                retired_handles.push(Arc::new(handle));
            }
            Ok(None) => {}
            // The old projection could not be read: the split goes on, and
            // its sessions answer once their stores join.
            Err(error) => {
                eprintln!("rosettad: the old index is not served during the split: {error}")
            }
        }
        if !split.legacy_served() {
            hub.set_stores(stores.served_order());
        }
    }
    for name in &retired {
        match serve_retired(&db, name, &hub, &stores) {
            Ok(Some(handle)) => retired_handles.push(Arc::new(handle)),
            Ok(None) => {}
            // A folder that cannot be read is failed alone: it is listed with
            // its error and serves nothing, and the daemon starts.
            Err(error) => {
                eprintln!("rosettad: {error}");
                stores.set_life(name, Life::Failed(error));
            }
        }
    }

    // One sampler for every engine's build.
    let _memory =
        crate::ingest_metrics::MemorySampler::start(started, true, flags.json && flags.profile);
    let turns = Arc::new(Turns::default());
    let opts = Enrollment::ingest_options(None);
    let (daemon_tx, words) = mpsc::channel();
    let (starts_tx, starts) = mpsc::channel::<StartRequest>();
    stores.take_starts(starts_tx);
    std::thread::scope(|scope| -> Result<(), String> {
        let threads = Mutex::new(Vec::new());
        // One way an engine starts, before the bind and after it (a reload's
        // new or changed store). An engine started after the bind warms
        // nothing itself: the daemon rewarms its store when it joins.
        let start = |store: StoreSpec, record: Arc<Record>, late: bool| -> Result<(), String> {
            let name = store.name.clone();
            let paths = StorePaths::of(&db, &name);
            if let Some(folder) = &paths.folder {
                std::fs::create_dir_all(folder)
                    .map_err(|error| format!("creating {}: {error}", folder.display()))?;
            }
            // A store the split builds is rebuilt from the copy of its part
            // of the old ledger, in the same turn as a rebuild.
            let splitting = split
                .as_ref()
                .filter(|split| split.building(&name))
                .cloned();
            let rebuild = splitting.is_some() || crate::stores::rebuild::needed(&paths.db)?;
            stores.engine_started(&name);
            let started_as = name.clone();
            let (hub, turns, ended) = (hub.clone(), turns.clone(), daemon_tx.clone());
            let (flags, db, live, opts) = (&flags, &db, live.clone(), opts.clone());
            let label = name.clone();
            let thread = std::thread::Builder::new()
                .name(format!("rosettad-store-{name}"))
                .spawn_scoped(scope, move || {
                    let spec = EngineSpec {
                        name: &store.name,
                        flags,
                        db: paths.db,
                        adapters: crate::stores::sources::Census::Sources(&store.sources)
                            .adapters(),
                        enrollment: None,
                        opts: rosetta_pipeline::IngestOptions {
                            selections: Some(Arc::new(record.selections(&name))),
                            ..opts
                        },
                        live,
                        instrument: Arc::new(Instrument::new()),
                        slice_budget,
                        started,
                        sources: Some(store.sources.clone()),
                        turns: Some(turns.clone()),
                        memory: false,
                    };
                    let mut transport = StoreTransport {
                        name: name.clone(),
                        daemon: ended.clone(),
                    };
                    // A panic ends this store's engine as an error does, so
                    // the daemon never waits for a word that will not come.
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _late = if rebuild {
                            if !rebuild_alone(
                                db,
                                &record,
                                &name,
                                &turns,
                                &ended,
                                splitting.as_deref(),
                            )? {
                                return Ok(());
                            }
                            Some(super::named::join_late())
                        } else {
                            late.then(super::named::join_late)
                        };
                        engine::run(spec, &hub, &mut transport)
                    }))
                    .unwrap_or_else(|_| Err("its engine panicked".to_string()));
                    let _ = ended.send(Word::Ended(name, outcome));
                })
                .map_err(|error| {
                    stores.engine_ended(&started_as);
                    format!("starting store {label:?}: {error}")
                })?;
            threads
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(thread);
            Ok(())
        };
        // A store whose folder cannot be made, or whose projection cannot be
        // read, is failed alone: it is listed with its error, and every other
        // store starts and is served. (Leaving the scope here instead would
        // wait for engines that were already spawned and wait for the bind.)
        let first = Arc::new(record.clone());
        let mut engines = 0_usize;
        for store in &record.stores {
            match start(store.clone(), first.clone(), false) {
                Ok(()) => engines += 1,
                Err(error) => {
                    eprintln!("store {:?}: {error}", store.name);
                    stores.set_life(&store.name, Life::Failed(error));
                }
            }
        }
        let result = run_transport(
            &flags,
            &db,
            addr,
            &hub,
            &stores,
            retired_handles,
            auth,
            export_root,
            &record,
            &words,
            &starts,
            &start,
            engines,
        );
        stores.close_starts();
        // Every engine ends before the transport and the lock go.
        for thread in threads.into_inner().unwrap_or_else(PoisonError::into_inner) {
            let _ = thread.join();
        }
        result
    })
}

/// The rebuild of a store on another schema, on its engine's thread before
/// the engine opens it: the daemon is told (it serves the others meanwhile
/// and lists this one `rebuilding`), the rebuild waits for the daemon's one
/// build turn, then replays the store's ledger. Answers false when a stop
/// came first, and the engine is not started.
fn rebuild_alone(
    db: &Path,
    record: &Record,
    name: &str,
    turns: &Arc<Turns>,
    daemon: &mpsc::Sender<Word>,
    split: Option<&Split>,
) -> Result<bool, String> {
    let _serving = super::named::serve_as(name);
    let stop = Arc::new(AtomicBool::new(false));
    daemon
        .send(Word::Rebuilding(name.to_string(), stop.clone()))
        .map_err(|_| "the daemon stopped before the rebuild".to_string())?;
    let Some(_turn) = turns.take(&stop) else {
        return Ok(false);
    };
    let started = Instant::now();
    if let Some(split) = split {
        // The first store of the split to get the turn copies every store's
        // part of the old ledger; a store given nothing builds from its
        // sources, as a new store does, and one the copy could not write
        // fails alone.
        let copied = split.copy_once(record, &stop, name);
        if stop.load(Ordering::SeqCst) {
            return Ok(false);
        }
        if let Some(error) = copied.failed.get(name) {
            return Err(error.clone());
        }
        if !copied.stores.contains(name) {
            split.built(name)?;
            return Ok(true);
        }
    }
    let paths = StorePaths::of(db, name);
    let lock = crate::projection_lock(&paths.db)?;
    let outcome = crate::stores::rebuild::rebuild_locked(
        db,
        record,
        name,
        Some(stop.clone()),
        &Instrument::new(),
    );
    drop(lock);
    if stop.load(Ordering::SeqCst) {
        return Ok(false);
    }
    let rebuilt = outcome?;
    if let Some(split) = split {
        split.built(name)?;
    }
    println!(
        "milestone: store-rebuilt elapsed_s={:.2} runtimes={} sessions={} given_up={}{}",
        started.elapsed().as_secs_f64(),
        rebuilt.runtimes,
        rebuilt.sessions,
        rebuilt.given_up.len(),
        super::named::milestone_tail(),
    );
    Ok(true)
}

/// What the daemon serves of store `name`, whose engine handed `parts`: its
/// row's facts for the control, and its handle for the routes.
fn served(name: &str, parts: &EngineParts) -> (Served, StoreHandle) {
    let search: Arc<dyn SearchBackend> = Arc::new(parts.search.clone());
    let served = Served {
        projection: parts.projection.clone(),
        search: search.clone(),
        health: Some(parts.health.clone()),
        footprint: Some(parts.footprint.clone()),
    };
    let mut handle = StoreHandle::new(name, parts.db.clone(), parts.projection.clone(), search)
        .with_raw_commands(parts.commands.clone())
        .with_health(parts.health.clone());
    if let Some(boost) = &parts.boost {
        handle = handle.with_boost(boost.clone());
    }
    (served, handle)
}

/// A store rebuilt while the daemon served joins it: its handle goes into the
/// served set first, in the hub's order, then its partition is loaded and what
/// it holds is published, then its engine goes on.
fn join(
    store: Handed,
    stores: &Stores,
    set: &StoreSet,
    hub: &Hub,
    stop: &StopFlags,
    stopping: &AtomicBool,
) -> Result<(), String> {
    // A store deleted while it rebuilt or started never joins: its engine
    // stops at once.
    if stores.is_deleting(&store.name) {
        store.parts.stop.store(true, Ordering::SeqCst);
        let _ = store.go.send(Err("the store is being deleted".to_string()));
        return Ok(());
    }
    stores.running(
        &store.name,
        Running {
            stop: store.parts.stop.clone(),
            cancel: store.parts.cancel.clone(),
            reselect: Some(store.parts.reselect.clone()),
        },
    );
    let (served_now, handle) = served(&store.name, &store.parts);
    stores.serve(&store.name, served_now);
    let order = stores.served_order();
    let held = set.get(&store.name);
    let added = held.is_none();
    // The store keeps the image cache its renditions go through.
    let handle = match &held {
        Some(held) => handle.sharing_renditions_of(held),
        None => handle,
    };
    // An add puts the handle in the set first, so a handle exists before its
    // partition can own a session; then the hub, then the set's order.
    set.insert(Arc::new(handle));
    if added {
        hub.set_stores(order.clone());
    }
    set.set_order(&order);
    // A fresh build has no projection on disk yet: its partition fills as
    // its metadata commits. A store with one is loaded and published now.
    if store.parts.db.is_file() {
        let conn = rusqlite::Connection::open_with_flags(
            &store.parts.db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| format!("opening store {:?}: {error}", store.name))?;
        hub.rewarm_store(&store.name, &conn)
            .map_err(|error| format!("reading store {:?}: {error}", store.name))?;
        hub.usage_moved_all();
    }
    stop.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((store.parts.stop.clone(), store.parts.cancel.clone()));
    // A stop signal that came before this store's flags were listed set
    // `stopping` first, so it is not missed: the engine stops at once.
    if stopping.load(Ordering::SeqCst) {
        store.parts.stop.store(true, Ordering::SeqCst);
        if let Some(cancel) = &store.parts.cancel {
            cancel.store(true, Ordering::SeqCst);
        }
    }
    let _ = store.go.send(Ok(()));
    // The end, once due, is begun by the daemon's loop (`spawn_end`).
    if let Some(split) = stores.split() {
        split.joined(&store.name);
    }
    Ok(())
}

/// The split's end on a thread of its own, the first time it is due (every
/// store the split builds has joined or left it, or it builds none): never
/// before the ready line, and never on the daemon's loop, whose words it
/// would hold while it counts.
fn spawn_end(
    stores: &Arc<Stores>,
    set: &Arc<StoreSet>,
    hub: &Arc<Hub>,
    stopping: &Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    let split = stores.split()?.clone();
    if stopping.load(Ordering::SeqCst) || !split.take_end() {
        return None;
    }
    let (stores, set, hub, stopping) = (stores.clone(), set.clone(), hub.clone(), stopping.clone());
    match std::thread::Builder::new()
        .name("rosettad-split-end".to_string())
        .spawn(move || end_split(&split, &stores, &set, &hub, &stopping))
    {
        Ok(handle) => Some(handle),
        Err(error) => {
            eprintln!("rosettad: the split's end did not start: {error}; the next start ends it");
            None
        }
    }
}

/// The split's end: the count first, while the old index still answers;
/// then the old index leaves the hub and the served set (its sessions that
/// no store took leave every list), it is moved aside and the end is
/// recorded. A stop before the count is done moves nothing. An end that
/// fails is said, the old index is served again from wherever its
/// projection is now, and the next start ends the split.
fn end_split(split: &Split, stores: &Stores, set: &StoreSet, hub: &Hub, stop: &AtomicBool) {
    let Some(unassigned) = split.count_for_end(stop) else {
        println!("split: the end was stopped before anything moved; the next start ends it");
        return;
    };
    if split.legacy_served() {
        split.set_legacy_served(false);
        hub.remove_store(LEGACY, now_ms());
        if let Some(handle) = set.remove(LEGACY) {
            handle.close_renditions(std::time::Duration::from_secs(10));
        }
        stores.take_served(LEGACY);
        stores.forget(LEGACY);
        let order = stores.served_order();
        hub.set_stores(order.clone());
        set.set_order(&order);
    }
    if let Err(error) = split.finish(unassigned) {
        eprintln!("rosettad: the split did not end: {error}; the next start ends it");
        serve_legacy_again(split, stores, set, hub);
    }
}

/// After an end that failed: the old index is served again, last, from
/// wherever its projection is now, so what no store holds still answers
/// until the next start ends the split.
fn serve_legacy_again(split: &Split, stores: &Stores, set: &StoreSet, hub: &Hub) {
    split.set_legacy_served(true);
    let order = stores.served_order();
    hub.set_stores(order.clone());
    match serve_read_only(&split.legacy_db(), LEGACY, hub, stores) {
        Ok(Some(handle)) => {
            set.insert(Arc::new(handle));
            set.set_order(&order);
            return;
        }
        Ok(None) => {}
        Err(error) => eprintln!("rosettad: the old index is not served again: {error}"),
    }
    split.set_legacy_served(false);
    let order = stores.served_order();
    hub.set_stores(order.clone());
    set.set_order(&order);
}

/// Open a folder the record no longer names, read-only: its projection is
/// warmed into its partition and served as it is, with no engine and no
/// write. A folder with no projection is listed and serves nothing.
fn serve_retired(
    db: &Path,
    name: &str,
    hub: &Hub,
    stores: &Stores,
) -> Result<Option<StoreHandle>, String> {
    serve_read_only(&StorePaths::of(db, name).db, name, hub, stores)
}

/// The projection at `db` served read-only as store `name`: a retired
/// folder, or the old index while the split builds the stores from it.
fn serve_read_only(
    db: &Path,
    name: &str,
    hub: &Hub,
    stores: &Stores,
) -> Result<Option<StoreHandle>, String> {
    if !db.is_file() {
        return Ok(None);
    }
    let conn = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("opening retired store {name:?}: {error}"))?;
    hub.warm_store(name, &conn)
        .map_err(|error| format!("reading retired store {name:?}: {error}"))?;
    let projection = Arc::new(ProjectionReader::file(db.to_path_buf()));
    let search: Arc<dyn SearchBackend> = Arc::new(Fts5SidecarSearch::new(db.to_path_buf()));
    stores.serve(
        name,
        Served {
            projection: projection.clone(),
            search: search.clone(),
            health: None,
            footprint: None,
        },
    );
    Ok(Some(StoreHandle::new(
        name,
        db.to_path_buf(),
        projection,
        search,
    )))
}

/// Wait for every engine's parts, bind once, serve until every engine ends.
#[allow(clippy::too_many_arguments)]
fn run_transport(
    flags: &Flags,
    db: &Path,
    addr: SocketAddr,
    hub: &Arc<Hub>,
    stores: &Arc<Stores>,
    retired: Vec<Arc<StoreHandle>>,
    auth: Arc<rosetta_server::AuthPolicy>,
    export_root: Option<ExportRoot>,
    record: &Record,
    words: &mpsc::Receiver<Word>,
    starts: &mpsc::Receiver<StartRequest>,
    start: &dyn Fn(StoreSpec, Arc<Record>, bool) -> Result<(), String>,
    engines: usize,
) -> Result<(), String> {
    // The barrier: every engine hands its parts, ends, or rebuilds (then it
    // joins once the daemon serves).
    // A rebuilt store that hands its parts before the bind still joins after
    // it: its engine warmed nothing.
    let mut handed: Vec<Handed> = Vec::new();
    let mut late: Vec<Handed> = Vec::new();
    let mut ended = 0_usize;
    let mut rebuilding: Vec<String> = Vec::new();
    let stop_flags: StopFlags = Arc::default();
    let mut failure: Option<String> = None;
    // A store whose rebuild failed is failed alone: its projection stays as
    // it was, it is listed with its error, and the others are served.
    let mut rebuild_failure: Option<String> = None;
    while handed.len() + ended + rebuilding.len() < engines {
        match words.recv() {
            Ok(Word::Ready(store)) if rebuilding.contains(&store.name) => late.push(*store),
            Ok(Word::Ready(store)) => handed.push(*store),
            Ok(Word::Rebuilding(name, stop)) => {
                stores.set_life(&name, Life::Rebuilding);
                stores.running(
                    &name,
                    Running {
                        stop: stop.clone(),
                        cancel: None,
                        reselect: None,
                    },
                );
                rebuilding.push(name);
                stop_flags
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((stop, None));
            }
            Ok(Word::Ended(name, outcome)) => {
                ended += 1;
                stores.engine_ended(&name);
                let rebuilt = rebuilding.contains(&name);
                rebuilding.retain(|rebuilt| rebuilt != &name);
                late.retain(|store| store.name != name);
                if let Err(error) = outcome {
                    stores.set_life(&name, Life::Failed(error.clone()));
                    if rebuilt {
                        eprintln!("store {name:?}: {error}");
                        rebuild_failure.get_or_insert(error);
                    } else {
                        failure.get_or_insert(error);
                    }
                }
            }
            Err(_) => break,
        }
    }
    let refuse = |handed: Vec<Handed>, why: &str| {
        for store in handed {
            store.parts.stop.store(true, Ordering::SeqCst);
            let _ = store.go.send(Err(why.to_string()));
        }
        // A rebuild stops too: its engine never starts.
        for (stop, _) in stop_flags
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
        {
            stop.store(true, Ordering::SeqCst);
        }
    };
    if let Some(error) = failure {
        refuse(handed, "another store failed to start");
        refuse(late, "another store failed to start");
        return Err(error);
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("starting async runtime: {error}"));
    let runtime = match runtime {
        Ok(runtime) => runtime,
        Err(error) => {
            refuse(handed, &error);
            return Err(error);
        }
    };
    let listener = match runtime.block_on(tokio::net::TcpListener::bind(addr)) {
        Ok(listener) => listener,
        Err(error) => {
            let error = format!("binding {addr}: {error}");
            refuse(handed, &error);
            return Err(error);
        }
    };
    let local = listener
        .local_addr()
        .map_err(|error| format!("reading bound address: {error}"))?;

    // One stop signal for every engine: the first ctrl-c lets each writer
    // finish its current commit.
    stop_flags
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .extend(
            handed
                .iter()
                .map(|store| (store.parts.stop.clone(), store.parts.cancel.clone())),
        );
    let flags_to_stop = stop_flags.clone();
    let stopping = Arc::new(AtomicBool::new(false));
    let stop_signal = stopping.clone();
    runtime.spawn(async move {
        if super::stop_requested().await.is_ok() {
            // Said first: a store that lists its flags after this copy reads
            // it and stops itself.
            stop_signal.store(true, Ordering::SeqCst);
            let flags = flags_to_stop
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            for (stop, cancel) in &flags {
                stop.store(true, Ordering::SeqCst);
                if let Some(cancel) = cancel {
                    cancel.store(true, Ordering::SeqCst);
                }
            }
            eprintln!("stopping — finishing the current commit; ctrl-c again to force quit");
        }
        if tokio::signal::ctrl_c().await.is_ok() {
            std::process::exit(130);
        }
    });

    // The stores in the hub's order: the record's, then the retired folders.
    let mut handles = Vec::new();
    for name in record.stores.iter().map(|store| &store.name) {
        let Some(store) = handed.iter().find(|store| &store.name == name) else {
            continue;
        };
        let (served_now, handle) = served(name, &store.parts);
        stores.serve(name, served_now);
        stores.running(
            name,
            Running {
                stop: store.parts.stop.clone(),
                cancel: store.parts.cancel.clone(),
                reselect: Some(store.parts.reselect.clone()),
            },
        );
        handles.push(Arc::new(handle));
    }
    handles.extend(retired);
    let (first_db, first_search): (PathBuf, Arc<dyn SearchBackend>) = match handles.first() {
        Some(first) => ((*first.db).clone(), first.search.clone()),
        None => (
            db.to_path_buf(),
            Arc::new(Fts5SidecarSearch::new(db.to_path_buf())),
        ),
    };
    let warmed: usize = handed.iter().map(|store| store.parts.warmed).sum();
    let roll_call = Arc::new(ConsentGate::new());
    let control: Arc<dyn rosetta_server::StoreControl> = stores.clone();
    let set = Arc::new(StoreSet::new(handles));
    stores.attach_set(set.clone());
    let mut state = AppState::with_stores(
        hub.clone(),
        set.clone(),
        Some(control),
        first_db,
        first_search,
    )
    .with_consent(roll_call.clone())
    .with_auth(auth.clone())
    .with_session_sources(Arc::new(crate::session_sources::RootRosters::new(
        crate::registry(),
        flags.home.clone(),
    )))
    .with_session_context(Arc::new(crate::session_context::SessionContexts::new(
        crate::registry(),
        flags.home.clone(),
    )));
    if let Some(root) = export_root {
        state = state.with_export_root(root);
    }
    let (shutdown, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let server = runtime.spawn({
        let router = router(state);
        async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.wait_for(|stopped| *stopped).await;
                })
                .await
        }
    });
    let announcement = match super::announce_ready(flags, db, local, &auth, warmed) {
        Ok(announcement) => announcement,
        Err(error) => {
            refuse(handed, &error);
            let _ = shutdown.send(true);
            let _ = runtime.block_on(server);
            return Err(error);
        }
    };
    let mut engines_left = engines - ended;
    // From here `rebuilding` names the stores whose rebuild has not joined:
    // the ones rebuilt before the bind join now.
    rebuilding.retain(|name| !late.iter().any(|store| &store.name == name));
    for store in late {
        let name = store.name.clone();
        if let Err(error) = join(store, stores, &set, hub, &stop_flags, &stopping) {
            eprintln!("store {name:?}: {error}");
            stores.set_life(&name, Life::Failed(error.clone()));
        }
    }
    for store in handed {
        let _ = store.go.send(Ok(()));
    }

    // The roll call: counts of every registered kind's own root, never armed.
    publish_roll_call(flags, record, &roll_call);

    // Serve until every engine has ended by itself, or a stop signal (or a
    // finite run) ended the last. An engine a delete stopped does not end the
    // daemon: a daemon left with no engine (a record that names no store, or
    // whose last store was deleted) serves until it is stopped, so it can be
    // read and can take a reload.
    let mut failure = rebuild_failure;
    let mut ended_by_itself = false;
    let serves_on = |ended_by_itself: bool| {
        !(stopping.load(Ordering::SeqCst) || flags.ticks.is_some() || ended_by_itself)
    };
    let mut ending: Option<std::thread::JoinHandle<()>> = None;
    loop {
        // Once a stop is asked, a reload or a delete that has not begun
        // answers `shutting_down` and no store starts any more.
        if stopping.load(Ordering::SeqCst) {
            stores.raise_stopping();
        }
        // The split's end, once it is due.
        if ending.is_none() {
            ending = spawn_end(stores, &set, hub, &stopping);
        }
        // A reload's new or changed store: its engine starts here, on the
        // daemon's own scope, and joins once it hands its parts.
        while let Ok(request) = starts.try_recv() {
            let outcome = start(request.store, request.record, true);
            if outcome.is_ok() {
                engines_left += 1;
            }
            let _ = request.reply.send(outcome);
        }
        if engines_left == 0 && !serves_on(ended_by_itself) {
            break;
        }
        match words.recv_timeout(STOP_POLL) {
            Ok(Word::Ended(name, outcome)) => {
                engines_left -= 1;
                // Read before the end is told: the controller waits for it,
                // then deletes the store or starts it again.
                let bidden = stores.bidden(&name);
                let rebuilt = rebuilding.contains(&name);
                rebuilding.retain(|rebuilt| rebuilt != &name);
                stores.engine_ended(&name);
                match outcome.filter_deleted(bidden) {
                    // A store whose rebuild failed is failed alone, as before
                    // the bind: its projection stays as it was, it is listed
                    // with its error, and the daemon serves on.
                    Err(error) if rebuilt => {
                        eprintln!("store {name:?}: {error}");
                        stores.set_life(&name, Life::Failed(error));
                    }
                    Err(error) => {
                        ended_by_itself = !bidden;
                        eprintln!("store {name:?}: {error}");
                        stores.set_life(&name, Life::Failed(error.clone()));
                        failure.get_or_insert(error);
                    }
                    Ok(()) => ended_by_itself = !bidden,
                }
            }
            Ok(Word::Ready(late)) => {
                let name = late.name.clone();
                rebuilding.retain(|rebuilt| rebuilt != &name);
                if let Err(error) = join(*late, stores, &set, hub, &stop_flags, &stopping) {
                    eprintln!("store {name:?}: {error}");
                    stores.set_life(&name, Life::Failed(error.clone()));
                    failure.get_or_insert(error);
                }
            }
            // A store a reload starts over a projection on another schema is
            // rebuilt from its ledger as at a start: listed `rebuilding` while
            // the others serve, stopped by a delete, a restart or the stop
            // signal, and joined once its engine hands its parts. As at a
            // start nothing serves it meanwhile (a retired folder's read-only
            // handle leaves the hub, then the set): the rebuild installs its
            // projection only once nothing reads the old one.
            Ok(Word::Rebuilding(name, stop)) => {
                if stores.is_deleting(&name) || stopping.load(Ordering::SeqCst) {
                    stop.store(true, Ordering::SeqCst);
                } else {
                    stores.set_life(&name, Life::Rebuilding);
                    if set.get(&name).is_some() {
                        hub.remove_store(&name, now_ms());
                        set.remove(&name);
                    }
                    stores.take_served(&name);
                }
                stores.running(
                    &name,
                    Running {
                        stop: stop.clone(),
                        cancel: None,
                        reselect: None,
                    },
                );
                rebuilding.push(name);
                stop_flags
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((stop.clone(), None));
                // A stop signal that came before its flag was listed.
                if stopping.load(Ordering::SeqCst) {
                    stop.store(true, Ordering::SeqCst);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            // No engine is left to say a word: only the stop signal ends it.
            Err(mpsc::RecvTimeoutError::Disconnected) if serves_on(ended_by_itself) => {
                std::thread::sleep(STOP_POLL);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    // The split's end finishes before the daemon does (a stop ends its count
    // and moves nothing); one that came due after the loop's last look is
    // made here, unless a stop was asked.
    if let Some(handle) = ending.take() {
        let _ = handle.join();
    }
    if let Some(handle) = spawn_end(stores, &set, hub, &stopping) {
        let _ = handle.join();
    }
    // No start is served from here on: a reload waiting on one hears that
    // the daemon is stopping, so its request ends and the server can stop.
    stores.raise_stopping();
    stores.close_starts();
    while let Ok(request) = starts.try_recv() {
        let _ = request
            .reply
            .send(Err(crate::stores::set::STOPPING.to_string()));
    }
    let _ = shutdown.send(true);
    let stopped = match runtime.block_on(server) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(format!("server: {error}")),
        Err(error) => Err(format!("server task: {error}")),
    };
    drop(announcement);
    drop(runtime);
    match failure {
        Some(error) => Err(error),
        None => stopped,
    }
}

/// `/api/discoveries`: the census of every registered kind's own root, as a
/// daemon of one store counts it for its roll call. A row is enabled when a
/// store of the record reads that kind's own root. The gate is never armed, so
/// nothing waits on it and the enable route refuses.
fn publish_roll_call(flags: &Flags, record: &Record, gate: &ConsentGate) {
    let registry = crate::registry();
    let opts = Enrollment::ingest_options(None);
    let targets = match crate::enroll::resolve_targets(
        &registry,
        &flags.home,
        None,
        &opts,
        &Instrument::new(),
    ) {
        Ok(targets) => targets,
        Err(error) => {
            eprintln!("roll call: the agents' own roots could not be counted ({error})");
            return;
        }
    };
    gate.publish_named(
        targets
            .iter()
            .map(|target| {
                let read = record.stores.iter().any(|store| {
                    store
                        .sources
                        .iter()
                        .any(|source| source.root.is_none() && source.kind() == target.kind())
                });
                target.roll_call_row(read)
            })
            .collect(),
    );
}
