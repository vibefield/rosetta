//! A reload of the record while the daemon runs (`POST /api/enrollment/reload`).
//! The record file stays the one truth: the reload reads it again at the path
//! the daemon started from, refuses it whole when it does not stand (nothing
//! changes), and applies the difference under the enrollment mutex, in this
//! order:
//! 0. every move made under the record the daemon runs (step 4 below) whose
//!    gaining store lists the session by now is purged from the store that
//!    lost it, under that record, before the new record can retire or delete
//!    the gaining store;
//! 1. a store the record adds starts (its engine starts on the daemon's own
//!    scope and joins the served set once it hands its parts);
//! 2. a store whose sources or selection changed (its own, or what an earlier
//!    store now takes before it) reads under the new record. When its sources
//!    stay but for their filters, every runtime of it is read by chosen
//!    sessions before and after, and its engine reads live past its inventory
//!    (`reselect`), the running engine takes the new selection in its live
//!    loop: the reload waits for its answer until its own deadline, and an
//!    engine still reading what it admits then answers later. Any other
//!    changed store starts again: its engine stops, then starts warm, so it
//!    admits what is newly selected and reads again nothing it holds; its old
//!    handle answers every read meanwhile.
//!    One that now takes in more (a source over another runtime, or a source
//!    that selects more) reads `canonical_ready` false from the reload until
//!    the engine started under the new record has finished its inventory; one
//!    that only narrows keeps the flag as it was;
//! 3. the reload waits, at most `wait`, until every session newly named by an
//!    `include.sessions` is listed by the store that names it;
//! 4. a session that MOVED (the store that holds it no longer takes it, and
//!    another store of the record takes it and holds it listed and published)
//!    is purged from the store that lost it, with that store's engine stopped
//!    and the store last in the hub's order meanwhile (so the moved session is
//!    answered from the store that holds it now, across the purge's commit),
//!    and the hub learns it from the purge's own effects before the store's
//!    engine starts again; the members nothing in that store names any more
//!    are swept from its folder meanwhile, so none of the session's is served
//!    from it. Nothing is purged without a move: a session no store
//!    takes stays where it is, and one whose file is gone cannot be copied, so
//!    it never moves;
//! 5. a store the record no longer names is deleted when the record names it
//!    in `delete` (`stores::delete`), else retired: its engine stops and its
//!    folder is served read-only;
//! 6. the hub learns the order, then the served set.
//!
//! A move whose copy is not yet listed when the wait ends is not purged by
//! this reload: the losing store keeps its copy (the hub answers from the first
//! store that holds it, so nothing is listed twice) until the next reload, or
//! the delete door, purges it in its step 0, or a rebuild of that store does.
//! When the next record clears the gaining store before that store has listed
//! the session, nothing else holds it, so it is no move: the store that lost it
//! keeps it, listed and readable (nothing is purged without a move).

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rosetta_pipeline::{EffectiveSelection, FilterSet, SourceFilters};
use rosetta_protocol::{
    ReloadResponse, ReloadedStore, SelectedSession, SelectionState, SplitState, StoreChange,
};
use rosetta_search::{Fts5SidecarSearch, SearchBackend};
use rosetta_server::{ControlError, ProjectionReader, StoreHandle};
use rosetta_store::Store;

use crate::enroll::ENROLLMENT_FORMAT_2;
use crate::stores::Record;
use crate::stores::paths::StorePaths;
use crate::stores::set::{Reselected, STOPPING, Served, Stores};

/// How long a reload waits for one store's engine to stop, or to join.
const ENGINE_WAIT: Duration = Duration::from_secs(60);

/// Apply the record `stores` was started from, as it now reads on disk.
///
/// A reload never leaves a store it stopped without an engine: when it fails
/// part way, every store it stopped that the running record still names
/// starts again under that record before the error is answered, and a store
/// whose start failed is listed `failed` with its error. A later reload of
/// the same record starts again a named store whose engine is not running
/// (one failed by its own error excepted).
pub(crate) fn apply(stores: &Stores, wait: Duration) -> Result<ReloadResponse, ControlError> {
    let _enrollment = stores.enrollment();
    if stores.is_stopping() {
        return Err(ControlError::ShuttingDown);
    }
    let mut stopped = BTreeSet::new();
    let applied = apply_locked(stores, wait, &mut stopped);
    if applied.is_err() {
        let running = Arc::new(stores.record());
        for name in &stopped {
            if running.store(name).is_some()
                && !stores.engine_running(name)
                && !stores.is_deleting(name)
                && let Err(error) = start(stores, &running, name)
            {
                eprintln!("store {name:?}: starting again after a failed reload: {error:?}");
            }
        }
    }
    applied
}

fn apply_locked(
    stores: &Stores,
    wait: Duration,
    stopped: &mut BTreeSet<String>,
) -> Result<ReloadResponse, ControlError> {
    let deadline = Instant::now() + wait;
    let old = Arc::new(stores.record());
    let new = stores.reread().map_err(ControlError::Invalid)?;
    if new.format != ENROLLMENT_FORMAT_2 {
        return Err(ControlError::Conflict(
            "the record is in format 1; a daemon of stores reads it only when it starts again"
                .to_string(),
        ));
    }
    let new = Arc::new(new);
    let internal = ControlError::Internal;
    // What engines answered since: a selection read past an earlier reload's
    // wait settles what was owed, or marks its engine to be started again.
    stores.poll_reselects();

    // 0. A move an earlier reload made whose gaining store lists the session
    // by now is purged from the store that lost it, under the record that
    // move was made under, before this record can retire or delete the store
    // that gained it. A session the new record gives back to the store that
    // still holds it has not moved, and stays there.
    let mut removed_sessions = purge_moves(stores, &old, Some(new.as_ref()), stopped)?;

    // What changed, store by store. A store the record names whose engine is
    // not running (a reload that failed part way left it so) starts again,
    // unless it failed by an error of its own.
    let mut changes: Vec<ReloadedStore> = Vec::new();
    let mut started: Vec<String> = Vec::new();
    for store in &new.stores {
        let change = match old.store(&store.name) {
            None => StoreChange::Added,
            Some(before) if changed(&old, before, &new, store) => StoreChange::Updated,
            Some(_) => StoreChange::Unchanged,
        };
        // An engine that could not take an earlier reload's selection in
        // starts again too.
        let idle = change == StoreChange::Unchanged
            && (!stores.engine_running(&store.name) || stores.restart_due(&store.name))
            && !stores.failed(&store.name)
            && !stores.is_deleting(&store.name);
        if change != StoreChange::Unchanged || idle {
            started.push(store.name.clone());
        }
        changes.push(row(&store.name, change));
    }

    // 1 and 2. A store whose sources stay and whose runtimes are read by
    // chosen sessions before and after takes its new selection in while its
    // engine runs; any other changed store stops. The new record stands;
    // added and stopped stores start under it and join.
    let db = stores.root_db();
    let mut reselected = Vec::new();
    let mut restarted = Vec::new();
    for name in &started {
        // A store the record names again over a folder that holds a
        // projection (a retired one) is not canonical until its engine has
        // read under the new record: what it holds was read under another.
        if old.store(name).is_none() && StorePaths::of(&db, name).db.is_file() {
            stores.owe_inventory(name);
        }
        if old.store(name).is_some() {
            // A store that now takes in more is not canonical again until it
            // has read what it takes in under the new record.
            if widens(&old, &new, name) {
                stores.owe_inventory(name);
            }
            if crate::stores::reselect::reselectable(&old, &new, name)
                && stores.engine_live(name)
                && !stores.restart_due(name)
            {
                reselected.push(name.clone());
                continue;
            }
            if stores.engine_running(name) {
                hold_reads(stores, &db, name);
                stopped.insert(name.clone());
                stores.stop_engine(name, ENGINE_WAIT).map_err(internal)?;
            }
        }
        restarted.push(name.clone());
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
    let mut absent = BTreeSet::new();
    for name in &reselected {
        match stores.reselect_engine(name, new.selections(name), deadline, ENGINE_WAIT) {
            Ok(Reselected::Answered(found)) => {
                for (_, runner) in found {
                    absent.extend(
                        runner
                            .absent
                            .into_iter()
                            .map(|native| (name.clone(), native)),
                    );
                }
                stores.settle_owed(name);
            }
            // The engine took the selection and reads on past the wait: the
            // reload answers by its wait (each id as its store holds it now),
            // and what the store owes settles on the engine's own answer.
            Ok(Reselected::Reading) => {}
            // An engine that could not take it in starts again under the new
            // record, as any other changed store does.
            Err(error) => {
                eprintln!("store {name:?}: starting its engine again: {error}");
                hold_reads(stores, &db, name);
                stopped.insert(name.clone());
                stores.stop_engine(name, ENGINE_WAIT).map_err(internal)?;
                restarted.push(name.clone());
            }
        }
    }
    for name in &restarted {
        start(stores, &new, name)?;
        stopped.remove(name);
    }

    // 3. Every newly named session, listed by the store that names it, or
    // found absent by it.
    let named = newly_named(&old, &new);
    let mut listed: BTreeSet<(String, String)> = BTreeSet::new();
    loop {
        listed.extend(listed_of(stores, &db, &named, &listed));
        if named.iter().all(|(store, source, id)| {
            absent.contains(&(store.clone(), source.native.clone()))
                || listed.contains(&(store.clone(), id.clone()))
        }) {
            break;
        }
        // A stop ends the wait: the daemon answers what it has.
        if Instant::now() >= deadline || stores.is_stopping() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    // 4. Moves: copy, then purge.
    removed_sessions += purge_moves(stores, &new, None, stopped)?;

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
            // A store the split was building leaves it: the split no longer
            // waits for it to join.
            if let Some(split) = stores.split() {
                split.dropped(&store.name);
            }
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

    listed.extend(listed_of(stores, &db, &named, &listed));
    let selected = named
        .into_iter()
        .map(|(store, source, id)| {
            let state = if listed.contains(&(store.clone(), id.clone())) {
                SelectionState::Listed
            } else if absent.contains(&(store.clone(), source.native.clone()))
                && !held_anywhere(stores, &db, &id)
            {
                SelectionState::Absent
            } else {
                SelectionState::Pending
            };
            SelectedSession {
                store,
                kind: source.kind,
                root: source.root,
                native_session_id: source.native,
                session_id: id,
                state,
            }
        })
        .collect();
    Ok(ReloadResponse {
        format: ENROLLMENT_FORMAT_2,
        stores: changes,
        selected,
        removed_sessions,
        // A reload during the split answers its progress; a store still
        // splitting applies the new record when its engine starts.
        split: stores
            .split()
            .and_then(|split| split.progress())
            .filter(|split| split.state == SplitState::Running),
    })
}

/// Purge every session that MOVED under `record`, store by store: the store
/// that holds it no longer takes it, and another store of `record` takes it
/// and holds it listed and published (`rebuild::given_up`). For the length of
/// each purge the losing store is last in the hub's order and its reads are
/// held on its projection on disk; its engine stops, the sessions are purged
/// and the hub learns it, then the engine starts again under `record`, whether
/// or not the purge stood. A store that failed, is being rebuilt or has no
/// projection yet is passed. With `keep` (the record about to be applied), a
/// session it gives the losing store again is not purged. Answers how many
/// sessions were purged.
pub(crate) fn purge_moves(
    stores: &Stores,
    record: &Arc<Record>,
    keep: Option<&Record>,
    stopped: &mut BTreeSet<String>,
) -> Result<u64, ControlError> {
    let db = stores.root_db();
    let internal = ControlError::Internal;
    let mut removed_sessions = 0_u64;
    for store in &record.stores {
        let paths = StorePaths::of(&db, &store.name);
        // A store that failed by an error of its own runs no engine and may
        // hold no readable projection, and one being rebuilt holds one on
        // another schema: nothing is purged from either now.
        if !paths.db.is_file() || stores.failed(&store.name) || stores.rebuilding(&store.name) {
            continue;
        }
        let ids = {
            let conn = read_only(&paths.db).map_err(internal)?;
            crate::stores::rebuild::given_up(&db, record, &store.name, &conn, keep)
                .map_err(internal)?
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
        stopped.insert(store.name.clone());
        let purged = stores
            .stop_engine(&store.name, ENGINE_WAIT)
            .and_then(|()| purge(stores, &store.name, &paths.db, &ids));
        stores.hub().set_stores(stores.served_order());
        // The engine starts again whether or not the purge stood, before its
        // error is answered: a store is never left without one.
        let restarted = start(stores, record, &store.name);
        if restarted.is_ok() {
            stopped.remove(&store.name);
        }
        removed_sessions += purged.map_err(internal)?;
        restarted?;
    }
    Ok(removed_sessions)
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

/// Whether store `name` takes in more under `new` than under `old`: a source
/// over a runtime it did not read before, or a source whose selection is not
/// shown to lie within the one it had. What cannot be shown narrower counts as
/// wider, so a store is never called canonical early.
fn widens(old: &Record, new: &Record, name: &str) -> bool {
    let before = old.selections(name);
    new.selections(name).iter().any(|(runtime, after)| {
        before
            .get(runtime)
            .is_none_or(|before| !within(after, before))
    })
}

/// Whether every session `after` selects, `before` selected too, judged on
/// the filters alone: its own filters select within the old ones, and what
/// each earlier source took before it, some earlier source still takes.
fn within(after: &EffectiveSelection, before: &EffectiveSelection) -> bool {
    filters_within(&after.own, &before.own)
        && before.shadowed_by.iter().all(|earlier| {
            after
                .shadowed_by
                .iter()
                .any(|now| filters_within(earlier, now))
        })
}

/// Whether every session `small` selects, `large` selects too: `small` takes
/// in no more (no whole root where there was a list, no id or folder the list
/// lacked) and leaves out at least as much.
fn filters_within(small: &SourceFilters, large: &SourceFilters) -> bool {
    let taken_in = match (&small.include, &large.include) {
        (_, None) => true,
        (None, Some(_)) => false,
        (Some(small), Some(large)) => names_within(small, large),
    };
    taken_in && names_within(&large.exclude, &small.exclude)
}

/// Whether `small` names no session and no folder that `large` does not.
fn names_within(small: &FilterSet, large: &FilterSet) -> bool {
    small.sessions.is_subset(&large.sessions)
        && small
            .projects
            .roots()
            .all(|root| large.projects.roots().any(|other| other == root))
}

/// Start `name`'s engine under `record` on the daemon, and wait until it
/// joins the served set, or begins to rebuild a projection on another schema
/// (listed `rebuilding`, it joins once rebuilt). A start that fails leaves the
/// store listed `failed` with its error; one refused because the daemon is
/// stopping is `shutting_down`.
fn start(stores: &Stores, record: &Arc<Record>, name: &str) -> Result<(), ControlError> {
    let spec = record
        .store(name)
        .cloned()
        .ok_or_else(|| ControlError::Internal(format!("store {name:?} is not in the record")))?;
    if let Err(error) = stores.start_engine(spec, record.clone()) {
        if error == STOPPING {
            return Err(ControlError::ShuttingDown);
        }
        stores.start_failed(name, &error);
        return Err(ControlError::Internal(error));
    }
    if !stores.wait_joined(name, Instant::now() + ENGINE_WAIT) {
        if stores.is_stopping() {
            return Err(ControlError::ShuttingDown);
        }
        let error = format!(
            "store {name:?}: its engine did not join within {} s",
            ENGINE_WAIT.as_secs()
        );
        stores.start_failed(name, &error);
        return Err(ControlError::Internal(error));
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

/// Whether any store folder's projection holds a row of session `id`, in any
/// state: such a session is not absent though the store that names it has
/// none (its file is gone and another store holds what was read of it).
fn held_anywhere(stores: &Stores, db: &Path, id: &str) -> bool {
    let folders = Stores::folders(stores.root());
    // A store being rebuilt is not read (see `listed_of`).
    folders
        .iter()
        .filter(|name| !stores.rebuilding(name))
        .any(|name| {
            read_only(&StorePaths::of(db, name).db).is_ok_and(|conn| {
                conn.query_row("SELECT 1 FROM session WHERE id = ?1", [id], |_| Ok(()))
                    .is_ok()
            })
        })
}

/// Of the sessions `named` names that `known` does not hold yet, the
/// `(store, session id)` pairs whose store's projection holds them listed and
/// published (the row is there and past pending): one read connection per
/// store. A store being rebuilt lists nothing and its projection is not
/// opened (its rebuild installs a new one once nothing reads the old).
fn listed_of(
    stores: &Stores,
    db: &Path,
    named: &[(String, Named, String)],
    known: &BTreeSet<(String, String)>,
) -> Vec<(String, String)> {
    let mut by_store: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
    for (store, _, id) in named {
        if !known.contains(&(store.clone(), id.clone())) && !stores.rebuilding(store) {
            by_store.entry(store).or_default().push(id);
        }
    }
    let mut found = Vec::new();
    for (store, ids) in by_store {
        let Ok(conn) = read_only(&StorePaths::of(db, store).db) else {
            continue;
        };
        let Ok(mut query) = conn
            .prepare_cached("SELECT 1 FROM session WHERE id = ?1 AND stream_state <> 'pending'")
        else {
            continue;
        };
        for id in ids {
            if query.exists([id]).unwrap_or(false) {
                found.push((store.to_string(), id.to_string()));
            }
        }
    }
    found
}

/// Purge `ids` from store `name`'s projection (its engine is stopped, so its
/// lock is free), and tell the hub from the purge's effects: the sessions
/// leave its partition, and their owner is the store that holds them now.
/// Answers how many were purged.
///
/// What a writer keeps in its own memory of a session (the usage owners of
/// its responses, the RAM reconciliation of its rows) is the stopped engine's
/// and ended with it; this store is opened for the purge alone and has learnt
/// nothing, and the engine started after it opens with both empty. So no
/// writer of this store keeps a purged session after the purge.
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
    // What only the purged sessions named leaves this store's folder now,
    // while none of its writers runs: nothing of a session that moved out is
    // left here to be served by address (the store that holds it now has its
    // own copy). A failure leaves the members for the next sweep.
    if !purged.sessions.is_empty()
        && let Err(error) = rosetta_store::assets::prune_unreferenced_members(store.conn(), db)
    {
        eprintln!("store {name:?}: member cleanup deferred: {error}");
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
        let handle = StoreHandle::new(name, paths.db, projection, search);
        // The store keeps the image cache its renditions go through.
        let handle = match set.get(name) {
            Some(held) => handle.sharing_renditions_of(&held),
            None => handle,
        };
        set.insert(Arc::new(handle));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(stores: serde_json::Value) -> Record {
        let text =
            crate::stores::fixture_record(serde_json::json!({ "format": 2, "stores": stores }));
        crate::stores::parse(
            &text,
            Path::new("/r/record.json"),
            &crate::registry(),
            Path::new("/home/u"),
        )
        .unwrap()
    }

    /// Store `alpha` with one Claude Code source over its own root.
    fn alpha(source: serde_json::Value) -> Record {
        let mut source = source;
        source["kind"] = "claude-code".into();
        record(serde_json::json!([{ "name": "alpha", "sources": [source] }]))
    }

    #[test]
    fn a_store_widens_when_it_takes_in_more_and_never_when_it_only_narrows() {
        use serde_json::json;
        let sessions = |ids: &[&str]| alpha(json!({ "include": { "sessions": ids } }));
        let projects = |paths: &[&str]| alpha(json!({ "include": { "projects": paths } }));
        let leaving = |ids: &[&str]| alpha(json!({ "exclude": { "sessions": ids } }));
        let whole = alpha(json!({}));
        let cases = [
            (
                "a session more",
                sessions(&["n1"]),
                sessions(&["n1", "n2"]),
                true,
            ),
            (
                "a session fewer",
                sessions(&["n1", "n2"]),
                sessions(&["n1"]),
                false,
            ),
            ("the same", sessions(&["n1"]), sessions(&["n1"]), false),
            (
                "the whole root for a list",
                sessions(&["n1"]),
                whole.clone(),
                true,
            ),
            (
                "a list for the whole root",
                whole.clone(),
                sessions(&["n1"]),
                false,
            ),
            (
                "a folder more",
                projects(&["/w/a"]),
                projects(&["/w/a", "/w/b"]),
                true,
            ),
            (
                "a folder fewer",
                projects(&["/w/a", "/w/b"]),
                projects(&["/w/a"]),
                false,
            ),
            ("leaves out less", leaving(&["n2"]), whole.clone(), true),
            ("leaves out more", whole.clone(), leaving(&["n2"]), false),
        ];
        for (what, old, new, wider) in cases {
            assert_eq!(widens(&old, &new, "alpha"), wider, "{what}");
        }
    }

    #[test]
    fn a_source_over_another_root_widens_and_a_source_left_out_does_not() {
        use serde_json::json;
        let one = record(json!([{ "name": "alpha", "sources": [
            { "kind": "claude-code", "root": "/srv/a" },
        ] }]));
        let two = record(json!([{ "name": "alpha", "sources": [
            { "kind": "claude-code", "root": "/srv/a" },
            { "kind": "claude-code", "root": "/srv/b" },
        ] }]));
        assert!(widens(&one, &two, "alpha"));
        assert!(!widens(&two, &one, "alpha"));
    }

    #[test]
    fn a_store_widens_when_an_earlier_store_takes_less_before_it() {
        use serde_json::json;
        let taking = |ids: &[&str]| {
            record(json!([
                { "name": "beta", "sources": [{ "kind": "claude-code", "include": { "sessions": ids } }] },
                { "name": "alpha", "sources": [{ "kind": "claude-code" }] },
            ]))
        };
        let (before, after) = (taking(&["n1", "n2"]), taking(&["n1"]));
        assert!(
            widens(&before, &after, "alpha"),
            "beta no longer shadows n2"
        );
        assert!(!widens(&before, &after, "beta"));
        assert!(!widens(&after, &before, "alpha"), "beta shadows more");
    }
}
