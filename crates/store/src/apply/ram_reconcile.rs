//! Process-local staging and late-arrival reconciliation.
//!
//! Normalized operations are projection inputs, not a third durable data
//! representation. Replacement generations therefore wait here until they
//! activate, and usage/tool updates that precede their message wait here until
//! the opener arrives. SQLite receives only the resulting canonical rows. If
//! the process exits, the active projection remains intact and the raw ledger
//! is replayed to reconstruct this disposable state.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, params};

use rosetta_core::{EvidenceOrder, IngestOp, TimelineBody};

use crate::StoreError;

use super::{Batch, SourceMode};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ToolTarget {
    session_id: String,
    correlation_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct UsageTarget {
    session_id: String,
    response: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum RelationTarget {
    Tool(ToolTarget),
    Usage(UsageTarget),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PendingKey {
    target: RelationTarget,
    /// Tool patches retain every evidence position. Usage keeps one latest
    /// snapshot (`None`). Ordering by target then optional evidence also lets
    /// an opener seek to `None` and visit only its own pending fragments.
    evidence: Option<EvidenceOrder>,
}

impl PendingKey {
    fn target(&self) -> RelationTarget {
        self.target.clone()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SourceKey {
    cursor_id: i64,
    generation: u64,
}

#[derive(Debug, Clone)]
struct PendingEntry {
    op: IngestOp,
    source: Option<SourceKey>,
}

#[derive(Debug)]
struct StagedGeneration {
    generation: u64,
    ops: BTreeMap<u64, IngestOp>,
}

#[derive(Debug, Default)]
enum StagingChange {
    #[default]
    Unchanged,
    Extend {
        source: SourceKey,
        ops: Vec<(u64, IngestOp)>,
    },
    Clear(i64),
}

#[derive(Debug, Default)]
pub(crate) struct RamReconciliationBuffer {
    pending: BTreeMap<PendingKey, PendingEntry>,
    /// Source transitions invalidate only their own generations. This index
    /// changes with `pending` after the SQL commit; target lookups use the
    /// primary map's ordering and need no second copy of every orphan key.
    by_source: BTreeMap<SourceKey, BTreeSet<PendingKey>>,
    /// Each cursor has at most one unactivated replacement. Key by cursor so
    /// superseding a generation never visits unrelated sources.
    staged: BTreeMap<i64, StagedGeneration>,
}

#[derive(Debug, Default)]
pub(crate) struct RamReconciliationDelta {
    /// `None` means apply the caller's batch unchanged. `Some` is the complete
    /// operation list to project for this transaction (empty for Stage).
    projected_ops: Option<Vec<IngestOp>>,
    observed: BTreeMap<PendingKey, PendingEntry>,
    drained: BTreeSet<PendingKey>,
    invalidated: BTreeSet<PendingKey>,
    staging: StagingChange,
}

impl RamReconciliationDelta {
    /// Transfer only the transaction's projected ops. The committed staging
    /// buffer stays untouched until the checkpoint and SQL writes succeed.
    pub(crate) fn take_projected_batch(&mut self, batch: &Batch) -> Option<Batch> {
        self.projected_ops.take().map(|ops| Batch {
            ops,
            checkpoints: batch.checkpoints.clone(),
            source: batch.source.clone(),
        })
    }
}

#[derive(Debug, Default)]
pub(crate) struct RamReconciliationOutcome {
    remove: BTreeSet<PendingKey>,
    insert: BTreeMap<PendingKey, PendingEntry>,
}

impl RamReconciliationBuffer {
    fn staged_ops(&self, source: SourceKey) -> Option<&BTreeMap<u64, IngestOp>> {
        self.staged
            .get(&source.cursor_id)
            .filter(|staged| staged.generation == source.generation)
            .map(|staged| &staged.ops)
    }

    pub(crate) fn prepare(
        &self,
        conn: &Connection,
        batch: &Batch,
        direct_first_generation: bool,
        track_relations: bool,
    ) -> Result<RamReconciliationDelta, StoreError> {
        let progressive_direct = if direct_first_generation {
            if let Some(source) = batch.source.as_ref() {
                conn.prepare_cached(
                    "SELECT active_generation = 0 FROM ingest_cursor WHERE id = ?1",
                )?
                .query_row(params![source.cursor_id], |row| row.get::<_, bool>(0))?
            } else {
                false
            }
        } else {
            false
        };

        let mut projected_ops = None;
        let mut staging = StagingChange::Unchanged;
        match batch.source.as_ref().map(|source| source.mode) {
            None | Some(SourceMode::Append) => {}
            Some(_) if progressive_direct => {}
            Some(SourceMode::Stage) => {
                let source = batch.source.as_ref().expect("source mode came from source");
                let source_key = source_key(source.cursor_id, source.generation);
                let staged = self.staged_ops(source_key);
                let mut ops = Vec::new();
                for (sequence, op) in positioned_ops(source, &batch.ops)? {
                    if let Some(previous) = staged.and_then(|ops| ops.get(&sequence)) {
                        validate_staged_position(previous, source, sequence, op)?;
                    } else {
                        ops.push((sequence, op.clone()));
                    }
                }
                if !ops.is_empty() {
                    staging = StagingChange::Extend {
                        source: source_key,
                        ops,
                    };
                }
                // The checkpoint/generation watermark still commits, but no
                // normalized payload is projected before activation.
                projected_ops = Some(Vec::new());
            }
            Some(SourceMode::Activate | SourceMode::Abandon) => {
                let source = batch.source.as_ref().expect("source mode came from source");
                let source_key = source_key(source.cursor_id, source.generation);
                // Validate positions even for a one-batch generation. Without
                // an earlier stage, the caller already owns the ordered ops.
                let positions = positioned_ops(source, &batch.ops)?;
                if let Some(staged) = self.staged_ops(source_key) {
                    let mut complete = staged.clone();
                    for (sequence, op) in positions {
                        if let Some(previous) = complete.get(&sequence) {
                            validate_staged_position(previous, source, sequence, op)?;
                        } else {
                            complete.insert(sequence, op.clone());
                        }
                    }
                    projected_ops = Some(complete.into_values().collect());
                }
                staging = StagingChange::Clear(source.cursor_id);
            }
        }

        let source = batch
            .source
            .as_ref()
            .map(|source| source_key(source.cursor_id, source.generation));
        let relation_ops = match (
            track_relations,
            batch.source.as_ref().map(|source| source.mode),
        ) {
            (false, _) => &[][..],
            (true, Some(SourceMode::Abandon)) => &[][..],
            (true, Some(SourceMode::Stage)) if !progressive_direct => &[][..],
            (true, _) => projected_ops.as_deref().unwrap_or(&batch.ops),
        };

        let mut openers = BTreeSet::new();
        let mut observed = BTreeMap::new();
        for op in relation_ops {
            note_openers(&mut openers, op);
            let Some(key) = pending_key(op) else {
                continue;
            };
            let entry = PendingEntry {
                op: op.clone(),
                source,
            };
            if let Some(previous) = self.pending.get(&key) {
                validate_pending_identity(&key, &previous.op, op)?;
            }
            insert_observed(&mut observed, key, entry)?;
        }

        // Replacing one source invalidates unresolved fragments contributed by
        // its older generation. Resolved rows are healed by the affected-scope
        // ledger replay; no hidden inverse facts are retained here or in SQL.
        let mut invalidated = BTreeSet::new();
        if let Some(source) = batch.source.as_ref() {
            let stamp = source_key(source.cursor_id, source.generation);
            match source.mode {
                SourceMode::Activate => {
                    for keys in self
                        .by_source
                        .range(source_key(source.cursor_id, 0)..stamp)
                        .map(|(_, keys)| keys)
                    {
                        invalidated.extend(keys.iter().cloned());
                    }
                }
                SourceMode::Abandon => {
                    if let Some(keys) = self.by_source.get(&stamp) {
                        invalidated.extend(keys.iter().cloned());
                    }
                }
                SourceMode::Stage | SourceMode::Append => {}
            }
        }

        let may_drain = track_relations
            && match batch.source.as_ref().map(|source| source.mode) {
                Some(SourceMode::Abandon) => false,
                Some(SourceMode::Stage) => progressive_direct,
                _ => true,
            };
        let mut drained = BTreeSet::new();
        if may_drain {
            for target in &openers {
                let start = PendingKey {
                    target: target.clone(),
                    evidence: None,
                };
                for (key, _) in self.pending.range(start..) {
                    if &key.target != target {
                        break;
                    }
                    if !invalidated.contains(key) && !observed.contains_key(key) {
                        drained.insert(key.clone());
                    }
                }
            }
        }
        if !drained.is_empty() {
            let ops = projected_ops.get_or_insert_with(|| batch.ops.clone());
            // Preserve PendingKey/evidence order across all matching targets.
            ops.extend(drained.iter().map(|key| self.pending[key].op.clone()));
        }

        Ok(RamReconciliationDelta {
            projected_ops,
            observed,
            drained,
            invalidated,
            staging,
        })
    }

    pub(crate) fn resolve(
        &self,
        conn: &Connection,
        delta: &RamReconciliationDelta,
    ) -> Result<RamReconciliationOutcome, StoreError> {
        let mut outcome = RamReconciliationOutcome {
            remove: delta.invalidated.clone(),
            insert: BTreeMap::new(),
        };
        let targets = delta
            .observed
            .keys()
            .chain(&delta.drained)
            .map(PendingKey::target)
            .collect::<BTreeSet<_>>();
        if targets.is_empty() {
            return Ok(outcome);
        }
        let mut matched = BTreeSet::new();
        let mut tool_statement = conn.prepare_cached(
            "SELECT EXISTS(
               SELECT 1 FROM message
               WHERE session_id = ?1 AND tool_correlation_key = ?2 AND type = 'tool_use'
             )",
        )?;
        let mut usage_statement = conn.prepare_cached(
            "SELECT EXISTS(
               SELECT 1 FROM message WHERE session_id = ?1 AND timeline_id = ?2
             )",
        )?;
        for target in targets {
            let exists = match &target {
                RelationTarget::Tool(target) => tool_statement
                    .query_row(params![target.session_id, target.correlation_key], |row| {
                        row.get::<_, bool>(0)
                    })?,
                RelationTarget::Usage(target) => usage_statement
                    .query_row(params![target.session_id, target.response], |row| {
                        row.get::<_, bool>(0)
                    })?,
            };
            if exists {
                matched.insert(target);
            }
        }

        for (key, entry) in &delta.observed {
            if matched.contains(&key.target()) {
                outcome.remove.insert(key.clone());
            } else {
                insert_observed(&mut outcome.insert, key.clone(), entry.clone())?;
            }
        }
        for key in &delta.drained {
            if matched.contains(&key.target()) {
                outcome.remove.insert(key.clone());
            }
        }
        Ok(outcome)
    }

    pub(crate) fn commit(&mut self, outcome: RamReconciliationOutcome) {
        for key in outcome.remove {
            self.remove_pending(&key);
        }
        for (key, entry) in outcome.insert {
            // A newer usage snapshot (or exact tool retry) may now belong to
            // another source. Remove its old ownership before reindexing it.
            self.remove_pending(&key);
            if let Some(source) = entry.source {
                self.by_source
                    .entry(source)
                    .or_default()
                    .insert(key.clone());
            }
            self.pending.insert(key, entry);
        }
    }

    fn remove_pending(&mut self, key: &PendingKey) {
        let Some(entry) = self.pending.remove(key) else {
            return;
        };
        if let Some(source) = entry.source
            && let Some(keys) = self.by_source.get_mut(&source)
        {
            keys.remove(key);
            if keys.is_empty() {
                self.by_source.remove(&source);
            }
        }
    }

    pub(crate) fn commit_delta(&mut self, delta: RamReconciliationDelta) {
        match delta.staging {
            StagingChange::Unchanged => {}
            StagingChange::Clear(cursor_id) => {
                self.staged.remove(&cursor_id);
            }
            StagingChange::Extend { source, ops } => {
                let staged =
                    self.staged
                        .entry(source.cursor_id)
                        .or_insert_with(|| StagedGeneration {
                            generation: source.generation,
                            ops: BTreeMap::new(),
                        });
                if staged.generation != source.generation {
                    staged.generation = source.generation;
                    staged.ops.clear();
                }
                staged.ops.extend(ops);
            }
        }
    }
}

fn source_key(cursor_id: i64, generation: u64) -> SourceKey {
    SourceKey {
        cursor_id,
        generation,
    }
}

fn positioned_ops<'a>(
    source: &super::SourceWrite,
    ops: &'a [IngestOp],
) -> Result<Vec<(u64, &'a IngestOp)>, StoreError> {
    ops.iter()
        .enumerate()
        .map(|(index, op)| {
            let index = u64::try_from(index).map_err(|_| StoreError::SourceState {
                cursor_id: source.cursor_id,
                message: "source batch index exceeds u64".into(),
            })?;
            let sequence = source.first_sequence.checked_add(index).ok_or_else(|| {
                StoreError::SourceState {
                    cursor_id: source.cursor_id,
                    message: "source sequence overflowed while staging in RAM".into(),
                }
            })?;
            Ok((sequence, op))
        })
        .collect()
}

fn validate_staged_position(
    previous: &IngestOp,
    source: &super::SourceWrite,
    sequence: u64,
    op: &IngestOp,
) -> Result<(), StoreError> {
    if previous != op {
        return Err(StoreError::SourceConflict {
            cursor_id: source.cursor_id,
            generation: source.generation,
            sequence,
        });
    }
    Ok(())
}

fn note_openers(targets: &mut BTreeSet<RelationTarget>, op: &IngestOp) {
    let IngestOp::Message(row) = op else { return };
    targets.insert(RelationTarget::Usage(UsageTarget {
        session_id: row.session_id.clone(),
        response: row.timeline_id.clone(),
    }));
    if let TimelineBody::ToolUse { tool } = &row.body {
        targets.insert(RelationTarget::Tool(ToolTarget {
            session_id: row.session_id.clone(),
            correlation_key: tool.correlation.key.clone(),
        }));
    }
}

fn pending_key(op: &IngestOp) -> Option<PendingKey> {
    match op {
        IngestOp::ToolUpdate {
            session_id,
            correlation_key,
            evidence,
            ..
        } => Some(PendingKey {
            target: RelationTarget::Tool(ToolTarget {
                session_id: session_id.clone(),
                correlation_key: correlation_key.clone(),
            }),
            evidence: Some(evidence.clone()),
        }),
        IngestOp::Usage {
            session_id,
            response,
            ..
        } => Some(PendingKey {
            target: RelationTarget::Usage(UsageTarget {
                session_id: session_id.clone(),
                response: response.clone(),
            }),
            evidence: None,
        }),
        _ => None,
    }
}

fn validate_pending_identity(
    key: &PendingKey,
    previous: &IngestOp,
    current: &IngestOp,
) -> Result<(), StoreError> {
    if matches!(key.target, RelationTarget::Tool(_)) && previous != current {
        return Err(StoreError::ProjectionInvalid {
            message: format!("conflicting RAM tool updates share evidence order for {key:?}"),
        });
    }
    Ok(())
}

fn insert_observed(
    target: &mut BTreeMap<PendingKey, PendingEntry>,
    key: PendingKey,
    entry: PendingEntry,
) -> Result<(), StoreError> {
    if let Some(previous) = target.get(&key) {
        validate_pending_identity(&key, &previous.op, &entry.op)?;
    }
    // Usage intentionally keeps the last source-ordered snapshot. Tool
    // identity validation above permits only exact retry replacement.
    target.insert(key, entry);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SourceWrite;
    use rosetta_core::ProjectionAsset;

    fn batch(cursor_id: i64, generation: u64, mode: SourceMode, texts: &[&str]) -> Batch {
        Batch {
            source: Some(SourceWrite {
                cursor_id,
                generation,
                first_sequence: 0,
                session_id: "session".into(),
                mode,
            }),
            ops: texts
                .iter()
                .map(|text| IngestOp::ProjectionAsset {
                    asset: ProjectionAsset::text(*text),
                })
                .collect(),
            ..Batch::default()
        }
    }

    fn bytes(op: &IngestOp) -> &[u8] {
        let IngestOp::ProjectionAsset { asset } = op else {
            panic!("expected asset")
        };
        &asset.bytes
    }

    #[test]
    fn staging_and_projection_move_asset_buffers() {
        let conn = Connection::open_in_memory().unwrap();
        let mut ram = RamReconciliationBuffer::default();
        let stage = batch(7, 1, SourceMode::Stage, &["payload"]);
        let mut delta = ram.prepare(&conn, &stage, false, true).unwrap();
        assert!(delta.take_projected_batch(&stage).unwrap().ops.is_empty());
        let StagingChange::Extend { ops, .. } = &delta.staging else {
            panic!("expected stage")
        };
        let staged_bytes = bytes(&ops[0].1).as_ptr();
        ram.commit_delta(delta);
        assert_eq!(bytes(&ram.staged[&7].ops[&0]).as_ptr(), staged_bytes);

        let activate = batch(7, 1, SourceMode::Activate, &[]);
        let mut delta = ram.prepare(&conn, &activate, false, true).unwrap();
        let projected_bytes = bytes(&delta.projected_ops.as_ref().unwrap()[0]).as_ptr();
        let projected = delta.take_projected_batch(&activate).unwrap();
        assert_eq!(bytes(&projected.ops[0]).as_ptr(), projected_bytes);
        // A failed transaction drops its delta. The same stage must be retryable.
        drop(delta);
        let mut retry = ram.prepare(&conn, &activate, false, true).unwrap();
        assert_eq!(
            retry.take_projected_batch(&activate).unwrap().ops,
            stage.ops
        );
        ram.commit_delta(retry);
        assert!(ram.staged.is_empty());
    }

    #[test]
    fn supersession_and_abandon_only_change_the_committed_cursor() {
        let conn = Connection::open_in_memory().unwrap();
        let mut ram = RamReconciliationBuffer::default();
        for stage in [
            batch(7, 1, SourceMode::Stage, &["old", "old tail"]),
            batch(9, 1, SourceMode::Stage, &["other"]),
            batch(7, 2, SourceMode::Stage, &["new"]),
        ] {
            let delta = ram.prepare(&conn, &stage, false, true).unwrap();
            ram.commit_delta(delta);
        }
        assert!(ram.staged_ops(source_key(7, 1)).is_none());
        let abandon = batch(7, 2, SourceMode::Abandon, &[]);
        let mut delta = ram.prepare(&conn, &abandon, false, true).unwrap();
        let projected = delta.take_projected_batch(&abandon).unwrap();
        assert_eq!(projected.ops.len(), 1);
        assert_eq!(bytes(&projected.ops[0]), b"new");
        ram.commit_delta(delta);
        assert!(!ram.staged.contains_key(&7));
        assert_eq!(bytes(&ram.staged[&9].ops[&0]), b"other");
    }

    #[test]
    fn single_batch_activation_borrows_ops_and_checks_sequence_overflow() {
        let conn = Connection::open_in_memory().unwrap();
        let ram = RamReconciliationBuffer::default();
        let mut activate = batch(7, 1, SourceMode::Activate, &["first", "second"]);
        let mut delta = ram.prepare(&conn, &activate, false, true).unwrap();
        assert!(delta.take_projected_batch(&activate).is_none());
        activate.source.as_mut().unwrap().first_sequence = u64::MAX;
        assert!(matches!(
            ram.prepare(&conn, &activate, false, true),
            Err(StoreError::SourceState { cursor_id: 7, .. })
        ));
    }
}
