//! A managed child owns its SQLite runtime from startup to exit. Install
//! one shim over the bundled Unix or Windows VFS before opening the first
//! connection. This catches projection pages, backups, journals, checkpoints,
//! FTS merges and sorter spills even when SQLite creates its own files.
//!
//! The native VFS still owns the entire file object, locking, sync and mmap.
//! Replace only its method table, restoring the original before native close.
//! Neither credentials nor names go through the capacity channel.

use std::ffi::{CString, c_int, c_void};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::ptr;

use rusqlite::ffi::{self, sqlite3_file, sqlite3_filename, sqlite3_io_methods, sqlite3_vfs};
use same_file::Handle;

const NAME: &std::ffi::CStr = c"rosetta-managed-v1";

#[repr(C)]
struct Vfs {
    table: sqlite3_vfs,
    native: *mut sqlite3_vfs,
    scratch: PathBuf,
    directory: Handle,
}

#[repr(C)]
struct Methods {
    table: sqlite3_io_methods,
    native: *const sqlite3_io_methods,
    // Some native VFSes retain zName until xClose.
    _temporary: Option<Filename>,
}

struct Filename(sqlite3_filename);
impl Drop for Filename {
    fn drop(&mut self) {
        // SAFETY: allocated by sqlite3_create_filename, owned exactly once.
        unsafe { ffi::sqlite3_free_filename(self.0) };
    }
}

impl Vfs {
    fn temporary(&self) -> Option<Filename> {
        if !self.scratch.symlink_metadata().ok()?.is_dir()
            || Handle::from_path(&self.scratch).ok()? != self.directory
        {
            return None;
        }
        let mut random = [0u8; 16];
        // SAFETY: write exactly 16 bytes into a 16-byte array.
        unsafe { ffi::sqlite3_randomness(16, random.as_mut_ptr().cast()) };
        let path = self
            .scratch
            .join(format!(".sql-{:032x}", u128::from_ne_bytes(random)));
        let path = CString::new(path.to_str()?).ok()?;
        if path.as_bytes().len() >= usize::try_from(self.table.mxPathname).ok()? {
            return None;
        }
        // SAFETY: SQLite copies these strings and supplies the extra filename
        // padding required by its URI helpers, including on Windows.
        let name = unsafe {
            ffi::sqlite3_create_filename(
                path.as_ptr(),
                c"".as_ptr(),
                c"".as_ptr(),
                0,
                ptr::null_mut(),
            )
        };
        if name.is_null() {
            None
        } else {
            Some(Filename(name))
        }
    }
}

/// Called once, before starting the managed engines. Never installed in a
/// standalone process or in fieldd's offline family verification CLI.
pub(super) fn install(scratch: &Path) -> io::Result<()> {
    let unavailable = || io::Error::other("managed SQLite VFS unavailable");
    if !rosetta_admission::managed() || !scratch.is_absolute() {
        return Err(unavailable());
    }
    let directory = Handle::from_path(scratch)?;
    // SAFETY: the bundled default VFS is a static native SQLite v3 table.
    // SQLite keeps the registered pointer. On success the copy and the
    // directory handle live until process exit. No later re-registration.
    unsafe {
        let native = ffi::sqlite3_vfs_find(ptr::null());
        if native.is_null()
            || (*native).iVersion != 3
            || (*native).xOpen.is_none()
            || !ffi::sqlite3_vfs_find(NAME.as_ptr()).is_null()
        {
            return Err(unavailable());
        }
        let mut vfs = Box::new(Vfs {
            table: *native,
            native,
            scratch: scratch.to_owned(),
            directory,
        });
        vfs.table.zName = NAME.as_ptr();
        vfs.table.pNext = ptr::null_mut();
        vfs.table.xOpen = Some(open);
        let registered = Box::into_raw(vfs);
        if ffi::sqlite3_vfs_register(registered.cast(), 1) != ffi::SQLITE_OK {
            drop(Box::from_raw(registered));
            return Err(unavailable());
        }
    }
    Ok(())
}

unsafe extern "C" fn open(
    vfs: *mut sqlite3_vfs,
    name: sqlite3_filename,
    file: *mut sqlite3_file,
    flags: c_int,
    output: *mut c_int,
) -> c_int {
    // SAFETY: SQLite calls the registered table on its enclosing Vfs
    // (first field, repr(C)), with storage for the native file. xOpen
    // failures must expose a null pMethods unless xClose is still required.
    unsafe {
        (*file).pMethods = ptr::null();
        let wrapper = &*vfs.cast::<Vfs>();
        let Some(open_native) = (*wrapper.native).xOpen else {
            return ffi::SQLITE_CANTOPEN;
        };
        let temporary = if name.is_null() {
            let required = ffi::SQLITE_OPEN_CREATE
                | ffi::SQLITE_OPEN_EXCLUSIVE
                | ffi::SQLITE_OPEN_DELETEONCLOSE;
            if flags & required != required {
                return ffi::SQLITE_CANTOPEN;
            }
            let Ok(Some(path)) = catch_unwind(AssertUnwindSafe(|| wrapper.temporary())) else {
                return ffi::SQLITE_CANTOPEN;
            };
            Some(path)
        } else {
            None
        };
        let path = temporary.as_ref().map_or(name, |p| p.0);
        let result = open_native(wrapper.native, path, file, flags, output);
        let native = (*file).pMethods;
        if native.is_null() {
            return if result == ffi::SQLITE_OK {
                ffi::SQLITE_CANTOPEN
            } else {
                result
            };
        }
        // Both native VFSes in bundled SQLite expose full v3 method tables.
        if result != ffi::SQLITE_OK || (*native).iVersion != 3 {
            if let Some(close_native) = (*native).xClose {
                close_native(file);
            }
            (*file).pMethods = ptr::null();
            return if result == ffi::SQLITE_OK {
                ffi::SQLITE_CANTOPEN
            } else {
                result
            };
        }
        let mut table = *native;
        table.xClose = Some(close);
        table.xWrite = Some(write);
        table.xTruncate = Some(truncate);
        table.xFileControl = Some(control);
        if table.xShmMap.is_some() {
            table.xShmMap = Some(shm_map);
        }
        let methods = Box::new(Methods {
            table,
            native,
            _temporary: temporary,
        });
        (*file).pMethods = Box::into_raw(methods).cast();
        ffi::SQLITE_OK
    }
}

unsafe extern "C" fn close(file: *mut sqlite3_file) -> c_int {
    // SAFETY: the per-file table was boxed by open(). SQLite calls xClose
    // exactly once, after all other operations on this file have returned.
    unsafe {
        let methods = Box::from_raw((*file).pMethods.cast_mut().cast::<Methods>());
        (*file).pMethods = methods.native;
        match (*methods.native).xClose {
            Some(close_native) => close_native(file),
            None => ffi::SQLITE_IOERR_CLOSE,
        }
    }
}

// SAFETY: called only from the installed Methods callbacks. The native
// method table is immutable and remains valid throughout an open file.
unsafe fn native(file: *mut sqlite3_file) -> sqlite3_io_methods {
    unsafe { *(*(*file).pMethods.cast::<Methods>()).native }
}

fn admitted(bytes: u64, run: impl FnOnce() -> c_int) -> c_int {
    // Never unwind across a C callback. An unavailable host, invalid amount
    // or reservation failure must stop the operation before the native write.
    catch_unwind(AssertUnwindSafe(|| {
        let Ok(Some(_permit)) = rosetta_admission::reserve(bytes) else {
            return ffi::SQLITE_FULL;
        };
        run()
    }))
    .unwrap_or(ffi::SQLITE_IOERR)
}

// Charge the bytes touched even on rewrite (copy-on-write filesystems).
// Cover holes too, since the host may allocate a whole gap on a seek.
fn write_bound(length: i64, offset: i64, count: c_int) -> Option<u64> {
    if length < 0 || offset < 0 || count <= 0 {
        return None;
    }
    let end = offset.checked_add(i64::from(count))? as u64;
    let first = (offset.min(length) as u64) & !4095;
    Some(end.next_multiple_of(4096) - first)
}

unsafe extern "C" fn write(
    file: *mut sqlite3_file,
    buf: *const c_void,
    count: c_int,
    offset: i64,
) -> c_int {
    // SAFETY: forward the exact SQLite arguments to this handle's own
    // xWrite. The size query uses the already-open handle, never a path.
    unsafe {
        let methods = native(file);
        let (Some(size), Some(write_native)) = (methods.xFileSize, methods.xWrite) else {
            return ffi::SQLITE_IOERR_WRITE;
        };
        let mut length = 0;
        if size(file, &mut length) != ffi::SQLITE_OK {
            return ffi::SQLITE_IOERR_FSTAT;
        }
        let Some(bound) = write_bound(length, offset, count) else {
            return ffi::SQLITE_IOERR_WRITE;
        };
        admitted(bound, || write_native(file, buf, count, offset))
    }
}

unsafe extern "C" fn truncate(file: *mut sqlite3_file, length: i64) -> c_int {
    // SAFETY: native callbacks receive the original handle and output size.
    unsafe {
        let methods = native(file);
        let (Some(size), Some(truncate_native)) = (methods.xFileSize, methods.xTruncate) else {
            return ffi::SQLITE_IOERR_TRUNCATE;
        };
        let mut old = 0;
        if length < 0 || size(file, &mut old) != ffi::SQLITE_OK || old < 0 {
            return ffi::SQLITE_IOERR_FSTAT;
        }
        if length <= old {
            return truncate_native(file, length);
        }
        let bound = (length as u64).next_multiple_of(4096) - ((old as u64) & !4095);
        admitted(bound, || truncate_native(file, length))
    }
}

unsafe extern "C" fn control(file: *mut sqlite3_file, op: c_int, arg: *mut c_void) -> c_int {
    // These optional hints can preallocate or round a later xTruncate
    // behind the shim's back. Also decline a system temp path or switching
    // to a different lock-proxy method table after xOpen on macOS.
    if matches!(
        op,
        ffi::SQLITE_FCNTL_SIZE_HINT
            | ffi::SQLITE_FCNTL_CHUNK_SIZE
            | ffi::SQLITE_FCNTL_TEMPFILENAME
            | ffi::SQLITE_FCNTL_SET_LOCKPROXYFILE
    ) {
        return ffi::SQLITE_NOTFOUND;
    }
    // SAFETY: pass all other file controls through unchanged.
    unsafe {
        match native(file).xFileControl {
            Some(f) => f(file, op, arg),
            None => ffi::SQLITE_NOTFOUND,
        }
    }
}

unsafe extern "C" fn shm_map(
    file: *mut sqlite3_file,
    index: c_int,
    bytes: c_int,
    extend: c_int,
    out: *mut *mut c_void,
) -> c_int {
    // SAFETY: SQLite always supplies a writable output pointer. The native
    // Unix/Windows VFS may extend -shm internally without calling xWrite.
    unsafe {
        *out = ptr::null_mut();
        let Some(map) = native(file).xShmMap else {
            return ffi::SQLITE_IOERR_SHMMAP;
        };
        if index < 0 || bytes <= 0 {
            return ffi::SQLITE_IOERR_SHMSIZE;
        }
        if extend == 0 {
            return map(file, index, bytes, extend, out);
        }
        // A first mapping can extend every prior region too. Unix maps in
        // multiples of the system page (up to 64 KiB on supported hosts).
        let bound = ((index as u64 + 1) * bytes as u64).next_multiple_of(65536);
        admitted(bound, || map(file, index, bytes, extend, out))
    }
}

#[cfg(test)]
mod tests {
    use super::write_bound;

    #[test]
    fn bound_includes_holes_and_touched_pages_and_rejects_bad_offsets() {
        assert_eq!(write_bound(32768, 4095, 2), Some(8192));
        assert_eq!(write_bound(512, 8192, 1), Some(12288));
        assert_eq!(write_bound(4096, 4096, 4096), Some(4096));
        assert_eq!(write_bound(-1, 0, 1), None);
        assert_eq!(write_bound(0, -1, 1), None);
        assert_eq!(write_bound(0, 0, 0), None);
        assert_eq!(write_bound(0, i64::MAX, 1), None);
    }
}
