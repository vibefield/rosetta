//! Purging session trees from one projection: every row the projection holds
//! for a session and its descendants is removed in one writer transaction, so
//! the projection reads as one that never held the tree. Only derived rows
//! go: the raw ledger keeps every byte the sources gave, and a rebuild reads
//! them again.
//!
//! The tree of a session is its root and everything reached from the root by
//! a child's parent or a member's root, so no surviving row ever names a
//! purged session. Each source cursor of the tree goes with it, and so does
//! every row such a source projected, whichever session it names: a session
//! outside the tree that held one is swept, marked for search and its usage
//! is folded again. Then:
//!
//! - usage buckets: the tree's are removed, and (only when a source of the
//!   tree had projected usage into another session) every bucket is folded
//!   again from the surviving facts;
//! - a project no surviving session names goes too;
//! - the library steps once when a publication went;
//! - a drift sample that pointed at a purged source keeps its counts and loses
//!   the pointer (drift is observation, not a source's contribution);
//! - every session removed or swept is marked for the search worker, which
//!   drops its documents, and is announced as swept to the observed effects,
//!   so a reader of it takes a fresh snapshot and the lists drop it.
//!
//! A purge runs on a live projection only: a cold build is never purged, it is
//! built from what its sources select.

use std::collections::BTreeSet;

use rusqlite::{OptionalExtension, Transaction, params};

use crate::hot::{Effects, MetaEffects, Mutation};
use crate::{Store, StoreError, StoreMode, elapsed_nanos, html_artifacts, lock_order};

/// What a purge removed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Purged {
    /// Every session of the purged trees, roots and descendants.
    pub sessions: BTreeSet<String>,
    /// Sessions outside the trees that lost rows a purged source had
    /// projected into them. They stay, with what their own sources gave.
    pub swept: BTreeSet<String>,
    /// Projects no surviving session names any more.
    pub projects: BTreeSet<String>,
    /// Source cursors removed.
    pub cursors: u64,
    /// Message rows removed.
    pub messages: u64,
    /// Publications removed from the artifact library.
    pub library_rows: u64,
    /// How long the writer transaction took, commit included.
    pub nanos: u64,
}

/// Every table a source projects rows into, keyed by session and by the
/// source that wrote them. `message` is swept last of these: `file_edit`
/// links to it.
const SOURCE_TABLES: &[&str] = &[
    "file_edit",
    "git_commit",
    "task",
    "plan",
    "session_usage",
    "session_usage_total",
    "workflow_journal",
    "workflow_run",
    "html_artifact",
];

/// The tables whose rows a usage bucket is folded from.
const USAGE_TABLES: &[&str] = &["message", "session_usage", "session_usage_total"];

/// A row of the tree, or one a source of the tree projected.
const OWNED: &str = "(session_id IN (SELECT id FROM temp.purge_session)
      OR src_cursor IN (SELECT id FROM temp.purge_cursor))";

/// A row that stays: [`OWNED`]'s complement, a row of no source included.
const KEPT: &str = "(session_id NOT IN (SELECT id FROM temp.purge_session)
      AND (src_cursor IS NULL OR src_cursor NOT IN (SELECT id FROM temp.purge_cursor)))";

impl Store {
    /// Remove the tree of each session in `session_ids` (its root and every
    /// descendant) from this projection, as [`Purged`] says, in one writer
    /// transaction. An id the projection does not hold is passed over, so a
    /// purge that is asked again removes nothing more.
    pub fn purge_sessions(&mut self, session_ids: &[String]) -> Result<Purged, StoreError> {
        self.purge_in_tx(session_ids)
            .map_err(self.lock_order("purge"))
    }

    fn purge_in_tx(&mut self, session_ids: &[String]) -> Result<Purged, StoreError> {
        if self.mode != StoreMode::Live {
            return Err(StoreError::BulkLoadState {
                message: "a purge runs on a live projection, never on a cold build".into(),
            });
        }
        let started = std::time::Instant::now();
        let mut fresh = self.effects.as_ref().map(Effects::scoped_like);
        let mut fresh_meta = self.meta_effects.is_some().then(MetaEffects::default);
        let (tx, _) =
            lock_order::writer_tx(&mut self.conn, self.shared_readers.as_deref(), "purge")?;
        let mut purged = Purged::default();
        let unlinked_drift = purge(&tx, session_ids, &mut purged)?;
        if purged.library_rows > 0 {
            html_artifacts::step_revision(&tx)?;
        }
        tx.commit()?;
        purged.nanos = elapsed_nanos(started);
        if purged.sessions.is_empty() {
            return Ok(purged);
        }
        self.committed(crate::CommitKind::Apply);
        if unlinked_drift {
            // The cache holds the sample it last stored; the stored one is
            // gone, so it is read again.
            self.drift = Default::default();
        }
        for session in purged.sessions.iter().chain(&purged.swept) {
            if let Some(fx) = fresh.as_mut() {
                fx.push(Mutation::SessionSwept {
                    session_id: session.clone(),
                });
                fx.touch_session(session);
            }
            if let Some(meta) = fresh_meta.as_mut() {
                meta.note_session(session);
            }
        }
        if let Some(meta) = fresh_meta.as_mut() {
            meta.usage.extend(purged.swept.iter().cloned());
        }
        for project in &purged.projects {
            if let Some(fx) = fresh.as_mut() {
                fx.touched_projects.insert(project.clone());
            }
            if let Some(meta) = fresh_meta.as_mut() {
                meta.note_project(project);
            }
        }
        if let (Some(pending), Some(committed)) = (self.effects.as_mut(), fresh) {
            pending.merge(committed);
        }
        if let (Some(pending), Some(committed)) = (self.meta_effects.as_mut(), fresh_meta) {
            pending.merge(committed);
        }
        Ok(purged)
    }
}

/// The purge's writes, in `tx`. Answers whether a drift sample lost its
/// pointer.
fn purge(
    tx: &Transaction,
    session_ids: &[String],
    purged: &mut Purged,
) -> Result<bool, StoreError> {
    tx.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS purge_session (id TEXT PRIMARY KEY) WITHOUT ROWID;
         CREATE TEMP TABLE IF NOT EXISTS purge_cursor (id INTEGER PRIMARY KEY);
         DELETE FROM temp.purge_session;
         DELETE FROM temp.purge_cursor;",
    )?;
    {
        let mut root = tx.prepare_cached("SELECT root_session_id FROM session WHERE id = ?1")?;
        // The closure of the root under "a child of" and "a member of", so no
        // row left behind names a purged session as its parent or its root.
        let mut tree = tx.prepare_cached(
            "WITH RECURSIVE tree(id) AS (
               SELECT id FROM session WHERE id = ?1
               UNION
               SELECT child.id FROM tree
                 CROSS JOIN session AS child INDEXED BY session_parent
                 ON child.parent_session_id = tree.id
               UNION
               SELECT member.id FROM tree
                 CROSS JOIN session AS member INDEXED BY session_root
                 ON member.root_session_id = tree.id
             )
             INSERT OR IGNORE INTO temp.purge_session (id) SELECT id FROM tree",
        )?;
        for id in session_ids {
            let found: Option<String> = root.query_row(params![id], |row| row.get(0)).optional()?;
            if let Some(root) = found {
                tree.execute(params![root])?;
            }
        }
    }
    purged.sessions = read_ids(tx, "SELECT id FROM temp.purge_session")?;
    if purged.sessions.is_empty() {
        return Ok(false);
    }
    purged.cursors = tx.execute(
        "INSERT INTO temp.purge_cursor (id)
         SELECT c.id FROM ingest_cursor c
         WHERE c.session_id IN (SELECT id FROM temp.purge_session)",
        [],
    )? as u64;

    // Sessions outside the trees that a purged source wrote rows into.
    let mut usage_swept = false;
    for table in USAGE_TABLES.iter().chain(SOURCE_TABLES) {
        let found = read_ids(
            tx,
            &format!(
                "SELECT DISTINCT session_id FROM {table}
                 WHERE src_cursor IN (SELECT id FROM temp.purge_cursor)
                   AND session_id NOT IN (SELECT id FROM temp.purge_session)"
            ),
        )?;
        usage_swept |= USAGE_TABLES.contains(table) && !found.is_empty();
        purged.swept.extend(found);
    }
    let projects = read_ids(
        tx,
        "SELECT DISTINCT project_id FROM session
         WHERE id IN (SELECT id FROM temp.purge_session) AND project_id IS NOT NULL",
    )?;

    // An edit that stays may link to a message that goes: unlink it, as a
    // generation swap does.
    tx.execute(
        &format!(
            "UPDATE file_edit SET message_id = NULL
             WHERE message_id IN (SELECT id FROM message WHERE {OWNED})
               AND {KEPT}"
        ),
        [],
    )?;
    for table in SOURCE_TABLES {
        let removed = tx.execute(&format!("DELETE FROM {table} WHERE {OWNED}"), [])? as u64;
        if *table == "html_artifact" {
            purged.library_rows = removed;
        }
    }
    purged.messages = tx.execute(&format!("DELETE FROM message WHERE {OWNED}"), [])? as u64;
    tx.execute(
        "DELETE FROM usage_bucket WHERE session_id IN (SELECT id FROM temp.purge_session)",
        [],
    )?;
    let unlinked_drift = tx.execute(
        "UPDATE drift_agg SET sample_cursor = NULL, sample_offset = NULL
         WHERE sample_cursor IN (SELECT id FROM temp.purge_cursor)",
        [],
    )? > 0;
    // A title a purged source chose for a session that stays is gone with
    // its source, as a generation swap leaves it.
    tx.execute(
        "UPDATE session
         SET title = NULL, title_rank = 0, title_at = NULL, title_src_cursor = NULL
         WHERE title_src_cursor IN (SELECT id FROM temp.purge_cursor)
           AND id NOT IN (SELECT id FROM temp.purge_session)",
        [],
    )?;
    tx.execute(
        "DELETE FROM ingest_cursor WHERE id IN (SELECT id FROM temp.purge_cursor)",
        [],
    )?;
    tx.execute(
        "DELETE FROM session WHERE id IN (SELECT id FROM temp.purge_session)",
        [],
    )?;
    {
        let mut orphan = tx.prepare_cached(
            "DELETE FROM project WHERE id = ?1
             AND NOT EXISTS (SELECT 1 FROM session WHERE project_id = ?1)",
        )?;
        for project in projects {
            if orphan.execute(params![project])? > 0 {
                purged.projects.insert(project);
            }
        }
    }
    if usage_swept {
        crate::bulk::refold_usage_buckets(tx)?;
    }
    mark_search(tx, purged.sessions.iter().chain(&purged.swept))?;
    tx.execute_batch("DELETE FROM temp.purge_session; DELETE FROM temp.purge_cursor;")?;
    Ok(unlinked_drift)
}

/// One search revision for the purge, every removed or swept session marked
/// at it: the worker drops what the projection no longer holds.
fn mark_search<'a>(
    tx: &Transaction,
    sessions: impl Iterator<Item = &'a String>,
) -> Result<(), StoreError> {
    let revision: i64 = tx.query_row(
        "UPDATE projection_state
         SET search_revision = search_revision + 1
         WHERE singleton = 1
         RETURNING search_revision",
        [],
        |row| row.get(0),
    )?;
    let mut mark = tx.prepare_cached(
        "INSERT INTO search_dirty (kind, key, revision)
         VALUES ('session', ?1, ?2)
         ON CONFLICT(kind, key) DO UPDATE SET revision = excluded.revision",
    )?;
    for session in sessions {
        mark.execute(params![session, revision])?;
    }
    Ok(())
}

fn read_ids(tx: &Transaction, sql: &str) -> Result<BTreeSet<String>, StoreError> {
    let mut statement = tx.prepare(sql)?;
    let ids = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    Ok(ids)
}
