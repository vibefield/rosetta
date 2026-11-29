//! Deleting one store. One function, reached three ways: the door
//! (`POST /api/stores/{name}/delete`), a reload whose record names the store in
//! `delete`, and the start-up sweep.
//!
//! Under the enrollment mutex, in this order (the door first purges what moved
//! under the running record and is listed by its gaining store, as a reload's
//! step 0 does):
//! 1. the store is marked `deleting`;
//! 2. its engine is stopped and the daemon waits until it has ended: its
//!    writer finished its current commit, its search worker was joined and
//!    its projection lock let go;
//! 3. it leaves the hub (every meta reader resyncs; a reader of a session it
//!    owned resyncs, then reads another owner or `not_found`);
//! 4. it leaves the served set, and what the daemon kept to answer for it
//!    (its projection reader, its search, its image cache) is dropped: the
//!    image cache takes no more work, and the delete waits (at most ten
//!    seconds) for the renditions under way to end. One ends when its answer
//!    has been written, and one still being made when the cache closes
//!    answers 404: past the wait no rendition of the store is made, and an
//!    answer its reader had not finished reading is still sent to it. A
//!    member of the store being sent is work of the same cache: it is read
//!    no further, so its connection ends short, and the wait covers the
//!    reads a connection already had. A reader that has stopped reading a
//!    large member therefore holds the delete for the ten seconds;
//! 5. its folder is renamed `.deleting-<name>-<ms>` and the parent is synced:
//!    from here nothing of it is listed or served;
//! 6. the renamed folder is removed. The answer waits at most five seconds for
//!    that; past them removal goes on in the background, and the next start
//!    finishes it.
//!
//! A name in the record's `delete` is deleted at every start before any engine
//! starts and before the first HTTP answer, and every `.deleting-*` folder a
//! daemon left is removed then too. Nothing outside the store's own folder is
//! ever touched: the name is the record's grammar (or exactly `_legacy`, whose
//! folder is `.legacy`), and the folder must be a real directory whose
//! canonical parent is `<db>.stores` (`paths::resolve_folder`).

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use rosetta_protocol::DeleteStoreResponse;
use rosetta_server::ControlError;

use crate::engine::now_ms;
use crate::stores::Record;
use crate::stores::paths::{
    HOME, LEGACY, deleting_name, deleting_of, is_store_name, resolve_folder,
};
use crate::stores::set::{Life, Stores};

/// How long a delete waits for the store's engine to stop.
const STOP_WAIT: Duration = Duration::from_secs(60);
/// How long the answer waits for the renamed folder to be removed.
const REMOVE_WAIT: Duration = Duration::from_secs(5);
/// How long a delete waits for the store's renditions under way, and for
/// what it was sending of its members, to end.
const RENDITION_WAIT: Duration = Duration::from_secs(10);

/// The door: delete the store `name`, refused while the record on disk still
/// names it in `stores`.
pub(crate) fn delete(stores: &Stores, name: &str) -> Result<DeleteStoreResponse, ControlError> {
    let _enrollment = stores.enrollment();
    if stores.is_stopping() {
        return Err(ControlError::ShuttingDown);
    }
    if name == HOME {
        return Err(ControlError::Invalid(
            "the home store is deleted with its data root, never alone".to_string(),
        ));
    }
    if !(is_store_name(name) || name == LEGACY) {
        return Err(ControlError::NotFound(format!("no store named {name:?}")));
    }
    // The old index still serves every session while the stores are built
    // from it, and knows no selection: it is kept until the split ends.
    if name == LEGACY && stores.split().is_some_and(|split| split.running()) {
        return Err(ControlError::Conflict(
            "the split of the old index into stores is running; its remnant is deleted once it ends"
                .to_string(),
        ));
    }
    let record = stores.reread().map_err(|error| {
        ControlError::Conflict(format!(
            "{error}; a store is deleted only once the record no longer names it"
        ))
    })?;
    if record.store(name).is_some() {
        return Err(ControlError::Conflict(format!(
            "store {name:?} is still named in the record's stores; a store is deleted only once the record no longer names it"
        )));
    }
    // A move made under the record the daemon runs whose gaining store lists
    // the session by now is purged from the store that lost it first, as a
    // reload's step 0 does: the store deleted next may be the one that gained
    // it. A session the record on disk gives back to the store that holds it
    // stays. A purge that fails is said, and the delete goes on.
    let running = std::sync::Arc::new(stores.record());
    if let Err(error) = crate::stores::reload::purge_moves(
        stores,
        &running,
        Some(&record),
        &mut std::collections::BTreeSet::new(),
    ) {
        eprintln!("before deleting store {name:?}, a move's purge failed: {error}");
    }
    delete_locked(stores, name)
}

/// The delete's six steps, the enrollment mutex held by the caller (the door,
/// or a reload's step 4).
pub(crate) fn delete_locked(
    stores: &Stores,
    name: &str,
) -> Result<DeleteStoreResponse, ControlError> {
    let folder = store_folder(stores.root(), name)?;
    let (sessions, bytes) = stores.figures(name);
    // 1. Marked: listed `deleting`, and an engine that joins now is stopped.
    stores.set_life(name, Life::Deleting);
    // 2. Its engine stops, and its writer and workers are joined.
    if let Err(error) = stores.stop_engine(name, STOP_WAIT) {
        stores.set_life(name, Life::Failed(error.clone()));
        return Err(ControlError::Internal(error));
    }
    // A store the split was building leaves it: the split no longer waits
    // for it to join.
    if let Some(split) = stores.split() {
        split.dropped(name);
    }
    // 3. The hub first, then the set: a reader finds no session of it before
    // its handle goes.
    stores.hub().remove_store(name, now_ms());
    // 4. Its handle, its readers and its image cache: the cache takes no
    // more work, and the renditions under way and the reads of members
    // already handed to a connection end, their bytes written, before its
    // folder goes.
    if let Some(set) = stores.served_set()
        && let Some(handle) = set.remove(name)
        && !handle.close_renditions(RENDITION_WAIT)
    {
        eprintln!(
            "store {name:?}: renditions or members were still being sent after {} s; its folder goes",
            RENDITION_WAIT.as_secs()
        );
    }
    stores.take_served(name);
    // 5. Out of every list and every route.
    let renamed = rename_aside(stores.root(), name, &folder).map_err(ControlError::Internal)?;
    stores.forget(name);
    // 6. Removed, or left to finish in the background.
    let removed = remove_within(renamed, REMOVE_WAIT);
    Ok(DeleteStoreResponse {
        deleted: name.to_string(),
        sessions,
        bytes,
        removed,
    })
}

/// The folder of store `name`, or why it is not deleted: no folder is a
/// store this daemon does not have (404); a folder that is a link, not a
/// directory or not a direct child of `<db>.stores` is refused (400).
fn store_folder(root: &Path, name: &str) -> Result<PathBuf, ControlError> {
    let candidate = if name == LEGACY {
        root.join(".legacy")
    } else {
        root.join(name)
    };
    if std::fs::symlink_metadata(&candidate).is_err() {
        return Err(ControlError::NotFound(format!("no store named {name:?}")));
    }
    resolve_folder(root, name).map_err(ControlError::Invalid)
}

/// Rename `folder` (store `name`'s) to `.deleting-<name>-<ms>` beside it and
/// sync the parent, so the rename outlives a crash.
fn rename_aside(root: &Path, name: &str, folder: &Path) -> Result<PathBuf, String> {
    let target = root.join(deleting_name(name, now_ms() as u64));
    std::fs::rename(folder, &target).map_err(|error| {
        format!(
            "store {name:?}: renaming {} to {}: {error}",
            folder.display(),
            target.display()
        )
    })?;
    std::fs::File::open(root)
        .and_then(|parent| parent.sync_all())
        .map_err(|error| format!("store {name:?}: syncing {}: {error}", root.display()))?;
    Ok(target)
}

/// Remove `folder` on a thread of its own and wait for it at most `wait`.
/// `true` once it is gone; `false` when it is still being removed (it goes on)
/// or could not be (the next start removes it).
fn remove_within(folder: PathBuf, wait: Duration) -> bool {
    let (done, finished) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("rosettad-store-remove".to_string())
        .spawn(move || {
            let outcome = std::fs::remove_dir_all(&folder);
            if let Err(error) = &outcome {
                eprintln!(
                    "removing {}: {error}; the next start removes it",
                    folder.display()
                );
            }
            let _ = done.send(outcome.is_ok());
        });
    if spawned.is_err() {
        return false;
    }
    finished.recv_timeout(wait).unwrap_or(false)
}

/// The start-up sweep, before any engine starts and before the transport
/// binds: every store the record names in `delete` whose folder is still there
/// is renamed and removed, then every `.deleting-*` folder a daemon left. A
/// folder the delete may not touch (a link, a file) is said and left. A folder
/// that cannot be renamed or removed is said and left too, and the daemon
/// starts: a store named in `delete` is listed `deleting` and never served, a
/// `.deleting-*` folder is never listed, and the next start tries again.
pub(crate) fn sweep_at_start(stores_root: &Path, record: &Record) -> Result<(), String> {
    for name in &record.delete {
        let folder = match store_folder(stores_root, name) {
            Ok(folder) => folder,
            Err(ControlError::NotFound(_)) => continue,
            Err(error) => {
                eprintln!("--enroll: store {name:?} in delete is left as it is: {error:?}");
                continue;
            }
        };
        if let Err(error) = rename_aside(stores_root, name, &folder) {
            eprintln!("--enroll: store {name:?} in delete is left for the next start: {error}");
        }
    }
    let Ok(read) = std::fs::read_dir(stores_root) else {
        return Ok(());
    };
    for entry in read.filter_map(Result::ok) {
        let left = entry
            .file_name()
            .to_str()
            .is_some_and(|name| deleting_of(name).is_some());
        // A link is never followed and never removed.
        if !left || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        if let Err(error) = std::fs::remove_dir_all(entry.path()) {
            eprintln!(
                "removing {}: {error}; the next start tries again",
                entry.path().display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "delete_tests.rs"]
mod tests;
