//! Cold-load finalization shared by private atomic rebuilds and the final gate
//! of a progressive public first run. Canonical ordinals, rollups, and read
//! indexes are materialized here; full-text search is a detached projection
//! with its own worker and readiness.

use std::time::Instant;

use rusqlite::{Connection, Transaction, params};

use rosetta_core::fold::HOUR_MS;

use crate::{
    BulkLoadStats, CommitKind, Store, StoreError, StoreMode, lock_order, schema, search_sync,
};

fn elapsed_nanos(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

impl Store {
    /// Canonicalize presentation ordinals, materialize every derived structure
    /// for a private cold rebuild, build deferred indexes, analyze the finished
    /// database, and validate it. Only after this succeeds is the store
    /// switched to ordinary live semantics.
    pub fn finish_bulk_load(&mut self) -> Result<BulkLoadStats, StoreError> {
        if self.mode != StoreMode::Bulk {
            return Err(StoreError::BulkLoadState {
                message: "store is not in cold rebuild mode".to_string(),
            });
        }
        if self.bulk_abandoned {
            return Err(StoreError::BulkLoadState {
                message: "cold rebuild contains an abandoned source generation".to_string(),
            });
        }
        if let Some(locks) = &self.shared_readers {
            locks.begin_finalize();
        }
        validate_complete(&self.conn, &self.retired_sources)?;
        let _ = self.flush_bulk_reconciliation()?;
        let mut stats = if self.shared_readers.is_some() {
            self.finalize_beside_readers()?
        } else {
            let tx = self.conn.transaction()?;
            let mut stats = finalize(&tx, self.bulk_ordinals_precomputed)?;
            search_sync::mark_canonical_ready(&tx)?;
            let started = Instant::now();
            tx.commit()?;
            stats.commit_nanos = elapsed_nanos(started);
            self.committed(CommitKind::Finalize);
            stats
        };
        enable_constraint_validation(&self.conn)?;
        let started = Instant::now();
        validate(&self.conn)?;
        stats.validate_nanos = elapsed_nanos(started);
        let started = Instant::now();
        restore_live_pragmas(&self.conn)?;
        stats.pragma_nanos = elapsed_nanos(started);
        stats.asset_sync_nanos = self.assets.finish_pending()?;
        self.mode = StoreMode::Live;
        self.bulk_abandoned = false;
        Ok(stats)
    }

    /// Finalization while readers are attached to the shared generation, in
    /// two transactions where a private rebuild uses one: tx A refolds
    /// under W1 like any writer transaction; tx B is DDL-first (W2) — the
    /// read indexes, ANALYZE, and canonical readiness — and never takes W1,
    /// because a reader parked at its prologue behind W1 still holds the
    /// schema read lock that DDL must wait out. Readers between the two see
    /// refolded rows without indexes; readiness lands only with tx B.
    fn finalize_beside_readers(&mut self) -> Result<BulkLoadStats, StoreError> {
        let locks = self.shared_readers.clone();
        let locks = locks.as_deref();
        let precomputed = self.bulk_ordinals_precomputed;
        let mut tx_a = || -> Result<BulkLoadStats, StoreError> {
            let (tx, _) = lock_order::writer_tx(&mut self.conn, locks, "finalize refold")?;
            let mut stats = refold(&tx, precomputed)?;
            let started = Instant::now();
            tx.commit()?;
            stats.commit_nanos = elapsed_nanos(started);
            Ok(stats)
        };
        let mut stats = tx_a().map_err(|error| error.in_writer_tx(locks, "finalize refold"))?;
        self.committed(CommitKind::Finalize);
        let mut tx_b = || -> Result<u64, StoreError> {
            let tx = lock_order::ddl_tx(&mut self.conn)?;
            build_indexes(&tx, &mut stats)?;
            search_sync::mark_canonical_ready(&tx)?;
            let started = Instant::now();
            tx.commit()?;
            Ok(elapsed_nanos(started))
        };
        let commit = tx_b().map_err(|error| error.in_writer_tx(locks, "finalize indexes"))?;
        self.committed(CommitKind::FinalizeIndexes);
        stats.commit_nanos = stats.commit_nanos.saturating_add(commit);
        Ok(stats)
    }
}

pub(crate) fn prepare(conn: &Connection) -> Result<(), StoreError> {
    // Rollback still works, but a private scratch database does not need a
    // durable WAL for each intermediate transaction. The ledger remains the
    // durable truth and a failed scratch file is never installed.
    conn.execute_batch(
        "PRAGMA journal_mode = MEMORY;
         PRAGMA synchronous = OFF;
         PRAGMA foreign_keys = OFF;
         PRAGMA ignore_check_constraints = ON;",
    )?;
    conn.execute_batch(schema::BULK_DROP_INDEXES)?;
    Ok(())
}

/// Re-enable row constraints before the final whole-projection audit. SQLite
/// `quick_check` then evaluates every CHECK against the finished rows, while
/// `foreign_key_check` below evaluates the complete relationship graph. A
/// violation keeps the scratch projection private and unpublishable.
pub(crate) fn enable_constraint_validation(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch("PRAGMA ignore_check_constraints = OFF;")?;
    Ok(())
}

/// Keep the progressive projection fully durable/readable while deferring
/// secondary indexes that are not needed by the resident list mirror or the
/// `(session_id, ordinal)` timeline identity. This retains WAL + NORMAL
/// durability and ordinary auto-checkpointing; only private rebuilds may use
/// MEMORY + OFF.
pub(crate) fn prepare_progressive(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(schema::BULK_DROP_INDEXES)?;
    Ok(())
}

/// Fold as much of the progressive WAL as possible into the canonical file.
/// A transient reader can prevent TRUNCATE from resetting the WAL; PASSIVE
/// still copies every unpinned frame. Callers keep canonical readiness false
/// while checkpointing so the detached search worker cannot itself pin the
/// pre-finalization WAL.
pub(crate) fn checkpoint_progressive(conn: &Connection) -> Result<(), StoreError> {
    let checkpoint = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    });
    let (busy, _, _): (i64, i64, i64) = checkpoint?;
    if busy != 0 {
        let _: (i64, i64, i64) = conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    }
    Ok(())
}

/// Finish the final checkpoint before canonical readiness becomes visible.
pub(crate) fn finish_progressive_pragmas(conn: &Connection) -> Result<(), StoreError> {
    checkpoint_progressive(conn)
}

/// Refuse to materialize/publish a scratch database while any source is still
/// between generations. Normalized staging is process-local, so the durable
/// cursor watermark is the publication gate.
pub(crate) fn validate_complete(
    conn: &Connection,
    retired: &std::collections::BTreeSet<i64>,
) -> Result<(), StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT id FROM ingest_cursor WHERE active_generation != highest_generation",
    )?;
    let mut incomplete = 0;
    for cursor in statement.query_map([], |row| row.get::<_, i64>(0))? {
        if !retired.contains(&cursor?) {
            incomplete += 1;
        }
    }
    if incomplete != 0 {
        return Err(StoreError::BulkLoadState {
            message: format!("cold rebuild has {incomplete} incomplete source generations"),
        });
    }
    Ok(())
}

/// Finalize in one transaction: [`refold`], then [`build_indexes`]. A
/// projection with readers attached runs the two halves as separate
/// transactions instead (`Store::finish_bulk_load`, lock discipline W2).
pub(crate) fn finalize(
    tx: &Transaction<'_>,
    ordinals_precomputed: bool,
) -> Result<BulkLoadStats, StoreError> {
    let mut stats = refold(tx, ordinals_precomputed)?;
    build_indexes(tx, &mut stats)?;
    Ok(stats)
}

/// The data half of finalization: canonical ordinals and usage rollups.
pub(crate) fn refold(
    tx: &Transaction<'_>,
    ordinals_precomputed: bool,
) -> Result<BulkLoadStats, StoreError> {
    let mut stats = BulkLoadStats::default();
    // Bulk activation assigns collision-free provisional ordinals. Rank every
    // session once after all sources have landed instead of running one
    // growing window/sort for each source activation.
    if !ordinals_precomputed {
        let started = Instant::now();
        stats.renumber_rows = crate::apply::renumber_all_sessions(tx)?;
        stats.renumber_nanos = elapsed_nanos(started);
    }

    // One set-based fold replaces per-message and per-session rescans. SUM's
    // NULL behavior preserves the model's never-reported != zero invariant.
    // The CASE implements Rust's div_euclid hour floor for pre-epoch values;
    // SQLite integer division otherwise truncates toward zero.
    let started = Instant::now();
    with_sort_budget(tx, FOLD_SORT_BUDGET_KIB, || refold_usage_buckets(tx))?;
    stats.bucket_nanos = elapsed_nanos(started);
    Ok(stats)
}

/// The schema half of finalization: the deferred read indexes, then
/// ANALYZE. Its first statement is DDL, so it may open a DDL transaction.
pub(crate) fn build_indexes(
    tx: &Transaction<'_>,
    stats: &mut BulkLoadStats,
) -> Result<(), StoreError> {
    let started = Instant::now();
    tx.execute_batch(schema::BULK_CREATE_INDEXES)?;
    tx.execute_batch("ANALYZE;")?;
    stats.index_nanos = elapsed_nanos(started);
    Ok(())
}

/// Memory for the cold fold's GROUP BY sort: every message row and usage
/// sample, grouped by bucket. SQLite sizes each sorter's in-memory runs by the
/// connection's cache budget; at the 2 MB default this sort spills dozens of
/// runs to temporary files and merges them back. Beyond this bound it still
/// spills, so the extra memory is capped.
const FOLD_SORT_BUDGET_KIB: i64 = 256 * 1024;

/// Run `work` with at least `budget_kib` of cache budget for its sorters, then
/// restore the connection's own setting, whatever the outcome.
fn with_sort_budget<T>(
    conn: &Connection,
    budget_kib: i64,
    work: impl FnOnce() -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    let previous: i64 = conn.query_row("PRAGMA cache_size", [], |row| row.get(0))?;
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    // Negative sizes are KiB, positive sizes pages.
    let previous_kib = if previous < 0 {
        previous.saturating_neg()
    } else {
        previous.saturating_mul(page_size) / 1024
    };
    if previous_kib >= budget_kib {
        return work();
    }
    conn.pragma_update(None, "cache_size", -budget_kib)?;
    let result = work();
    let restored = conn.pragma_update(None, "cache_size", previous);
    let value = result?;
    restored?;
    Ok(value)
}

/// Replace every `usage_bucket` row from the stored usage facts in one
/// set-based pass, pricing each record by the connection's price book, and
/// stamp the pricing version (book plus calculator). SUM's NULL behavior
/// preserves the model's never-reported != zero invariant. Cold finalization
/// and a new price book both come through here; neither replays the ledger.
pub(crate) fn refold_usage_buckets(tx: &Connection) -> Result<(), StoreError> {
    tx.execute("DELETE FROM usage_bucket", [])?;
    tx.execute(&crate::usage_sql::FOLD_ALL, params![HOUR_MS])?;
    crate::usage_totals::reconcile_all(tx)?;
    tx.execute(
        &format!(
            "UPDATE projection_state SET pricing_version = {}() WHERE singleton = 1",
            crate::usage_sql::VERSION_FN
        ),
        [],
    )?;
    Ok(())
}

pub(crate) fn validate(conn: &Connection) -> Result<(), StoreError> {
    let quick: String = conn.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if quick != "ok" {
        return Err(StoreError::ProjectionInvalid {
            message: format!("SQLite quick_check returned {quick}"),
        });
    }

    let mut statement = conn.prepare("PRAGMA foreign_key_check")?;
    if statement.query([])?.next()?.is_some() {
        return Err(StoreError::ProjectionInvalid {
            message: "foreign_key_check reported a violation".to_string(),
        });
    }
    Ok(())
}

pub(crate) fn restore_live_pragmas(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA ignore_check_constraints = OFF;
         PRAGMA foreign_keys = ON;",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    fn cache_size(conn: &Connection) -> i64 {
        conn.query_row("PRAGMA cache_size", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn sort_budget_applies_during_the_work_and_restores_the_setting() {
        let conn = Connection::open_in_memory().unwrap();
        for setting in [-2000, 100] {
            conn.pragma_update(None, "cache_size", setting).unwrap();
            let during = super::with_sort_budget(&conn, 8192, || Ok(cache_size(&conn))).unwrap();
            assert_eq!(during, -8192);
            assert_eq!(cache_size(&conn), setting);
        }

        conn.pragma_update(None, "cache_size", -2000).unwrap();
        let failed = super::with_sort_budget(&conn, 8192, || -> Result<(), crate::StoreError> {
            Err(crate::StoreError::BulkLoadState {
                message: "work failed".into(),
            })
        });
        assert!(failed.is_err());
        assert_eq!(cache_size(&conn), -2000);
    }

    #[test]
    fn sort_budget_never_lowers_a_larger_setting() {
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "cache_size", -16384).unwrap();
        let during = super::with_sort_budget(&conn, 8192, || Ok(cache_size(&conn))).unwrap();
        assert_eq!(during, -16384);
        assert_eq!(cache_size(&conn), -16384);
    }
}
