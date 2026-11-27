//! A reload of the record while the daemon runs: new stores
//! start, stores that gain sources admit what is newly selected, a session
//! that moved is purged from the store that lost it once the gaining store
//! holds it, a store that left the record is deleted or retired, and order and
//! ownership are read again. All of it under the enrollment mutex.
//!
//! Not built yet: a reload answers 503, and a new record takes effect when
//! the daemon starts again, as it does for a daemon that has no reload.

use std::time::Duration;

use rosetta_protocol::ReloadResponse;
use rosetta_server::ControlError;

use crate::stores::selection_impl::RecordSelection;
use crate::stores::set::Stores;

/// Apply the record `stores` was started from, as it now reads on disk.
pub(crate) fn apply(stores: &Stores, wait: Duration) -> Result<ReloadResponse, ControlError> {
    let _enrollment = stores.enrollment();
    // What a reload reads once it is built: the record again at its path, and
    // each store's selection of it, which decides what the reload copies.
    let record = stores.record();
    let _ = (&record.path, RecordSelection::all(&record), wait);
    Err(ControlError::ShuttingDown)
}
