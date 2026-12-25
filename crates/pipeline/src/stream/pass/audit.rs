//! The rotating audit's full read of one source, ahead of its ordinary pass.

use rosetta_capture::{CommittedVerification, Tailer};
use rosetta_core::rows::RuntimeRow;
use rosetta_store::{Batch, CheckpointUpdate, Store, StoreError};

use super::super::{StreamReport, merge_stats};
use super::IngestPass;
use crate::checkpoint::PipeCheckpoint;
use crate::instrument::{Instrument, Metric};
use crate::meta::SessionFile;
use crate::{IngestOptions, PipelineError, UnreadableFile};

impl IngestPass {
    /// The rotating audit: one sequential read of the committed range against
    /// the checkpoint's content chain. Verified — the common case, a quiet
    /// file — costs no generation, no ledger append, and no projection write;
    /// a mismatch is real content change hiding under a quiet stat, and THAT
    /// escalates to the full replacement replay. A pre-chain checkpoint has
    /// its chain computed once and persisted, so the next audit verifies.
    ///
    /// A file that cannot be read is returned, never replayed: a read that
    /// failed says nothing about what is committed.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn audit(
        &mut self,
        runtime: &RuntimeRow,
        file: &SessionFile,
        tailer: &Tailer,
        opts: &IngestOptions,
        store: &mut Store,
        instrument: &Instrument,
        report: &mut StreamReport,
    ) -> Result<Option<UnreadableFile>, PipelineError> {
        if self.source_generation != self.active_generation {
            return Ok(None);
        }
        let Some(tail_checkpoint) = self.tail.as_mut() else {
            return Ok(None);
        };
        let verified = if let Some(source) = &file.input {
            if self.input.is_none() {
                self.input = match source.open(&self.input_root, || opts.check_cancelled().is_err())
                {
                    Ok(input) => input,
                    Err(error) if error.incomplete_input() => return Ok(None),
                    Err(_) if opts.check_cancelled().is_err() => {
                        return Err(PipelineError::Cancelled);
                    }
                    Err(error) => {
                        let file = UnreadableFile::of(&file.relative_path, &error);
                        return Ok(Some(file.ok_or(error)?));
                    }
                };
            }
            if let Some(input) = &mut self.input {
                input.cancel = opts.cancel.clone();
            }
            match &mut self.input {
                Some(input) => tailer.verify_input(input, tail_checkpoint),
                None => Ok(CommittedVerification::Missing),
            }
        } else {
            tailer.verify_committed(&self.path, tail_checkpoint)
        };
        let verification = match verified {
            Ok(verification) => verification,
            Err(error) => {
                let file = UnreadableFile::of(&file.relative_path, &error);
                return Ok(Some(file.ok_or(error)?));
            }
        };
        match verification {
            CommittedVerification::Verified => {
                instrument.add(Metric::BytesRead, tail_checkpoint.committed_offset);
            }
            CommittedVerification::Mismatch => {
                instrument.add(Metric::BytesRead, tail_checkpoint.committed_offset);
                self.force_replay = true;
            }
            CommittedVerification::Established(chain) => {
                instrument.add(Metric::BytesRead, tail_checkpoint.committed_offset);
                tail_checkpoint.committed_chain = Some(chain);
                if let Some(mut previous) = PipeCheckpoint::decode(&self.prev_blob) {
                    previous.tail = Some(tail_checkpoint.encode_hex());
                    let next_blob = previous.encode();
                    let applied = instrument.apply(
                        store,
                        &Batch {
                            ops: vec![],
                            checkpoints: vec![CheckpointUpdate {
                                runtime_id: runtime.id.clone(),
                                stream: file.stream_id.clone(),
                                path: file.relative_path.clone(),
                                session_id: file.projected_session_id(),
                                expected: Some(self.prev_blob.clone()),
                                next: next_blob.clone(),
                                updated_at: Some(file.modified_ms),
                            }],
                            source: None,
                        },
                    );
                    match applied {
                        Ok(stats) => {
                            merge_stats(&mut report.stats, &stats);
                            report.batches += 1;
                            self.prev_blob = next_blob;
                        }
                        Err(StoreError::CheckpointConflict { .. }) => report.conflicts += 1,
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            // The ordinary read below reclassifies these and recovers.
            CommittedVerification::Missing
            | CommittedVerification::IdentityChanged
            | CommittedVerification::Truncated => {}
        }
        Ok(None)
    }
}
