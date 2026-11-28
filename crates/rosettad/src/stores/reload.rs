//! A reload of the record while the daemon runs (`POST /api/enrollment/reload`).
//! The record file stays the one truth: the reload reads it again at the path
//! the daemon started from, refuses it whole when it does not stand (nothing
//! changes), and applies the difference under the enrollment mutex, in this
//! order:
//! 1. a store the record adds starts (its engine starts on the daemon's own
//!    scope and joins the served set once it hands its parts);
//! 2. a store whose sources or selection changed (its own, or what an earlier
//!    store now takes before it) starts again under the new record: its engine
//!    stops, then starts warm, so it admits what is newly selected and reads
//!    again nothing it holds. Its old handle answers every read meanwhile;
//! 3. the reload waits, at most `wait`, until every session newly named by an
//!    `include.sessions` is listed by the store that names it;
//! 4. a session that MOVED (the store that holds it no longer takes it, and
//!    another store of the record takes it and holds it listed and published)
//!    is purged from the store that lost it, with that store's engine stopped
//!    and the store last in the hub's order meanwhile (so the moved session is
//!    answered from the store that holds it now, across the purge's commit),
//!    and the hub learns it from the purge's own effects before the store's
//!    engine starts again. Nothing is purged without a move: a session no store
//!    takes stays where it is, and one whose file is gone cannot be copied, so
//!    it never moves;
//! 5. a store the record no longer names is deleted when the record names it
//!    in `delete` (`stores::delete`), else retired: its engine stops and its
//!    folder is served read-only;
//! 6. the hub learns the order, then the served set.
//!
//! A move whose copy is not yet listed when the wait ends is not purged by
//! this reload: the losing store keeps its copy (the hub answers from the first
//! store that holds it, so nothing is listed twice) until a later reload or a
//! rebuild of that store purges it.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rosetta_protocol::{
    ReloadResponse, ReloadedStore, SelectedSession, SelectionState, StoreChange,
};
use rosetta_search::{Fts5SidecarSearch, SearchBackend};
use rosetta_server::{ControlError, ProjectionReader, StoreHandle};
use rosetta_store::Store;

use crate::enroll::ENROLLMENT_FORMAT_2;
use crate::stores::Record;
use crate::stores::paths::StorePaths;
use crate::stores::set::{Served, Stores};

/// How long a reload waits for one store's engine to stop, or to join.
const ENGINE_WAIT: Duration = Duration::from_secs(60);

/// Apply the record `stores` was started from, as it now reads on disk.
pub(crate) fn apply(stores: &Stores, wait: Duration) -> Result<ReloadResponse, ControlError> {
    let _enrollment = stores.enrollment();
    let deadline = Instant::now() + wait;
    let old = stores.record();
    let new = stores.reread().map_err(ControlError::Invalid)?;
    if new.format != ENROLLMENT_FORMAT_2 {
        return Err(ControlError::Conflict(
            "the record is in format 1; a daemon of stores reads it only when it starts again"
                .to_string(),
        ));
    }
    let new = Arc::new(new);
    let internal = ControlError::Internal;

    // What changed, store by store.
    let mut changes: Vec<ReloadedStore> = Vec::new();
    let mut started: Vec<String> = Vec::new();
    for store in &new.stores {
        let change = match old.store(&store.name) {
            None => StoreChange::Added,
            Some(before) if changed(&old, before, &new, store) => StoreChange::Updated,
            Some(_) => StoreChange::Unchanged,
        };
        if change != StoreChange::Unchanged {
            started.push(store.name.clone());
        }
        changes.push(row(&store.name, change));
    }

    // 1 and 2. Changed stores stop; the new record stands; added and changed
    // stores start under it and join.
    let db = stores.root_db();
    for name in &started {
        if old.store(name).is_some() {
            hold_reads(stores, &db, name);
            stores.stop_engine(name, ENGINE_WAIT).map_err(internal)?;
        }
    }
    let mut running = (*new).clone();
    // A store the record no longer names stays in the running record until it
    // is deleted or retired below.
    running.stores.extend(
        old.stores
            .iter()
            .filter(|store| new.store(&store.name).is_none())
            .cloned(),
    );
    stores.replace_record(running);
    for name in &started {
        start(stores, &new, name)?;
    }

    // 3. Every newly named session, listed by the store that names it.
    let named = newly_named(&old, &new);
    loop {
        if named
            .iter()
            .all(|(store, _, id)| holds_listed(&StorePaths::of(&db, store).db, id))
        {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    // 4. Moves: copy, then purge.
    let mut removed_sessions = 0_u64;
    for store in &new.stores {
        let paths = StorePaths::of(&db, &store.name);
        if !paths.db.is_file() {
            continue;
        }
        let ids = {
            let conn = read_only(&paths.db).map_err(internal)?;
            crate::stores::rebuild::given_up(&db, &new, &store.name, &conn).map_err(internal)?
        };
        if ids.is_empty() {
            continue;
        }
        // For the length of the purge the losing store is last in the hub's
        // order, so each moved session is answered from the store that holds
        // it now, before and after the purge's commit; what only the losing
        // store holds is still answered from it.
        let mut last = stores.served_order();
        last.retain(|name| name != &store.name);
        last.push(store.name.clone());
        stores.hub().set_stores(last);
        hold_reads(stores, &db, &store.name);
        let stopped = stores.stop_engine(&store.name, ENGINE_WAIT);
        let purged = stopped.and_then(|()| purge(stores, &store.name, &paths.db, &ids));
        stores.hub().set_stores(stores.served_order());
        removed_sessions += purged.map_err(internal)?;
        start(stores, &new, &store.name)?;
    }

    // 5. Stores the record no longer names.
    let mut deleted = BTreeSet::new();
    for store in old
        .stores
        .iter()
        .filter(|store| new.store(&store.name).is_none())
    {
        if new.delete.contains(&store.name) {
            let answer = crate::stores::delete::delete_locked(stores, &store.name)?;
            deleted.insert(store.name.clone());
            changes.push(ReloadedStore {
                name: answer.deleted,
                change: StoreChange::Deleted,
                sessions: Some(answer.sessions),
                bytes: answer.bytes,
                removed: Some(answer.removed),
            });
        } else {
            retire(stores, &db, &store.name);
            stores
                .stop_engine(&store.name, ENGINE_WAIT)
                .map_err(internal)?;
            changes.push(row(&store.name, StoreChange::Retired));
        }
    }
    // A retired folder the record now deletes.
    for name in &new.delete {
        if deleted.contains(name) || old.store(name).is_some() {
            continue;
        }
        if Stores::folders(stores.root()).contains(name) {
            let answer = crate::stores::delete::delete_locked(stores, name)?;
            changes.push(ReloadedStore {
                name: answer.deleted,
                change: StoreChange::Deleted,
                sessions: Some(answer.sessions),
                bytes: answer.bytes,
                removed: Some(answer.removed),
            });
        }
    }
    stores.replace_record((*new).clone());

    // 6. The hub first, then the set.
    let order = stores.served_order();
    stores.hub().set_stores(order.clone());
    if let Some(set) = stores.served_set() {
        set.set_order(&order);
    }

    let selected = named
        .into_iter()
        .map(|(store, source, id)| {
            let listed = holds_listed(&StorePaths::of(&db, &store).db, &id);
            SelectedSession {
                store,
                kind: source.kind,
                root: source.root,
                native_session_id: source.native,
                session_id: id,
                state: if listed {
                    SelectionState::Listed
                } else {
                    SelectionState::Pending
                },
            }
        })
        .collect();
    Ok(ReloadResponse {
        format: ENROLLMENT_FORMAT_2,
        stores: changes,
        selected,
        removed_sessions,
        split: None,
    })
}

fn row(name: &str, change: StoreChange) -> ReloadedStore {
    ReloadedStore {
        name: name.to_string(),
        change,
        sessions: None,
        bytes: None,
        removed: None,
    }
}

/// Whether store `after` of `new` reads otherwise than `before` of `old`: its
/// sources, or what it selects once the stores before it took theirs.
fn changed(
    old: &Record,
    before: &crate::stores::spec::StoreSpec,
    new: &Record,
    after: &crate::stores::spec::StoreSpec,
) -> bool {
    format!("{before:?}") != format!("{after:?}")
        || old.selections(&before.name) != new.selections(&after.name)
}

/// Start `name`'s engine under `record` on the daemon, and wait until it
/// joins the served set.
fn start(stores: &Stores, record: &Arc<Record>, name: &str) -> Result<(), ControlError> {
    let spec = record
        .store(name)
        .cloned()
        .ok_or_else(|| ControlError::Internal(format!("store {name:?} is not in the record")))?;
    stores
        .start_engine(spec, record.clone())
        .map_err(ControlError::Internal)?;
    if !stores.wait_joined(name, Instant::now() + ENGINE_WAIT) {
        return Err(ControlError::Internal(format!(
            "store {name:?}: its engine did not join within {} s",
            ENGINE_WAIT.as_secs()
        )));
    }
    Ok(())
}

/// What a source of the new record names that the old one did not, per
/// store: `(store, source, session id)`.
struct Named {
    kind: String,
    root: Option<String>,
    native: String,
}

fn newly_named(old: &Record, new: &Record) -> Vec<(String, Named, String)> {
    let mut named = Vec::new();
    for store in &new.stores {
        for source in &store.sources {
            let before: BTreeSet<String> = old
                .store(&store.name)
                .into_iter()
                .flat_map(|store| store.sources.iter())
                .filter(|other| other.runtime_id == source.runtime_id)
                .filter_map(|other| other.filters.include.as_ref())
                .flat_map(|include| include.sessions.iter().cloned())
                .collect();
            let Some(include) = &source.filters.include else {
                continue;
            };
            for native in include
                .sessions
                .iter()
                .filter(|native| !before.contains(*native))
            {
                named.push((
                    store.name.clone(),
                    Named {
                        kind: source.kind().to_string(),
                        root: source.root.clone(),
                        native: native.clone(),
                    },
                    rosetta_core::ids::session_id(&source.runtime_id, native),
                ));
            }
        }
    }
    named
}

fn read_only(db: &Path) -> Result<rusqlite::Connection, String> {
    rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("opening {}: {error}", db.display()))
}

/// Whether the projection at `db` holds session `id` listed and published:
/// its row is there and past pending.
fn holds_listed(db: &Path, id: &str) -> bool {
    read_only(db).is_ok_and(|conn| {
        conn.query_row(
            "SELECT 1 FROM session WHERE id = ?1 AND stream_state <> 'pending'",
            [id],
            |_| Ok(()),
        )
        .is_ok()
    })
}

/// Purge `ids` from store `name`'s projection (its engine is stopped, so its
/// lock is free), and tell the hub from the purge's effects: the sessions
/// leave its partition, and their owner is the store that holds them now.
/// Answers how many were purged.
fn purge(stores: &Stores, name: &str, db: &Path, ids: &[String]) -> Result<u64, String> {
    let _lock = crate::projection_lock(db)?;
    let mut store =
        Store::open(db).map_err(|error| format!("opening {}: {error:?}", db.display()))?;
    // A store opened here records no effects until it is asked to.
    store.observe_effects();
    store.observe_meta_effects();
    let purged = store
        .purge_sessions(ids)
        .map_err(|error| format!("store {name:?}: purging what moved: {error}"))?;
    // The purge's own effects take the sessions out of the store's partition
    // (a row the store no longer holds leaves it), in the store's name.
    {
        let _serving = crate::serve::named::serve_as(name);
        crate::engine::absorb_effects(&mut store, stores.hub())?;
    }
    Ok(ids
        .iter()
        .filter(|id| purged.sessions.contains(*id))
        .count() as u64)
}

/// Before store `name`'s engine stops: its reads go to its projection on
/// disk, read-only, until a new engine joins, so every read of what it holds
/// answers meanwhile. A store with nothing on disk yet has nothing to hold.
fn hold_reads(stores: &Stores, db: &Path, name: &str) {
    if StorePaths::of(db, name).db.is_file() {
        retire(stores, db, name);
    }
}

/// Serve store `name`'s folder read-only: what it holds stays listed and
/// readable, and nothing new is read. Its engine is stopped after.
fn retire(stores: &Stores, db: &Path, name: &str) {
    let paths = StorePaths::of(db, name);
    let projection = Arc::new(ProjectionReader::file(paths.db.clone()));
    let search: Arc<dyn SearchBackend> = Arc::new(Fts5SidecarSearch::new(paths.db.clone()));
    stores.serve(
        name,
        Served {
            projection: projection.clone(),
            search: search.clone(),
            health: None,
            footprint: None,
        },
    );
    if let Some(set) = stores.served_set() {
        set.insert(Arc::new(StoreHandle::new(
            name, paths.db, projection, search,
        )));
    }
}
