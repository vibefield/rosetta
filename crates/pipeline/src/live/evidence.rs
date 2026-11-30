//! What the stat poll compares a walked file against.

use rosetta_store::Store;

use crate::PipelineError;
use crate::checkpoint::PipeCheckpoint;

/// What the stat poll compares a walked file against, taken from its cursor's
/// committed checkpoint: the normalizer that wrote it and the byte length its
/// tail observed. A runner keeps these in RAM, because reading and decoding
/// every checkpoint on every poll re-parses tens of megabytes of adapter state
/// for a large root only to recover two numbers the daemon itself wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollEvidence {
    /// `None` when the source has no cursor row or its checkpoint is expired.
    pub(super) normalizer_version: Option<u32>,
    /// `None` before the first framed batch, and without a usable checkpoint.
    pub(super) observed_len: Option<u64>,
    /// The previous batch stopped before the end of the readable records.
    /// A lone unterminated suffix can safely wait for another change.
    pub(super) has_backlog: bool,
    pub(super) input_stamp: Option<[u8; 32]>,
}

impl PollEvidence {
    pub(super) fn stamp(text: Option<&str>) -> Option<[u8; 32]> {
        text.and_then(|text| blake3::Hash::from_hex(text).ok())
            .map(|hash| *hash.as_bytes())
    }

    /// The evidence of one cursor checkpoint as [`PipeCheckpoint::decode`]
    /// yields it; `None` is an absent or expired checkpoint.
    pub fn of(checkpoint: Option<&PipeCheckpoint>) -> Self {
        let tail = checkpoint.and_then(PipeCheckpoint::tail_checkpoint);
        Self {
            input_stamp: Self::stamp(
                checkpoint.and_then(|checkpoint| checkpoint.snapshot_stamp.as_deref()),
            ),
            normalizer_version: checkpoint.map(|checkpoint| checkpoint.normalizer_version),
            has_backlog: tail
                .as_ref()
                .is_some_and(|tail| tail.unread_len > tail.incomplete_suffix_len),
            observed_len: tail.map(|tail| tail.observed_len),
        }
    }

    /// Read one source's evidence from its committed cursor row.
    pub fn read(store: &Store, runtime_id: &str, path: &str) -> Result<Self, PipelineError> {
        let checkpoint = rosetta_store::queries::cursor_state(store.conn(), runtime_id, path)?
            .and_then(|cursor| PipeCheckpoint::decode(&cursor.checkpoint));
        Ok(Self::of(checkpoint.as_ref()))
    }

    /// Is a file of `size` bytes behind this evidence? An adapter semantic
    /// change counts too: quiet files must replay under a new normalizer, or
    /// an installed projection would keep the old interpretation until the
    /// source happened to grow or the rotating audit eventually reached it.
    pub(super) fn behind(&self, normalizer_version: u32, size: u64) -> bool {
        self.normalizer_version
            .is_some_and(|written| written != normalizer_version)
            || self.observed_len != Some(size)
    }
}
