//! Files their writer keeps open.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rosetta_adapter_support::AgentAdapter;
use rosetta_capture::discovery::modified_ms;
use rosetta_capture::settled_ms;

use super::LiveRunner;
use super::hints::physical_snapshot_path;
use crate::meta::SessionFile;

/// How long after its last write a source is still looked at.
const LOOKED_AT_MS: i64 = 24 * 60 * 60 * 1000;
/// The most sources one look stats.
const LOOKED_AT: usize = 256;

impl LiveRunner<'_> {
    /// Nominate what moved without a hint. macOS names a written file to a
    /// watcher only once its writer closes it, and an agent can hold its
    /// transcript (Codex) or its conversation's database (Antigravity) open
    /// for as long as it runs. So every second tick stats the sources that
    /// moved within the last day, at most the [`LOOKED_AT`] that moved last.
    /// Any other is the poll's to find, and is looked at again from then on.
    pub(super) fn look(&mut self, changed: &mut BTreeSet<String>) {
        if self.last_look.elapsed() < self.live.tick * 2 {
            return;
        }
        self.last_look = Instant::now();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as i64);
        for file in moved_last(&self.files, now - LOOKED_AT_MS) {
            if stat(self.adapter, &self.root, file)
                .is_some_and(|now| now != (file.size, file.modified_ms))
            {
                changed.insert(file.relative_path.clone());
            }
        }
    }
}

/// The sources that moved at or after `since`, at most the [`LOOKED_AT`] that
/// moved last, in no order.
fn moved_last(files: &[SessionFile], since: i64) -> Vec<&SessionFile> {
    let mut moved: Vec<_> = files
        .iter()
        .filter(|file| file.modified_ms >= since)
        .collect();
    if moved.len() > LOOKED_AT {
        moved.select_nth_unstable_by_key(LOOKED_AT, |file| Reverse(file.modified_ms));
        moved.truncate(LOOKED_AT);
    }
    moved
}

/// One source's size and modification time on disk. A database that is one
/// session's own is its file and its write-ahead log together, and moves once
/// more when its last write has settled ([`settled_ms`]); a database or
/// document several sessions share says nothing about which of them moved,
/// and has none.
pub(super) fn stat(
    adapter: &dyn AgentAdapter,
    root: &Path,
    file: &SessionFile,
) -> Option<(u64, i64)> {
    let on_disk = |path: &str| {
        let metadata = std::fs::metadata(root.join(path)).ok()?;
        Some((metadata.len(), modified_ms(&metadata)))
    };
    let Some(database) = physical_snapshot_path(file) else {
        return on_disk(&file.relative_path);
    };
    adapter.database_owner(&file.stream_id, database)?;
    let (size, modified) = on_disk(database)?;
    let (log, written) = on_disk(&format!("{database}-wal")).unwrap_or_default();
    Some((size + log, settled_ms(modified.max(written))))
}

#[cfg(test)]
mod tests {
    use rosetta_adapter_support::{FileDiscipline, FileFormat, StreamDriver};

    use super::*;

    fn file(modified_ms: i64) -> SessionFile {
        SessionFile {
            input: None,
            ledger_only: false,
            relative_path: format!("{modified_ms}.jsonl"),
            stream_id: "transcript".into(),
            file_format: FileFormat::Jsonl,
            discipline: FileDiscipline::AppendOnly,
            driver: StreamDriver::JsonLines,
            session_id: "session".into(),
            native_session_id: "native".into(),
            size: 0,
            modified_ms,
            agent_version: None,
            source_missing: false,
            tree_parent: None,
            cut_len: None,
            cut_modified_ms: None,
        }
    }

    #[test]
    fn a_look_takes_the_sources_that_moved_last() {
        let files: Vec<_> = (0..1000).map(|n| file(n * 7 % 1000)).collect();
        let looked_at = |since| {
            let mut at: Vec<_> = moved_last(&files, since)
                .iter()
                .map(|file| file.modified_ms)
                .collect();
            at.sort();
            at
        };
        assert_eq!(looked_at(990), (990..1000).collect::<Vec<_>>());
        assert_eq!(looked_at(0), (744..1000).collect::<Vec<_>>());
    }
}
