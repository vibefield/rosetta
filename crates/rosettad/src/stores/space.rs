//! Space needed for the legacy split. Its preflight and remnant count use
//! logical file lengths, unlike the live footprint's allocated blocks.

use std::io;
use std::path::Path;

/// A legacy part can have moved already. Missing optional parts count zero,
/// but an unreadable tree must never masquerade as a smaller copy.
pub(super) fn part_bytes(from: &Path, to: &Path) -> io::Result<u64> {
    for path in [from, to] {
        match path.symlink_metadata() {
            Ok(meta) if directory(&meta) => return folder_bytes(path),
            Ok(meta) if meta.is_file() => return Ok(meta.len()),
            Ok(_) => return Err(io::Error::other("unexpected legacy file type")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(0)
}

/// A required folder. Do not follow links into another volume, return a
/// partial count on errors or recurse on the stack for deeply nested media.
pub(super) fn folder_bytes(folder: &Path) -> io::Result<u64> {
    if !directory(&folder.symlink_metadata()?) {
        return Err(io::Error::other("expected a real legacy folder"));
    }
    let mut pending = vec![folder.to_path_buf()];
    let mut total = 0_u64;
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if directory(&meta) {
                pending.push(entry.path());
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
            } else {
                return Err(io::Error::other("unexpected entry in legacy folder"));
            }
        }
    }
    Ok(total)
}

fn directory(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x0400 != 0 {
            return false;
        }
    }
    meta.is_dir()
}

/// The bytes available to this user on the volume holding the destination.
#[cfg(target_os = "macos")]
pub(super) fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: the path is NUL-terminated and stat is writable for the call.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    Some(stat.f_bavail.saturating_mul(u64::from(stat.f_bsize)))
}

#[cfg(target_os = "linux")]
pub(super) fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: the path is NUL-terminated and stat is writable for the call.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    let size = if stat.f_frsize == 0 {
        stat.f_bsize
    } else {
        stat.f_frsize
    };
    let available = u128::from(stat.f_bavail) * u128::from(size);
    Some(u64::try_from(available).unwrap_or(u64::MAX))
}

#[cfg(windows)]
pub(super) fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut path: Vec<u16> = path.as_os_str().encode_wide().collect();
    if path.contains(&0) {
        return None;
    }
    path.push(0);
    let mut available = 0;
    // SAFETY: the directory is NUL-terminated. Only the caller's available
    // bytes are requested. The two optional volume totals are unused.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(available)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn free_bytes(_path: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_fifo_in_a_legacy_ledger_refuses_the_copy_before_it_can_block() {
        let temp = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(temp.path().join("999999.rledger"))
                .status()
                .unwrap()
                .success()
        );
        assert!(folder_bytes(temp.path()).is_err());
    }

    #[test]
    fn incomplete_measurement_is_unknown_and_moved_parts_count_once() {
        let temp = tempfile::tempdir().unwrap();
        let from = temp.path().join("ledger");
        let to = temp.path().join("moved");
        assert!(folder_bytes(&from).is_err());
        assert_eq!(part_bytes(&from, &to).unwrap(), 0);
        std::fs::create_dir_all(from.join("nested")).unwrap();
        std::fs::write(from.join("nested/1"), b"abc").unwrap();
        assert_eq!(part_bytes(&from, &to).unwrap(), 3);
        std::fs::rename(&from, &to).unwrap();
        assert_eq!(part_bytes(&from, &to).unwrap(), 3);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(temp.path(), to.join("loop")).unwrap();
            assert!(folder_bytes(&to).is_err());
            assert!(part_bytes(&from, &to).is_err());
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn only_an_available_volume_can_be_measured() {
        let temp = tempfile::tempdir().unwrap();
        assert!(free_bytes(temp.path()).is_some());
        assert!(free_bytes(&temp.path().join("missing")).is_none());
    }
}
