//! What one changed path means to an admitted roster: the hint mapping the
//! live runner's ticks and the cold scheduler's mid-backfill drain share.

use std::collections::{HashMap, HashSet};

use rosetta_adapter_support::{AgentAdapter, StreamDriver};

use crate::meta::SessionFile;

/// One watcher hint mapped against an admitted roster — the single truth
/// table shared by the live runner's ticks and the cold scheduler's
/// mid-backfill drain, so the two lanes can never disagree about what a
/// path means.
#[derive(Debug, Default)]
pub struct HintMapping {
    /// Relative paths of admitted sources this hint nominates for streaming
    /// (the path itself, or a snapshot's virtual members).
    pub nominated: Vec<String>,
    /// Bounded meta must re-admit before streaming settles this: a claimed
    /// path no roster entry covers appeared, or a snapshot-backed physical
    /// source changed and its membership may have moved.
    pub needs_admission: bool,
}

/// Map one changed-path hint against the roster. Hints are nominations, not
/// facts: the tailer's checkpoint (or the snapshot revision) decides what
/// actually happened.
pub fn map_hint(
    adapter: &dyn AgentAdapter,
    files: &[SessionFile],
    relative_path: &str,
) -> HintMapping {
    // `-shm` is SQLite's shared-memory index, written by every reader — the
    // daemon's own snapshot open included — and says nothing about content.
    // Admitting it as a hint fed the watcher the daemon's own footsteps:
    // each snapshot pass touched `-shm`, which nominated the database again
    // and re-ran bounded meta, which opened the database again, forever —
    // starving every other cold source behind the live lane.
    if relative_path.ends_with("-shm") {
        return HintMapping {
            nominated: Vec::new(),
            needs_admission: false,
        };
    }
    let snapshot = snapshot_alias(adapter, relative_path);
    let hinted = snapshot.as_deref().unwrap_or(relative_path);
    let descendant_prefix = format!("{hinted}/");
    // An unbound transcript needs admission if any entry with its path is
    // nominated. Index just those paths, keeping nominations in roster order
    // even when a directory covers the entire roster.
    let mut unbound = HashSet::new();
    let mut nominated = Vec::new();
    for file in files {
        if file
            .input
            .as_ref()
            .is_some_and(|input| input.segments.is_empty())
        {
            unbound.insert(file.relative_path.as_str());
        }
        if file.relative_path == hinted
            // macOS FSEvents commonly reports only the containing directory.
            || file.relative_path.starts_with(&descendant_prefix)
            || file.input.as_ref().is_some_and(|input| input.claims(hinted))
            || physical_snapshot_path(file) == Some(hinted)
        {
            nominated.push(file.relative_path.clone());
        }
    }
    if !nominated.is_empty() {
        return HintMapping {
            needs_admission: snapshot.is_some()
                || (!unbound.is_empty()
                    && nominated.iter().any(|path| unbound.contains(path.as_str()))),
            nominated,
        };
    }
    HintMapping {
        nominated,
        needs_admission: hint_claimed(adapter, relative_path),
    }
}

/// Coalesced directory hints nominate many quiet transcripts. Stat those
/// nominations before reading metadata; explicit file and snapshot hints
/// remain unconditional. A stamp-preserving rewrite hidden in a directory
/// hint stays the rotating audit's responsibility, as with a dropped hint.
pub fn map_changed_hint(
    adapter: &dyn AgentAdapter,
    files: &[SessionFile],
    root: &std::path::Path,
    relative_path: &str,
) -> HintMapping {
    let mut mapping = map_hint(adapter, files, relative_path);
    if mapping.nominated.is_empty()
        || mapping.needs_admission
        || mapping.nominated.iter().any(|path| path == relative_path)
    {
        return mapping;
    }
    let by_path: HashMap<_, _> = files
        .iter()
        .map(|file| (file.relative_path.as_str(), file))
        .collect();
    mapping.nominated.retain(|path| {
        let Some(file) = by_path.get(path.as_str()) else {
            return true;
        };
        if file.driver != StreamDriver::JsonLines {
            return true;
        }
        let Ok(stat) = std::fs::metadata(root.join(path)) else {
            return true;
        };
        stat.len() != file.size
            || stat
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .is_none_or(|time| time.as_millis() as i64 != file.modified_ms)
    });
    mapping
}

/// Does any layout stream with a driver claim this path?
fn hint_claimed(adapter: &dyn AgentAdapter, relative_path: &str) -> bool {
    adapter
        .layout()
        .matching_stream(relative_path)
        .is_some_and(|stream| adapter.stream_driver(&stream.id).is_some())
}

/// Normalize a physical document/database hint to the source path whose
/// virtual membership and content must be reconciled. `-shm` never reaches
/// here — [`map_hint`] drops it before aliasing.
pub(super) fn snapshot_alias(adapter: &dyn AgentAdapter, relative_path: &str) -> Option<String> {
    let base = ["-wal", "-journal"]
        .iter()
        .find_map(|suffix| relative_path.strip_suffix(suffix))
        .unwrap_or(relative_path);
    let stream = adapter
        .layout()
        .matching_stream(relative_path)
        .or_else(|| adapter.layout().matching_stream(base))?;
    match adapter.stream_driver(&stream.id)? {
        StreamDriver::SqliteSnapshot => Some(base.to_string()),
        StreamDriver::DocumentSnapshot => Some(relative_path.to_string()),
        StreamDriver::JsonLines => None,
    }
}

/// The physical file a document or database member is read from; `None` for
/// a transcript.
pub(super) fn physical_snapshot_path(file: &SessionFile) -> Option<&str> {
    match file.driver {
        StreamDriver::DocumentSnapshot => {
            crate::document::virtual_document_path(&file.relative_path)
        }
        StreamDriver::SqliteSnapshot => crate::snapshot::virtual_db_path(&file.relative_path),
        StreamDriver::JsonLines => None,
    }
}
