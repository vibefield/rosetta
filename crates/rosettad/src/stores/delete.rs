//! Deleting one store: mark it `deleting`, stop its engine and
//! its workers, drop it from the hub and the store set, rename its folder to
//! `.deleting-<name>-<ms>` and fsync the parent, then remove the folder. The
//! same steps run for a name in the record's `delete` at every start, before
//! any engine starts and before the first HTTP answer, and for every
//! `.deleting-*` folder a daemon left behind.
//!
//! Not built yet: the door answers 503, and the start-up sweep removes
//! nothing. A folder named in `delete` is listed `deleting` and is not served.

use std::path::Path;

use rosetta_protocol::DeleteStoreResponse;
use rosetta_server::ControlError;

use crate::stores::Record;
use crate::stores::set::Stores;

/// The door and a reload's step 4: delete the store `name`.
pub(crate) fn delete(stores: &Stores, name: &str) -> Result<DeleteStoreResponse, ControlError> {
    let _enrollment = stores.enrollment();
    // A delete drops the store from the hub before the store set, once built.
    let _ = (stores.hub(), name);
    Err(ControlError::ShuttingDown)
}

/// The start-up sweep of the record's `delete` and of `.deleting-*` folders.
/// Called before any engine starts and before the transport binds. It removes
/// nothing yet: every folder stays where it is.
pub(crate) fn sweep_at_start(stores_root: &Path, record: &Record) -> Result<(), String> {
    let _ = (stores_root, record);
    Ok(())
}
