//! The price file this daemon was last given, kept beside the projection. It
//! is checked before it is kept, so a refused file never takes a good one's
//! place, and a restart prices as this process does.

use std::io::Write;
use std::path::{Path, PathBuf};

use rosetta_server::ControlError;

use crate::engine::now_ms;

/// Not named after the projection: a history folder is handed over only when
/// it knows every file that is (`family::tree`).
fn path(db: &Path) -> PathBuf {
    crate::projection_parent(db).join("prices.json")
}

/// Puts the kept file in use, before any store opens. The built-in table is
/// used while none is kept, and once a new build's own is the newer one.
pub(crate) fn load(db: &Path) {
    let path = path(db);
    let refused = match std::fs::read_to_string(&path) {
        Ok(file) => rosetta_pricing::adopt(&file, now_ms()).err(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => Some(error.to_string()),
    };
    if let Some(why) = refused {
        eprintln!("{} is not used: {why}", path.display());
    }
}

/// Puts a price file in use and keeps it for the next start.
pub(crate) fn adopt(db: &Path, file: &str) -> Result<(), ControlError> {
    rosetta_pricing::adopt(file, now_ms()).map_err(ControlError::Invalid)?;
    keep(&path(db), file).map_err(|error| {
        ControlError::Internal(format!("the prices are in use but not kept: {error}"))
    })
}

fn keep(path: &Path, file: &str) -> std::io::Result<()> {
    let _room = rosetta_admission::reserve(file.len() as u64)?;
    let mut kept = tempfile::NamedTempFile::new_in(crate::projection_parent(path))?;
    kept.write_all(file.as_bytes())?;
    kept.as_file().sync_all()?;
    kept.persist(path)?;
    Ok(())
}
