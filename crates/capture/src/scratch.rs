//! A daemon owns one storage attachment for its entire lifetime. Its workers
//! share the same capture scratch directory, including after enrollment reload.
//! Rebinding requires stopping the child. A standalone capture uses tempfile's
//! platform default as before.

use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use same_file::Handle;

static SCRATCH: OnceLock<Scratch> = OnceLock::new();

struct Scratch {
    path: PathBuf,
    directory: Handle,
}

/// Pin an existing, supervisor-provisioned private directory before starting
/// any capture work. Never recreate a missing path or fall back to system
/// temporary storage on an allocation failure.
///
/// This is an attachment identity check for a trusted directory. The owner
/// must keep the tree private and stop the child before moving the vault.
pub fn configure_scratch_root(root: &Path) -> io::Result<()> {
    if !root.is_absolute() || root.components().any(|c| c == Component::ParentDir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "scratch requires an absolute path without parent traversal",
        ));
    }
    require_directory(root)?;
    let path = root.canonicalize()?;
    let directory = Handle::from_path(&path)?;
    let scratch = Scratch { path, directory };
    // Refuse a read-only attachment before any engine can publish readiness.
    let probe = scratch.snapshot_dir()?;
    drop(tempfile::tempfile_in(probe.path())?);
    probe.close()?;
    SCRATCH
        .set(scratch)
        .map_err(|_| io::Error::new(io::ErrorKind::AlreadyExists, "scratch root already bound"))
}

fn require_directory(path: &Path) -> io::Result<()> {
    let metadata = path.symlink_metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT includes junctions and mounted folders.
        if metadata.file_attributes() & 0x0400 != 0 {
            return Err(io::Error::other("scratch cannot be a reparse point"));
        }
    }
    if !metadata.is_dir() {
        return Err(io::Error::other(
            "scratch must be a directory, not a link or file",
        ));
    }
    Ok(())
}

impl Scratch {
    fn verify(&self) -> io::Result<()> {
        require_directory(&self.path)?;
        if Handle::from_path(&self.path)? != self.directory {
            return Err(io::Error::other("scratch directory was replaced"));
        }
        Ok(())
    }

    fn snapshot_dir(&self) -> io::Result<tempfile::TempDir> {
        self.verify()?;
        let mut builder = tempfile::Builder::new();
        builder.prefix(".rosetta-snapshot-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let dir = builder.tempdir_in(&self.path)?;
        self.verify()?;
        Ok(dir)
    }
}

pub(crate) fn snapshot_dir() -> io::Result<tempfile::TempDir> {
    match SCRATCH.get() {
        Some(scratch) => scratch.snapshot_dir(),
        None => tempfile::TempDir::new(),
    }
}

pub(crate) fn decoded_spool() -> io::Result<File> {
    let Some(scratch) = SCRATCH.get() else {
        return tempfile::tempfile();
    };
    scratch.verify()?;
    let file = tempfile::tempfile_in(&scratch.path)?;
    scratch.verify()?;
    Ok(file)
}
