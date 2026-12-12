//! Refresh unchanged members of one stable database copy together. A member
//! keeps only its CAS and progress counters here, never its serialized rows.

use rosetta_store::{Batch, CheckpointUpdate, Store, StoreError};

use crate::instrument::{Instrument, Metric};
use crate::stream::{StreamReport, merge_stats};
use crate::{IngestOptions, PipelineError, SessionFile};

const MAX_UPDATES: usize = 128;

struct Member<'a> {
    file: &'a SessionFile,
    clean: bool,
    /// Replay has a content revision but no physical stamp. Credit its
    /// records and bytes just once, when the first matching stamp commits.
    replay: Option<(u64, u64)>,
}

pub(super) struct StampBatch<'a, 'm> {
    batch: Batch,
    members: Vec<Member<'a>>,
    mark: &'m mut dyn FnMut(&SessionFile, bool),
}

impl<'a, 'm> StampBatch<'a, 'm> {
    pub(super) fn new(mark: &'m mut dyn FnMut(&SessionFile, bool)) -> Self {
        Self {
            batch: Batch::default(),
            members: Vec::new(),
            mark,
        }
    }

    pub(super) fn finish(&mut self, file: &SessionFile, clean: bool) {
        (self.mark)(file, clean);
    }

    pub(super) fn push(
        &mut self,
        update: CheckpointUpdate,
        file: &'a SessionFile,
        clean: bool,
        replay: Option<(u64, u64)>,
    ) {
        self.batch.checkpoints.push(update);
        self.members.push(Member {
            file,
            clean,
            replay,
        });
    }

    pub(super) fn full(&self) -> bool {
        self.members.len() >= MAX_UPDATES
    }

    pub(super) fn flush(
        &mut self,
        store: &mut Store,
        opts: &IngestOptions,
        instrument: &Instrument,
        report: &mut StreamReport,
    ) -> Result<(), PipelineError> {
        if self.members.is_empty() {
            return Ok(());
        }
        opts.check_cancelled()?;
        let mut commit = |batch: &Batch, members: &[Member<'_>]| -> Result<bool, PipelineError> {
            let stats = match instrument.apply(store, batch) {
                Ok(stats) => stats,
                // Store::apply rolled back every CAS. Retry separately so a
                // stale cursor cannot hold back its unaffected neighbors.
                Err(StoreError::CheckpointConflict { .. }) if members.len() > 1 => {
                    return Ok(false);
                }
                Err(StoreError::CheckpointConflict { .. }) => {
                    report.conflicts += 1;
                    instrument.add(Metric::CheckpointConflicts, 1);
                    (self.mark)(members[0].file, false);
                    return Ok(true);
                }
                Err(error) => return Err(error.into()),
            };
            merge_stats(&mut report.stats, &stats);
            report.batches += 1;
            instrument.add(Metric::BatchesApplied, 1);
            for member in members {
                if let Some((records, bytes)) = member.replay {
                    report.records += records;
                    report.payload_bytes += bytes;
                    instrument.add(Metric::RecordsFramed, records);
                    instrument.add(Metric::PayloadBytes, bytes);
                    if let Some(progress) = &opts.progress {
                        progress.source_bytes(member.file, bytes);
                    }
                }
                (self.mark)(member.file, member.clean);
            }
            Ok(true)
        };
        if !commit(&self.batch, &self.members)? {
            let mut single = Batch::default();
            for (update, member) in self.batch.checkpoints.drain(..).zip(&self.members) {
                opts.check_cancelled()?;
                single.checkpoints.push(update);
                commit(&single, std::slice::from_ref(member))?;
                single.checkpoints.clear();
            }
        }
        self.batch.checkpoints.clear();
        self.members.clear();
        Ok(())
    }
}
