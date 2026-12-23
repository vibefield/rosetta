//! Read closed projections without opening the migrating writer or a live
//! source. A non-empty journal is a recovery decision for the original owner.
//! A projection on another schema is no evidence: it is rebuilt from its
//! ledger after the move, so the ledger and the files are proven alone.
use rosetta_capture::LedgerEntry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

use super::Result;
use super::tree::Tree;
use crate::cold_stage::{ServeColdStage, staged_path};
use crate::stores::paths::StorePaths;
use crate::stores::rebuild::on_another_schema;
use crate::{ledger_runtimes, sidecar};

/// Every Rosetta writer holds BEGIN EXCLUSIVE on its separate .lock database.
/// A read transaction here competes with that writer without creating files.
/// Only the owner can exclude a new writer where no lock file exists yet.
pub(super) fn fence(db: &Path, tree: &Tree) -> Result<Option<Connection>> {
    let path = sidecar(db, ".lock");
    if !tree.present(&path) {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::ZERO)?;
    conn.execute_batch("BEGIN; SELECT count(*) FROM sqlite_schema;")
        .map_err(|_| "History is busy or the projection lock is damaged")?;
    Ok(Some(conn))
}

/// SQLite's URI path parser must never treat a filename as a query string.
/// immutable is safe only after excluding writers. It reads past a pending
/// journal, so what it answers beside one can be old or damaged.
fn immutable(db: &Path) -> Result<Connection> {
    let path = db.to_str().ok_or("invalid projection path")?;
    #[cfg(windows)]
    let path = format!(
        "/{}",
        path.strip_prefix(r"\\?\")
            .unwrap_or(path)
            .replace('\\', "/")
    );
    let path = path
        .replace('%', "%25")
        .replace('?', "%3F")
        .replace('#', "%23");
    let conn = Connection::open_with_flags(
        format!("file:{path}?mode=ro&immutable=1"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    conn.execute_batch(
        "PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;",
    )?;
    Ok(conn)
}

struct CursorProof {
    generation: u64,
    session: String,
    stream: String,
    sealed: bool,
    pending_end: Option<u64>,
}

/// Replay activates only a sealed generation. Appends to it have no new seal,
/// so a clean framed cursor must also have its last committed record. Unclean
/// streams may have skipped oversized records; snapshots have no tail, and a
/// newer staged generation's checkpoint says nothing about the active end.
fn observe(required: &mut BTreeMap<String, CursorProof>, entry: &LedgerEntry) {
    let (source, generation) = match entry {
        LedgerEntry::Raw {
            source, generation, ..
        }
        | LedgerEntry::GenerationComplete {
            source, generation, ..
        } => (source, *generation),
        _ => return,
    };
    let Some(cursor) = required.get_mut(&source.relative_path) else {
        return;
    };
    if cursor.generation != generation
        || cursor.session != source.session_id
        || cursor.stream != source.stream_id
    {
        return;
    }
    match entry {
        LedgerEntry::GenerationComplete { .. } => cursor.sealed = true,
        LedgerEntry::Raw {
            start_offset,
            payload,
            ..
        } => {
            // TailCheckpoint counts the delimiter. The ledger stores the payload
            // alone, and the tailer can strip the CR from a CRLF terminator.
            let payload_end = start_offset.saturating_add(payload.len() as u64);
            if matches!(
                cursor
                    .pending_end
                    .and_then(|end| end.checked_sub(payload_end)),
                Some(1 | 2)
            ) {
                cursor.pending_end = None;
            }
        }
        _ => {}
    }
    if cursor.sealed && cursor.pending_end.is_none() {
        required.remove(&source.relative_path);
    }
}

/// A valid prefix of a compressed segment can end exactly on a frame
/// boundary after truncation. Require evidence for every committed cursor,
/// even when that prefix still contains a perfectly valid metadata batch.
fn committed(conn: &Connection, id: &str) -> Result<BTreeMap<String, CursorProof>> {
    let mut cursors = BTreeMap::new();
    let mut stmt = conn.prepare(
        "SELECT path, active_generation, highest_generation, session_id, stream, checkpoint
         FROM ingest_cursor WHERE runtime_id=?1 AND active_generation>0",
    )?;
    let mut rows = stmt.query([id])?;
    while let Some(row) = rows.next()? {
        let path: String = row.get(0)?;
        let active: u64 = row.get(1)?;
        let highest: u64 = row.get(2)?;
        let session: Option<String> = row.get(3)?;
        let stream: String = row.get(4)?;
        let encoded: String = row.get(5)?;
        let checkpoint = rosetta_pipeline::PipeCheckpoint::decode(&encoded)
            .ok_or("invalid History cursor checkpoint")?;
        if highest < active
            || checkpoint.source_generation > highest
            || checkpoint.stream_id != stream
            || session.is_some_and(|s| s != checkpoint.session_id)
        {
            return Err("inconsistent History cursor generation".into());
        }
        let pending_end = if checkpoint.source_generation == active
            && checkpoint.generation_clean
            && checkpoint.tail.is_some()
        {
            let tail = checkpoint
                .tail_checkpoint()
                .ok_or("invalid History cursor tail")?;
            (tail.committed_offset > 0).then_some(tail.committed_offset)
        } else {
            None
        };
        cursors.insert(
            path,
            CursorProof {
                generation: active,
                stream,
                session: checkpoint.session_id,
                sealed: false,
                pending_end,
            },
        );
    }
    Ok(cursors)
}

/// Every runtime a projection holds rows of, on any schema so far.
fn runtimes_held(conn: &Connection) -> Result<BTreeSet<String>> {
    let mut query = conn.prepare(
        "SELECT runtime_id FROM ingest_cursor
         UNION SELECT runtime_id FROM session",
    )?;
    let ids = query.query_map([], |r| r.get::<_, String>(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

#[derive(Serialize)]
struct Rows {
    sessions: u64,
    messages: u64,
    cursors: u64,
    members: u64,
}

/// Prove a projection on this build's schema whole, and count its rows.
fn prove(conn: &Connection, db: &Path, tree: &Tree) -> Result<Rows> {
    for ext in ["-wal", "-journal"] {
        let path = sidecar(db, ext);
        if tree.present(&path) && (!path.is_file() || path.metadata()?.len() > 0) {
            return Err("checkpoint the pending SQLite journal on the original host first".into());
        }
    }
    let count = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, u64>(0));
    if count("SELECT canonical_ready FROM projection_state WHERE singleton=1")? != 1 {
        return Err("History projection has not finished ingestion".into());
    }
    let check: String = conn.query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))?;
    if check != "ok" || conn.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err("projection failed SQLite integrity checks".into());
    }
    Ok(Rows {
        sessions: count("SELECT count(*) FROM session")?,
        messages: count("SELECT count(*) FROM message")?,
        cursors: count("SELECT count(*) FROM ingest_cursor")?,
        members: rosetta_store::assets::verify_referenced_members(conn, db)
            .map_err(|_| "a referenced History member is missing or corrupt")?,
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StoreReport {
    pub(super) name: String,
    pub(super) enrolled: Option<bool>,
    pub(super) archives: u64,
    schema: Option<i64>,
    /// Of a projection on this build's schema alone.
    #[serde(flatten)]
    rows: Option<Rows>,
    runtimes: u64,
    segments: u64,
    ledger_entries: u64,
}

/// The ledger the daemon goes on from when a first index has not ended, or
/// nothing where it has captured nothing yet.
fn first_index(paths: &StorePaths, tree: &Tree) -> Result<Option<PathBuf>> {
    match ServeColdStage::inspect(&paths.ledger, &paths.db) {
        Ok(Some(stage)) => Ok(Some(stage.path)),
        Ok(None) if !tree.present(&paths.ledger) => Ok(None),
        _ => Err("missing History projection".into()),
    }
}

/// Prove one store. Nothing is reported of one that has captured nothing.
pub(super) fn check(
    paths: &StorePaths,
    tree: &Tree,
    record: Option<&crate::stores::Record>,
    name: &str,
) -> Result<Option<StoreReport>> {
    let db = &paths.db;
    let indexed = tree.present(db);
    if tree.present(&sidecar(db, ".restart.json"))
        || (indexed && tree.present(&staged_path(&paths.ledger)?))
    {
        return Err("finish pending History recovery before taking a checkpoint".into());
    }
    let ledger = if indexed {
        paths.ledger.clone()
    } else {
        match first_index(paths, tree)? {
            Some(staged) => staged,
            None => return Ok(None),
        }
    };
    let conn = indexed.then(|| immutable(db)).transpose()?;
    let schema = conn
        .as_ref()
        .map(|conn| conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)))
        .transpose()?;
    let proven = conn
        .as_ref()
        .filter(|_| !schema.is_some_and(on_another_schema));
    let rows = proven.map(|conn| prove(conn, db, tree)).transpose()?;

    let mut runtime_ids = BTreeSet::new();
    let mut segments = 0;
    let mut ledger_entries = 0;
    if tree.present(&ledger) {
        let runtimes = ledger_runtimes(
            &ledger,
            &crate::registry(),
            record.and_then(|r| r.format1.as_ref()),
        )
        .map_err(|_| "invalid History ledger runtime stamp")?;
        for runtime in runtimes {
            let mut required = match proven {
                Some(conn) => committed(conn, &runtime.runtime.id)?,
                None => BTreeMap::new(),
            };
            let evidence = rosetta_capture::ledger::verify_with(&runtime.dir, &mut |entry| {
                observe(&mut required, entry);
            })
            .map_err(|_| "cannot decode a History ledger")?;
            if !required.is_empty() {
                return Err(
                    "History ledger is missing a committed cursor generation seal or tail".into(),
                );
            }
            // A segment a kill cut short stays so for good. A rebuild goes on
            // past the cut, and a cursor that had committed what it lost was
            // refused above.
            if evidence
                .segments
                .iter()
                .enumerate()
                .any(|(i, s)| s.sequence != i as u64)
            {
                return Err("discontinuous History ledger".into());
            }
            if !evidence.segments.is_empty() && evidence.tally.entries > 0 {
                runtime_ids.insert(runtime.runtime.id);
            }
            segments += evidence.segments.len() as u64;
            ledger_entries += evidence.tally.entries;
        }
    }
    // Rows of a runtime the ledger holds nothing of are the only copy.
    let backed = match conn.as_ref().map(runtimes_held) {
        None => true,
        Some(Ok(held)) => held.is_subset(&runtime_ids),
        // It can be in pieces without its journal. The rebuild reads the
        // journal too, and asks the same of each runtime.
        Some(Err(_)) if proven.is_none() => ledger_entries > 0,
        Some(Err(error)) => return Err(error),
    };
    if !backed {
        return Err("no raw evidence for the rows of a History projection".into());
    }
    let archives = if paths.folder.is_some()
        && tree.present(&db.parent().unwrap().join(crate::recovery::RECOVERY_ROOT))
    {
        crate::recovery::verify_archives(db, &paths.ledger)
            .map_err(|_| "invalid History recovery archive")?
    } else {
        0
    };
    Ok(Some(StoreReport {
        name: name.to_owned(),
        enrolled: record.map(|r| r.store(name).is_some()),
        archives,
        schema,
        rows,
        runtimes: runtime_ids.len() as u64,
        segments,
        ledger_entries,
    }))
}
