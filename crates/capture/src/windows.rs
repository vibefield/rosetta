//! Windows file information. Obtain the ID from the same handle as the bytes
//! so a pathname replacement cannot supply a different object's identity.
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_STANDARD_INFO, FileIdInfo, FileStandardInfo,
    GetFileInformationByHandleEx,
};

/// A file number is unique only on its volume. Keep the full 128 bits on ReFS.
pub type FileId = (u64, [u8; 16]);

pub fn file_id(file: &File) -> io::Result<FileId> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the handle outlives the call and the output is the exact
    // writable structure and size required by FileIdInfo.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            std::ptr::from_mut(&mut info).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if info.FileId.Identifier == [0; 16] {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "volume lacks a stable file ID",
        ));
    }
    Ok((info.VolumeSerialNumber, info.FileId.Identifier))
}

/// Whether what `path` named was deleted: it names nothing, or its deletion
/// waits for the last handle on it to close. The kernel says the second apart
/// from a refusal of ours; Win32 calls both "access denied".
pub(crate) fn is_deleted(path: &Path) -> bool {
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetLastNtStatus() -> i32;
    }
    const STATUS_DELETE_PENDING: i32 = 0xC000_0056_u32 as i32;
    match OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(_) => false,
        Err(error) => {
            // SAFETY: reads this thread's own last status, nothing else.
            error.kind() == io::ErrorKind::NotFound
                || unsafe { RtlGetLastNtStatus() } == STATUS_DELETE_PENDING
        }
    }
}

/// Physical allocation and, only if the file has multiple names, its ID.
/// Open for attributes alone, never following a leaf reparse point.
pub fn allocation(path: &Path) -> io::Result<(u64, Option<FileId>)> {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Ok((0, None));
    }
    let mut info = FILE_STANDARD_INFO::default();
    // SAFETY: the handle outlives the call and the output is the exact
    // writable structure and size required by FileStandardInfo.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStandardInfo,
            std::ptr::from_mut(&mut info).cast(),
            std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let size = u64::try_from(info.AllocationSize)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "negative allocation"))?;
    let id = (info.NumberOfLinks > 1)
        .then(|| file_id(&file))
        .transpose()?;
    Ok((size, id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_share_a_native_identity_and_replacement_gets_a_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let name = dir.path().join("first");
        let alias = dir.path().join("second");
        let replacement = dir.path().join("new");
        let bytes = vec![42_u8; 64 * 1024];
        std::fs::write(&name, &bytes).unwrap();
        let first = File::open(&name).unwrap();
        let id = file_id(&first).unwrap();
        assert_eq!(allocation(&name).unwrap().1, None);
        std::fs::hard_link(&name, &alias).unwrap();
        let (allocated, linked) = allocation(&alias).unwrap();
        assert!(allocated > 0);
        assert_eq!(linked, Some(id));
        assert_eq!(allocation(&name).unwrap(), (allocated, Some(id)));

        drop(first);
        std::fs::write(&replacement, &bytes).unwrap();
        std::fs::rename(&replacement, &name).unwrap();
        assert_ne!(file_id(&File::open(&name).unwrap()).unwrap(), id);
        assert_eq!(file_id(&File::open(&alias).unwrap()).unwrap(), id);
    }

    /// Mark `path` deleted the way that keeps its name until every handle on
    /// it closes, and hand back the one that holds it.
    fn deletion_waits(path: &Path) -> File {
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
        };
        let open = |access| {
            OpenOptions::new()
                .access_mode(access)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)
                .unwrap()
        };
        let (held, marks) = (open(FILE_READ_ATTRIBUTES), open(DELETE));
        let gone = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: the handle outlives the call, and the input is the exact
        // structure and size FileDispositionInfo reads.
        let marked = unsafe {
            SetFileInformationByHandle(
                marks.as_raw_handle(),
                FileDispositionInfo,
                std::ptr::from_ref(&gone).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
        assert_ne!(marked, 0, "{}", io::Error::last_os_error());
        held
    }

    #[test]
    fn a_folder_or_file_whose_deletion_waits_is_gone_to_every_read() {
        let dir = tempfile::tempdir().unwrap();
        let (root, inner, file) = (
            dir.path().join("root"),
            dir.path().join("root/inner"),
            dir.path().join("root/s.jsonl"),
        );
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(&file, b"one\n").unwrap();
        let held = (deletion_waits(&inner), deletion_waits(&file));
        for path in [&inner, &file] {
            let error = std::fs::read(path).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{path:?}");
            assert!(is_deleted(path));
        }
        // The parent still lists both names: the walk passes the folder by, and
        // the file it lists reads as gone.
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
        assert_eq!(crate::walk(&root, 10).unwrap().files.len(), 1);
        assert_eq!(crate::first_record(&file, b'\n', 64, false).unwrap(), None);
        drop(held);
        let held = deletion_waits(&root);
        assert!(crate::walk(&root, 10).unwrap().files.is_empty());
        assert!(
            std::fs::metadata(&root).is_ok(),
            "the parent's list answers"
        );
        assert!(crate::is_absent(&root));
        crate::watch::NotifyEvents::watch(&root).unwrap();
        drop(held);
        assert!(is_deleted(&root), "a name that is gone is deleted");
        assert!(!is_deleted(dir.path()), "one that stands is not");
    }
}
