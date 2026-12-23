//! A runtime's raw ledger as a daemon leaves it when it ends in the middle of
//! its work, made from one a whole start wrote.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use rosetta_capture::{Ledger, LedgerEntry, SegmentCodec, SourceDef, scan_ledger};
use serde_json::json;

/// The one runtime ledger under `ledgers`.
pub fn only_runtime(ledgers: &Path) -> PathBuf {
    let runtimes: Vec<PathBuf> = std::fs::read_dir(ledgers)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    assert_eq!(runtimes.len(), 1, "{runtimes:?}");
    runtimes.into_iter().next().unwrap()
}

/// Write the ledger at `dir` again, entry by entry, as `keep` answers each.
fn rewrite(dir: &Path, keep: impl FnMut(LedgerEntry) -> Option<LedgerEntry>) {
    let entries = scan_ledger(dir).unwrap().entries;
    let stamp = std::fs::read(dir.join("runtime.json")).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    let mut ledger = Ledger::open(dir).unwrap();
    std::fs::write(dir.join("runtime.json"), stamp).unwrap();
    for entry in entries.into_iter().filter_map(keep) {
        match entry {
            LedgerEntry::Meta {
                schema_version,
                payload,
            } => ledger.append_meta(schema_version, &payload),
            LedgerEntry::Raw {
                source,
                generation,
                start_offset,
                payload,
            } => ledger.append_raw(&source, generation, [(start_offset, payload)]),
            LedgerEntry::Document {
                source,
                generation,
                start_offset,
                document,
            } => ledger.append_document(&source, generation, start_offset, document),
            LedgerEntry::GenerationComplete {
                source,
                generation,
                normalizer_version,
                normalized_clean,
            } => ledger.complete_generation(
                &source,
                generation,
                normalizer_version,
                normalized_clean,
            ),
        }
        .unwrap();
    }
    ledger.flush().unwrap();
}

/// The daemon quit while it read `session`'s transcript for the first time:
/// the ledger holds its first record and no seal.
pub fn half_read(dir: &Path, session: &str) {
    rewrite(dir, |entry| match &entry {
        LedgerEntry::Raw {
            source,
            start_offset,
            ..
        }
        | LedgerEntry::Document {
            source,
            start_offset,
            ..
        } if source.native_session_id == session && *start_offset > 0 => None,
        LedgerEntry::GenerationComplete { source, .. } if source.native_session_id == session => {
            None
        }
        _ => Some(entry),
    });
    assert_eq!(raw_records(dir, session).len(), 1);
}

/// The version of the reader before this one sealed every source of `dir`.
pub fn sealed_by_the_reader_before(dir: &Path) {
    rewrite(dir, |mut entry| {
        if let LedgerEntry::GenerationComplete {
            normalizer_version, ..
        } = &mut entry
        {
            *normalizer_version -= 1;
        }
        Some(entry)
    });
}

/// The daemon was killed while it wrote what `transcript` had grown by, two
/// prompts: the ledger holds the first and only a piece of the second.
pub fn torn(dir: &Path, transcript: &Path) {
    let session = transcript.file_stem().unwrap().to_str().unwrap();
    let source = raw_records(dir, session).remove(0).0;
    let mut ledger = Ledger::open(dir).unwrap().with_codec(SegmentCodec::Plain);
    let mut file = OpenOptions::new().append(true).open(transcript).unwrap();
    for (uuid, text) in [
        ("11111111-1111-4111-8111-111111111111", "written whole"),
        ("22222222-2222-4222-8222-222222222222", "cut short"),
    ] {
        let line = json!({
            "type": "user",
            "sessionId": session,
            "uuid": uuid,
            "parentUuid": null,
            "isSidechain": false,
            "userType": "external",
            "timestamp": "2026-08-25T02:40:00.000Z",
            "cwd": "/private/tmp/rosetta-farm/tool-use/project",
            "gitBranch": "HEAD",
            "version": "2.1.241",
            "message": {"role": "user", "content": text},
        })
        .to_string();
        let offset = file.metadata().unwrap().len();
        writeln!(file, "{line}").unwrap();
        ledger.append_raw(&source, 1, [(offset, line)]).unwrap();
    }
    ledger.flush().unwrap();
    drop(ledger);
    let last = segments(dir).pop().unwrap();
    let segment = OpenOptions::new().write(true).open(last).unwrap();
    segment
        .set_len(segment.metadata().unwrap().len() - 1)
        .unwrap();
    assert_eq!(scan_ledger(dir).unwrap().torn_segments, 1);
}

/// The ledger's segment files, in the order they were written.
pub fn segments(dir: &Path) -> Vec<PathBuf> {
    let mut segments: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "rledger")
        })
        .collect();
    segments.sort();
    segments
}

/// Every raw record the ledger holds of `session`, with its source and
/// generation.
pub fn raw_records(dir: &Path, session: &str) -> Vec<(SourceDef, u64)> {
    scan_ledger(dir)
        .unwrap()
        .entries
        .into_iter()
        .filter_map(|entry| match entry {
            LedgerEntry::Raw {
                source, generation, ..
            } if source.native_session_id == session => Some((source, generation)),
            _ => None,
        })
        .collect()
}
