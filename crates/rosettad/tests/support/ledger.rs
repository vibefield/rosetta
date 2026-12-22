//! A runtime's raw ledger as another daemon left it, made from one a whole
//! start wrote.

use std::path::Path;

use rosetta_capture::{Ledger, LedgerEntry, scan_ledger};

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
