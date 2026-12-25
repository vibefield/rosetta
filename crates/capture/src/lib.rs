//! rosetta-capture — the source IO layer (docs/ingest-engine.html).
//!
//! Agent-agnostic source IO lives here: append-delimited [`tailer`] reads,
//! data-root [`discovery`], bounded meta reads, consistent SQLite snapshots,
//! filesystem notification hints, and the append-only raw ledger.
//!
//! @atlas layer capture-io · domain capture

pub mod discovery;
pub mod document;
pub mod input;
pub mod ledger;
mod recompress;
mod scratch;
pub mod segment;
pub mod segment_index;
pub mod sqlite;
pub mod tailer;
pub mod watch;
#[cfg(windows)]
pub mod windows;

pub use discovery::{
    FirstRecord, HeadTail, RecordScan, ScannedFile, WalkReport, first_record, head_tail,
    scan_records, walk, walk_classified, walk_filtered, walk_pruned,
};
pub use document::{DocumentOutcome, DocumentSnapshot, snapshot as snapshot_document};
pub use ledger::{
    CapturedDocument, DocumentCaptureStatus, EntryDigest, EntryTally, Ledger, LedgerEntry,
    LedgerScan, LedgerVerify, LedgerVisit, LedgerWriteStats, MAX_RAW_RECORD_BYTES, MediaClaim,
    PrebuiltFrames, SegmentVerify, SourceDef, scan as scan_ledger, verify as verify_ledger,
    visit as visit_ledger, visit_segments as visit_ledger_segments,
};
pub use recompress::{RecompressOutcome, recompress_segment, recompress_segment_controlled};
pub use scratch::configure_scratch_root;
pub use segment::{FrameCompressor, SMALLEST_COMPRESSED_BATCH, SegmentCodec, sniff_segment};
pub use segment_index::{
    IndexedSource, SegmentFilter, SegmentIndexLine, candidate_segments, rebuild_segment_index,
    segment_filter, segment_filter_through,
};
pub use sqlite::{
    Bounds, DbReader, DbSnapshot, DbStamp, InPlaceOutcome, ReadStats, ReadTxn, SnapshotOutcome,
    SqliteFileStatus, db_stamp, is_db_sidecar, open_in_place, open_in_place_bounded, settled_ms,
    snapshot as snapshot_db, sqlite_file_status,
};
#[cfg(feature = "statement-audit")]
pub use sqlite::{StatementAudit, audit_statement};
pub use tailer::{
    CommittedVerification, RawRecord, TailBatch, TailCheckpoint, TailConfig, TailItem, TailRead,
    Tailer, Transition,
};
pub use watch::{NotifyEvents, ScriptedEvents, SourceEvent, SourceEvents, SourceWake};

#[derive(Debug)]
pub enum CaptureError {
    InvalidConfig(String),
    InvalidCheckpoint(String),
    LimitExceeded(String),
    Io {
        operation: &'static str,
        path: String,
        source: std::io::Error,
    },
    /// This daemon's own temporary copy of a source (a decoded spool, a
    /// snapshot directory, the bytes reserved for one) failed, never the
    /// agent's file. `path` is the source the copy was for.
    Scratch {
        operation: &'static str,
        path: String,
        source: std::io::Error,
    },
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidConfig(message) => write!(formatter, "invalid capture config: {message}"),
            Self::InvalidCheckpoint(message) => {
                write!(formatter, "invalid tail checkpoint: {message}")
            }
            Self::LimitExceeded(message) => write!(formatter, "capture limit exceeded: {message}"),
            Self::Io {
                operation,
                path,
                source,
            }
            | Self::Scratch {
                operation,
                path,
                source,
            } => write!(
                formatter,
                "capture IO failed while {operation} {path}: {source}"
            ),
        }
    }
}

impl std::error::Error for CaptureError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } | Self::Scratch { source, .. } => Some(source),
            _ => None,
        }
    }
}

pub(crate) fn io_error(
    operation: &'static str,
    path: &std::path::Path,
    source: std::io::Error,
) -> CaptureError {
    CaptureError::Io {
        operation,
        path: path.to_string_lossy().into_owned(),
        source,
    }
}

/// [`io_error`] for a failure of this daemon's own temporary copy.
pub(crate) fn scratch_error(
    operation: &'static str,
    path: &std::path::Path,
    source: std::io::Error,
) -> CaptureError {
    CaptureError::Scratch {
        operation,
        path: path.to_string_lossy().into_owned(),
        source,
    }
}

/// Codes that name a fault of the file being read and have no
/// [`std::io::ErrorKind`] of their own. Unix: `EIO`, and Linux's `EBADMSG`
/// and `EUCLEAN`, which a filesystem answers when a checksum or its own
/// record of the file is bad.
#[cfg(any(target_os = "linux", target_os = "android"))]
const FILE_FAULTS: &[i32] = &[5, 74, 117];
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const FILE_FAULTS: &[i32] = &[5];
/// Windows: a bad checksum, a read fault, a sharing or a lock violation (the
/// writer holds the file), a device IO error, and a corrupt file.
#[cfg(windows)]
const FILE_FAULTS: &[i32] = &[23, 30, 32, 33, 1117, 1392];
#[cfg(not(any(unix, windows)))]
const FILE_FAULTS: &[i32] = &[];

impl CaptureError {
    /// A read of an agent's file failed for a reason that is that file's
    /// own: this process may not read it, its bytes or its handle are bad,
    /// its path is no file any more, or it was cut short under the read. Any
    /// other file may still read, so a pass counts this one and goes on.
    ///
    /// The list is closed on purpose. Everything outside it fails the pass:
    /// a limit of the process or the machine (open files, memory, storage),
    /// which would hit every file and says nothing about this one, a code
    /// nobody has judged yet, a refused configuration or checkpoint, and
    /// [`CaptureError::Scratch`], whatever its code. A caller asks this only
    /// of a read of the agent's files: a ledger failure carries the same
    /// [`CaptureError::Io`] and is never tolerated.
    pub fn unreadable_source(&self) -> bool {
        use std::io::ErrorKind;
        let Self::Io { source, .. } = self else {
            return false;
        };
        matches!(
            source.kind(),
            ErrorKind::PermissionDenied
                | ErrorKind::StaleNetworkFileHandle
                | ErrorKind::IsADirectory
                | ErrorKind::NotADirectory
                | ErrorKind::UnexpectedEof
        ) || source
            .raw_os_error()
            .is_some_and(|code| FILE_FAULTS.contains(&code))
    }

    /// The same failure, once the bytes read were this daemon's own copy.
    pub(crate) fn in_scratch(self) -> Self {
        match self {
            Self::Io {
                operation,
                path,
                source,
            } => Self::Scratch {
                operation,
                path,
                source,
            },
            other => other,
        }
    }

    /// A native source exists but cannot yet supply a complete decoded view.
    /// This is not EOF and must not activate an empty replacement.
    pub fn incomplete_input(&self) -> bool {
        matches!(self, Self::LimitExceeded(_))
            || matches!(self, Self::Io { source, .. } if matches!(source.kind(), std::io::ErrorKind::InvalidData | std::io::ErrorKind::UnexpectedEof))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Error, ErrorKind};
    use std::path::Path;

    use super::*;

    fn read_error(source: Error) -> CaptureError {
        io_error("reading", Path::new("/agent/s.jsonl"), source)
    }

    #[test]
    fn an_error_about_one_file_makes_that_file_unreadable() {
        for kind in [
            ErrorKind::PermissionDenied,
            ErrorKind::StaleNetworkFileHandle,
            ErrorKind::IsADirectory,
            ErrorKind::NotADirectory,
            ErrorKind::UnexpectedEof,
        ] {
            assert!(read_error(kind.into()).unreadable_source(), "{kind:?}");
        }
        #[cfg(unix)]
        for (name, code) in [("EPERM", 1), ("EIO", 5), ("EACCES", 13)] {
            let error = read_error(Error::from_raw_os_error(code));
            assert!(error.unreadable_source(), "{name}: {error}");
        }
        #[cfg(target_os = "linux")]
        for (name, code) in [("EBADMSG", 74), ("ESTALE", 116), ("EUCLEAN", 117)] {
            let error = read_error(Error::from_raw_os_error(code));
            assert!(error.unreadable_source(), "{name}: {error}");
        }
    }

    #[test]
    fn a_limit_of_the_process_or_the_machine_is_no_bad_file() {
        for kind in [
            ErrorKind::OutOfMemory,
            ErrorKind::StorageFull,
            ErrorKind::QuotaExceeded,
            ErrorKind::Interrupted,
            ErrorKind::WouldBlock,
            ErrorKind::InvalidData,
            ErrorKind::Other,
            // Every caller handles a missing file itself, before this.
            ErrorKind::NotFound,
        ] {
            assert!(!read_error(kind.into()).unreadable_source(), "{kind:?}");
        }
        #[cfg(unix)]
        for (name, code) in [
            ("ENOMEM", 12),
            ("ENFILE", 23),
            ("EMFILE", 24),
            ("ENOSPC", 28),
        ] {
            let error = read_error(Error::from_raw_os_error(code));
            assert!(!error.unreadable_source(), "{name}: {error}");
        }
    }

    #[test]
    fn a_refused_config_or_checkpoint_and_our_own_copy_are_no_bad_file() {
        for error in [
            CaptureError::InvalidConfig("c".into()),
            CaptureError::InvalidCheckpoint("c".into()),
            CaptureError::LimitExceeded("c".into()),
            scratch_error(
                "creating decoded spool",
                Path::new("/agent"),
                ErrorKind::PermissionDenied.into(),
            ),
            read_error(ErrorKind::PermissionDenied.into()).in_scratch(),
        ] {
            assert!(!error.unreadable_source(), "{error}");
            assert!(
                matches!(error, CaptureError::LimitExceeded(_)) || !error.incomplete_input(),
                "{error}"
            );
        }
    }
}
