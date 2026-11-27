//! Today's index becomes stores: at the first start of a record
//! of stores over a data root that holds a single-store index, each store is
//! built from the old ledger while the old projection is served read-only, and
//! the old set is then moved under `<db>.stores/.legacy/`.
//!
//! Not built yet: a single-store index beside a record of stores is neither
//! served, written nor moved, and one line says so.

use std::path::Path;

use crate::stores::Record;

/// Called before any engine starts and before the transport binds.
pub(crate) fn run_if_needed(db: &Path, record: &Record) -> Result<(), String> {
    let _ = record;
    if db.exists() {
        eprintln!(
            "{}: an index of one store is here; a record of stores leaves it as it is (not served, not moved)",
            db.display()
        );
    }
    Ok(())
}
