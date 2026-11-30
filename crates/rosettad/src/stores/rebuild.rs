//! One store rebuilt alone, from its own ledger.
//!
//! A store's projection on another schema is rebuilt from the raw ledger in
//! its folder: every runtime ledger there replays into a private projection
//! beside `store.db`, which replaces it atomically once every runtime replayed
//! cleanly. The replay writes each source's cursor at this build's normalizer
//! versions, and each source whose file still holds exactly what the ledger
//! replayed is then given its file's native tail, so the warm start that
//! follows reads none of it again and writes nothing to the ledger for it. A
//! source whose file is gone or changed keeps the cursor the replay wrote: it
//! stays readable from the ledger, and a file that changed is read again.
//!
//! A store's ledger keeps the bytes of a session the store gave up: one its
//! selection no longer takes and that another store of the record now takes
//! and holds (a move, copied there and purged here). So once the rebuilt
//! projection is in place, every such session is purged from it again, and a
//! moved session never comes back. A session no store takes any more stays,
//! as it stayed before the rebuild: nothing is purged without a move.
//!
//! In a daemon of several stores the store's engine thread does this before it
//! opens the store, in the daemon's one build turn, while the others serve
//! (`serve::daemon`); `rosettad rebuild --db P --enroll F --store N` does the
//! same with the daemon down.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rosetta_adapter_support::AgentAdapter;
use rosetta_core::rows::RuntimeRow;
use rosetta_pipeline::{
    CwdExclusions, IngestOptions, Instrument, RebuildOptions, RebuildReport, SelectionFor,
    rebuild_runtime_with_options, reserve_retired_generation,
};
use rosetta_server::StoreSelection;
use rosetta_store::Store;
use rosetta_store::schema::SCHEMA_VERSION;

use crate::enroll::Enrollment;
use crate::runtime_ledger::ledger_runtimes;
use crate::stores::Record;
use crate::stores::paths::StorePaths;
use crate::stores::selection_impl::RecordSelection;

/// What a rebuild made.
#[derive(Debug, Default)]
pub(crate) struct Rebuilt {
    /// Runtime ledgers replayed.
    pub(crate) runtimes: usize,
    /// Top-level sessions the rebuilt projection holds.
    pub(crate) sessions: usize,
    /// Sessions purged again because another store took and holds them.
    pub(crate) given_up: Vec<String>,
    /// Sources whose cursor was given its file's native tail after the
    /// replay, so the next start resumes them where the ledger ends.
    pub(crate) reattached: usize,
}

/// Whether the projection at `db` is on another schema than this build's: a
/// file whose schema version is set and differs. A missing file, or one no
/// writer has initialised, is a fresh build's, not a rebuild's.
pub(crate) fn needed(db: &Path) -> Result<bool, String> {
    if !db.is_file() {
        return Ok(false);
    }
    let conn = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("opening {}: {error}", db.display()))?;
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|error| format!("reading the schema of {}: {error}", db.display()))?;
    Ok(version != 0 && version != SCHEMA_VERSION)
}

/// Rebuild store `name` of `record` (whose stores live under `db`'s store
/// folder) from its own ledger. The caller holds the store's projection
/// lock. `cancel` stops the replay; the old projection then stays as it was.
pub(crate) fn rebuild_locked(
    db: &Path,
    record: &Record,
    name: &str,
    cancel: Option<Arc<AtomicBool>>,
    instrument: &Instrument,
) -> Result<Rebuilt, String> {
    let paths = StorePaths::of(db, name);
    // A projection that holds sessions is replaced only from a ledger that
    // can give them back: with no ledger, no runtime ledger or an empty one
    // the rebuild would install an empty projection over the only copy. It
    // is refused before anything is made, and the projection stays as it is.
    let holds = holds_a_session(&paths.db)
        .map_err(|error| format!("store {name:?}: {error}; its projection is kept"))?;
    let runtimes = if paths.ledger.is_dir() {
        ledger_runtimes(&paths.ledger, &crate::registry(), None)?
    } else {
        Vec::new()
    };
    if holds && !paths.ledger.is_dir() {
        return Err(format!(
            "store {name:?}: no ledger at {}; its projection is kept",
            paths.ledger.display()
        ));
    }
    if holds && runtimes.is_empty() {
        return Err(format!(
            "store {name:?}: no runtime ledgers at {}; its projection is kept",
            paths.ledger.display()
        ));
    }
    for entry in &runtimes {
        crate::preflight_runtime_ledger(&entry.dir, holds)
            .map_err(|error| format!("store {name:?}: {error}"))?;
    }
    let parent = crate::projection_parent(&paths.db);
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("creating {}: {error}", parent.display()))?;
    let temp = tempfile::Builder::new()
        .prefix(".rosetta-rebuild-")
        .suffix(".sqlite")
        .tempfile_in(parent)
        .map_err(|error| format!("creating rebuild database in {}: {error}", parent.display()))?
        .into_temp_path();
    let mut store = Store::open_for_rebuild_with_assets(temp.as_ref(), &paths.db)
        .map_err(|error| format!("opening rebuild database {}: {error:?}", temp.display()))?;
    let mut rebuilt = Rebuilt {
        runtimes: runtimes.len(),
        ..Rebuilt::default()
    };
    // A store's sources are consented by the record; no folder policy holds.
    let policy = CwdExclusions::default();
    let selections = IngestOptions {
        selections: Some(Arc::new(record.selections(name))),
        ..IngestOptions::default()
    };
    for entry in runtimes {
        // A runtime read under a selection that is not plain may leave a
        // source raw-only on purpose: a resume retires the capture of a
        // source its pass did not read, never sealing it. Such a source is
        // accepted here as a folder policy's is; under a plain selection a
        // raw-only source still refuses.
        let chosen = !matches!(selections.selection(&entry.runtime.id), SelectionFor::Plain);
        let report = rebuild_runtime_with_options(
            entry.adapter,
            &entry.runtime,
            &entry.dir,
            &mut store,
            instrument,
            RebuildOptions {
                chunk_ops: 512,
                flush_reconciliation: false,
                election_only: false,
                election_cache: None,
                prefetch_ledger: false,
                allow_unsealed_sources: chosen,
                cancel: cancel.clone(),
                withhold_session_health: false,
                restore_prefixes: true,
            },
        )
        .map_err(|error| format!("store {name:?}: {error}"))?;
        if chosen {
            retire_unsealed_sources(
                &mut store,
                entry.adapter,
                &entry.runtime,
                &report,
                instrument,
            )
            .map_err(|error| format!("store {name:?}: {error}"))?;
        } else {
            Enrollment::validate_rebuild_sources(
                &policy,
                &mut store,
                entry.adapter,
                &entry.runtime,
                &report,
                instrument,
            )
            .map_err(|error| format!("store {name:?}: {error}"))?;
        }
        if report.hard_errors > 0 {
            return Err(format!(
                "store {name:?}: {}: {} hard errors during replay",
                entry.adapter.kind(),
                report.hard_errors
            ));
        }
        if report.torn_segments > 0 {
            return Err(format!(
                "store {name:?}: {}: ledger changed or tore during replay",
                entry.adapter.kind()
            ));
        }
        // The replay leaves each cursor without the native tail of its file,
        // which only the file can give; a cursor without one is read again
        // from its first byte at the next start, and its records written to
        // the ledger a second time. Each file that still holds exactly what
        // the ledger replayed gets its tail now; any other keeps the cursor
        // the replay wrote. The file is read where the store's source walks
        // it: a kind's own root (`~/.claude`) is the home's.
        let walked = record
            .store(name)
            .and_then(|store| {
                store
                    .sources
                    .iter()
                    .find(|source| source.runtime_id == entry.runtime.id)
            })
            .map_or_else(
                || std::path::PathBuf::from(&entry.runtime.data_root),
                |source| source.walk_root.clone(),
            );
        let reattached = report
            .restored_prefixes
            .reattach(
                entry.adapter,
                &entry.runtime,
                &walked,
                &mut store,
                &IngestOptions {
                    cancel: cancel.clone(),
                    ..IngestOptions::default()
                },
                instrument,
            )
            .map_err(|error| format!("store {name:?}: {error}"))?;
        rebuilt.reattached += reattached.bound;
    }
    instrument
        .flush_bulk_reconciliation(&mut store)
        .map_err(|error| format!("store {name:?}: reconciling the projection: {error}"))?;
    crate::publish_private_projection(store, temp, &paths.db, instrument, |_| Ok(()), || Ok(()))?;

    let mut store = Store::open(&paths.db)
        .map_err(|error| format!("opening rebuilt {}: {error:?}", paths.db.display()))?;
    rebuilt.given_up = given_up(db, record, name, store.conn(), None)?;
    let purged = store
        .purge_sessions(&rebuilt.given_up)
        .map_err(|error| format!("store {name:?}: purging what it gave up: {error}"))?;
    // The publication swept what the rebuilt rows do not name; what only the
    // sessions it gave up named goes now, under the same lock and before any
    // engine opens the store. A failure leaves them for the next sweep.
    if !purged.sessions.is_empty()
        && let Err(error) =
            rosetta_store::assets::prune_unreferenced_members(store.conn(), &paths.db)
    {
        eprintln!("store {name:?}: member cleanup deferred: {error}");
    }
    rebuilt.sessions = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM session WHERE id = root_session_id",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|error| format!("store {name:?}: counting sessions: {error}"))?
        as usize;
    Ok(rebuilt)
}

/// The raw-only sources of a runtime read under a selection that is not
/// plain, after its replay: one whose path has an active generation keeps
/// it, as the plain check keeps it; one never sealed is a capture the
/// selection retired, and its generation is reserved again (its prefix stays
/// unsealed and nothing of it is activated), as a folder policy retires an
/// excluded session's.
fn retire_unsealed_sources(
    store: &mut Store,
    adapter: &dyn AgentAdapter,
    runtime: &RuntimeRow,
    report: &RebuildReport,
    instrument: &Instrument,
) -> Result<(), String> {
    for (path, (generation, source)) in &report.unsealed_sources {
        let cursor = rosetta_store::queries::cursor_state(store.conn(), &runtime.id, path)
            .map_err(|error| format!("reading rebuilt cursor: {error}"))?;
        if cursor.is_some_and(|cursor| cursor.active_generation > 0) {
            continue;
        }
        reserve_retired_generation(adapter, runtime, store, source, *generation, instrument)
            .map_err(|error| format!("retiring {path} generation: {error}"))?;
    }
    Ok(())
}

/// Whether the projection at `db` holds any session. A missing file holds
/// none; one that cannot be read is an error, never "none".
fn holds_a_session(db: &Path) -> Result<bool, String> {
    if !db.is_file() {
        return Ok(false);
    }
    let conn = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("opening {}: {error}", db.display()))?;
    let table: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'session')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("reading {}: {error}", db.display()))?;
    if !table {
        return Ok(false);
    }
    conn.query_row("SELECT EXISTS (SELECT 1 FROM session LIMIT 1)", [], |row| {
        row.get(0)
    })
    .map_err(|error| format!("reading the sessions of {}: {error}", db.display()))
}

/// The top-level sessions of store `name`'s projection (`conn`) that its
/// selection no longer takes and that another store of the record takes and
/// holds listed and published (its row there is past pending): each has
/// moved, and the ledger's copy of it here is not read again. A session the
/// other store holds only as pending is no copy yet, and stays. With `keep`,
/// a session that record gives this store again stays too: under the record
/// about to be applied it has not moved.
pub(crate) fn given_up(
    db: &Path,
    record: &Record,
    name: &str,
    conn: &rusqlite::Connection,
    keep: Option<&Record>,
) -> Result<Vec<String>, String> {
    let mine = RecordSelection::of(record, name);
    let kept = keep.map(|keep| RecordSelection::of(keep, name));
    let others: Vec<(RecordSelection, rusqlite::Connection)> = record
        .stores
        .iter()
        .filter(|store| store.name != name)
        .filter_map(|store| {
            let paths = StorePaths::of(db, &store.name);
            let other = rusqlite::Connection::open_with_flags(
                &paths.db,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .ok()
            .filter(|_| paths.db.is_file())?;
            Some((RecordSelection::of(record, &store.name), other))
        })
        .collect();
    let sessions = {
        let mut statement = conn
            .prepare(
                "SELECT id, runtime_id, native_session_id, cwd FROM session
                 WHERE id = root_session_id",
            )
            .map_err(|error| error.to_string())?;
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(|error| error.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?
    };
    let mut given = Vec::new();
    for (id, runtime, native, cwd) in sessions {
        if mine.selects(&runtime, &native, cwd.as_deref())
            || kept
                .as_ref()
                .is_some_and(|kept| kept.selects(&runtime, &native, cwd.as_deref()))
        {
            continue;
        }
        let moved = others.iter().any(|(selection, other)| {
            selection.selects(&runtime, &native, cwd.as_deref())
                && other
                    .query_row(
                        "SELECT 1 FROM session WHERE id = ?1 AND stream_state <> 'pending'",
                        [&id],
                        |_| Ok(()),
                    )
                    .is_ok()
        });
        if moved {
            given.push(id);
        }
    }
    Ok(given)
}

/// `rosettad rebuild --db P --enroll F --store N`: the store `N` of the record
/// of stores `F`, rebuilt with the daemon down (the data root's lock says
/// so), then its search built.
pub(crate) fn cmd_store(flags: &crate::Flags, name: &str) -> Result<(), String> {
    let db = flags.db.clone().ok_or("rebuild needs --db PATH")?;
    if flags.ledger.is_some() {
        return Err(
            "rebuild: --ledger names one ledger; a store keeps its ledger in its folder"
                .to_string(),
        );
    }
    let path = flags
        .enroll
        .as_deref()
        .ok_or("rebuild --store needs --enroll FILE, a record of stores")?;
    let record = crate::stores::load(path, &crate::registry(), &flags.home)?;
    if record.format1.is_some() {
        return Err(format!(
            "rebuild --store: --enroll {} is not a record of stores",
            path.display()
        ));
    }
    if record.store(name).is_none() {
        return Err(format!(
            "rebuild --store: the record names no store {name:?}"
        ));
    }
    let _home = crate::projection_lock(&db)?;
    let paths = StorePaths::of(&db, name);
    let _store = crate::projection_lock(&paths.db)?;
    let instrument = Instrument::new();
    let rebuilt = rebuild_locked(&db, &record, name, None, &instrument)?;
    crate::build_search_wait(&paths.db)?;
    println!(
        "{name}: rebuilt from {} runtime ledgers, {} sessions; {} given up to another store",
        rebuilt.runtimes,
        rebuilt.sessions,
        rebuilt.given_up.len()
    );
    Ok(())
}
