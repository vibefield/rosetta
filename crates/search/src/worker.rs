//! Asynchronous FTS5 sidecar builder and repair consumer.
//!
//! The worker never writes canonical SQLite. It reads one canonical snapshot,
//! commits the disposable search generation, then sends an acknowledgement to
//! the daemon's single canonical writer.

use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rosetta_core::timeline::SearchLane;
use rosetta_store::queries::{self, ProjectionState, SearchDocument};
use rosetta_store::{StoreError, assets};
use rusqlite::{Connection, InterruptHandle, OpenFlags, params};

use crate::SearchError;
use crate::sidecar::{
    Fts5SidecarSearch, GenerationState, Manifest, SEARCH_DDL, SEARCH_INDEXES,
    SEARCH_SCHEMA_VERSION, generation_state, open_generation, prune_generations, read_manifest,
};

const WORKER_POLL: Duration = Duration::from_millis(200);
const STOP_CHECK_ROWS: u64 = 1_024;
/// The private build commits after every this many documents, and each
/// commit pushes its part to the disk (a plain fsync, `synchronous =
/// NORMAL`), so no commit writes more than a few megabytes and no more than
/// one part is ever waiting to be written. A commit cannot be interrupted:
/// one that wrote the whole generation at once kept a stop (the daemon's, or
/// a store's delete) waiting for seconds on a slow disk, and so did a final
/// full sync of a generation written only to the cache, which held up every
/// other open and sync on the volume meanwhile. The generation is private
/// until it is published, so a part committed early is never read.
const COMMIT_EVERY_DOCUMENTS: u64 = 4 * STOP_CHECK_ROWS;
/// How often a running build looks at its stop flag to interrupt the
/// statement under way.
const STOP_WATCH: Duration = Duration::from_millis(10);
/// Pager cache of the private build connection, in KiB. It holds a whole
/// generation (about 200 MB for 160k documents) with room to grow, so the
/// pages each commit writes stay cached and the index and check that follow
/// never read them back. Demand-allocated and freed when the connection
/// closes; query and repair connections keep SQLite's default.
const BUILD_CACHE_KIB: i64 = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchAck {
    pub projection_epoch: String,
    pub revision: u64,
}

fn backend(message: impl Into<String>) -> SearchError {
    SearchError::Backend(message.into())
}

fn canonical_snapshot(path: &Path) -> Result<(Connection, ProjectionState), SearchError> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| backend(format!("opening canonical search snapshot: {error}")))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|error| backend(format!("configuring canonical search snapshot: {error}")))?;
    conn.execute_batch("BEGIN")
        .map_err(|error| backend(format!("beginning canonical search snapshot: {error}")))?;
    let state = queries::projection_state(&conn)
        .map_err(|error| backend(format!("reading canonical search snapshot: {error}")))?;
    Ok((conn, state))
}

fn insert_document(
    canonical_path: &Path,
    mut document: SearchDocument,
    metadata: &mut rusqlite::Statement<'_>,
    fts: &mut rusqlite::Statement<'_>,
) -> Result<(), StoreError> {
    let members = std::mem::take(&mut document.members);
    for member in &members {
        remove_preview(search_lane(&mut document, member.lane), &member.preview);
    }
    for member in members {
        let text = assets::read_text_member(canonical_path, &member.asset)?;
        push_search_value(search_lane(&mut document, member.lane), &text);
    }
    metadata.execute(params![
        document.id,
        document.timeline_id,
        document.session_id,
        document.runtime_id,
        document.agent,
        document.project_id,
        document.ts,
        document.kind,
        document.is_error,
    ])?;
    fts.execute(params![
        document.id,
        document.prose,
        document.target,
        document.intent,
        document.change,
        document.tool,
    ])?;
    Ok(())
}

fn search_lane(document: &mut SearchDocument, lane: SearchLane) -> &mut String {
    match lane {
        SearchLane::Prose => &mut document.prose,
        SearchLane::Target => &mut document.target,
        SearchLane::Intent => &mut document.intent,
        SearchLane::Change => &mut document.change,
        SearchLane::Tool => &mut document.tool,
    }
}

fn push_search_value(lane: &mut String, value: &str) {
    if value.is_empty() {
        return;
    }
    if !lane.is_empty() {
        lane.push('\n');
    }
    lane.push_str(value);
}

/// Remove exactly one preview value from the newline-composed lane before
/// adding its full member. Preview text itself may contain newlines, so this
/// checks only the boundaries around the complete byte string rather than
/// splitting it into lines.
fn remove_preview(lane: &mut String, preview: &str) {
    if preview.is_empty() {
        return;
    }
    let mut from = 0;
    while let Some(relative) = lane[from..].find(preview) {
        let start = from + relative;
        let end = start + preview.len();
        let before = start == 0 || lane.as_bytes()[start - 1] == b'\n';
        let after = end == lane.len() || lane.as_bytes()[end] == b'\n';
        if before && after {
            if start == 0 && end < lane.len() {
                lane.replace_range(start..end + 1, "");
            } else if start > 0 {
                lane.replace_range(start - 1..end, "");
            } else {
                lane.clear();
            }
            return;
        }
        from = end;
    }
}

fn interrupted() -> SearchError {
    backend("search build interrupted")
}

/// Run `build` while a watcher interrupts the private build connection once
/// `stop` is raised: an insert, the index or the check under way then ends
/// with SQLITE_INTERRUPT instead of running to its end, and the build ends
/// within a few milliseconds whatever the generation's size. An interrupt
/// while no statement runs does nothing, so it is repeated until the build
/// returns. A watcher that cannot start leaves the stop checks between the
/// build's steps.
fn interrupted_on_stop<T>(
    interrupt: &InterruptHandle,
    stop: &AtomicBool,
    build: impl FnOnce() -> T,
) -> T {
    let finished = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let _watcher = std::thread::Builder::new()
            .name("rosetta-search-stop".into())
            .spawn_scoped(scope, || {
                while !finished.load(Ordering::SeqCst) {
                    if stop.load(Ordering::SeqCst) {
                        interrupt.interrupt();
                    }
                    std::thread::sleep(STOP_WATCH);
                }
            });
        let built = build();
        finished.store(true, Ordering::SeqCst);
        built
    })
}

/// Sync the private generation at `path`, on a helper thread, and wait for
/// it or for the stop. An fsync cannot be interrupted, and this one takes as
/// long as the disk needs to write the whole generation (seconds on a slow
/// disk): on a stop the build ends at once and the helper finishes alone. It
/// holds only the open file, which the stopped build discards.
fn synced_unless_stopped(path: &Path, stop: &AtomicBool) -> Result<(), SearchError> {
    if stop.load(Ordering::SeqCst) {
        return Err(interrupted());
    }
    let open = || File::options().read(true).write(cfg!(windows)).open(path);
    let file =
        open().map_err(|error| backend(format!("opening private search generation: {error}")))?;
    let (done, synced) = std::sync::mpsc::channel();
    let helper = std::thread::Builder::new()
        .name("rosetta-search-sync".into())
        .spawn(move || {
            let _ = done.send(file.sync_all());
        });
    if helper.is_err() {
        // No helper: the sync runs here, and a stop waits for it.
        open()
            .and_then(|file| file.sync_all())
            .map_err(|error| backend(format!("syncing private search generation: {error}")))?;
        return Ok(());
    }
    loop {
        match synced.recv_timeout(STOP_WATCH) {
            Ok(outcome) => {
                return outcome.map_err(|error| {
                    backend(format!("syncing private search generation: {error}"))
                });
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if stop.load(Ordering::SeqCst) => {
                return Err(interrupted());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(backend(
                    "the private search generation's sync ended unanswered",
                ));
            }
        }
    }
}

fn finish_private_generation(
    conn: &mut Connection,
    state: &ProjectionState,
    canonical: &Connection,
    canonical_path: &Path,
    stop: &AtomicBool,
    progress: &crate::progress::BuildProgress,
) -> Result<u64, SearchError> {
    // This connection owns an unpublished generation and closes after the
    // build, taking its pager cache with it. It keeps no rollback journal:
    // the file is private, and a build that fails or stops is discarded
    // whole, so nothing is ever rolled back into it. A build that fails or
    // stops leaves its last transaction open, and closing the connection
    // writes nothing (playing a journal back rewrites every journaled page,
    // and on a slow disk each of those writes waits behind the parts
    // already committed). The caller removes the private file.
    conn.execute_batch(&format!(
        "PRAGMA journal_mode = OFF;
         PRAGMA synchronous = NORMAL;
         PRAGMA cache_size = -{BUILD_CACHE_KIB};"
    ))
    .map_err(|error| backend(format!("configuring private search build: {error}")))?;
    conn.execute_batch(SEARCH_DDL)
        .map_err(|error| backend(format!("creating private search schema: {error}")))?;
    let conn: &Connection = conn;
    conn.execute_batch("BEGIN")
        .map_err(|error| backend(format!("starting private search build: {error}")))?;
    let mut metadata = conn
        .prepare(
            "INSERT INTO search_document
               (id, timeline_id, session_id, runtime_id, agent, project_id,
                ts, kind, is_error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )
        .map_err(|error| backend(format!("preparing search metadata insert: {error}")))?;
    let mut fts = conn
        .prepare(
            "INSERT INTO message_fts(rowid, prose, target, intent, change, tool)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .map_err(|error| backend(format!("preparing search text insert: {error}")))?;
    let mut documents = 0_u64;
    queries::visit_search_documents(canonical, |document| {
        documents += 1;
        if documents.is_multiple_of(256) {
            progress.documents(documents);
        }
        if documents.is_multiple_of(STOP_CHECK_ROWS) && stop.load(Ordering::SeqCst) {
            return Err(StoreError::ProjectionInvalid {
                message: "search build interrupted".into(),
            });
        }
        insert_document(canonical_path, document, &mut metadata, &mut fts)?;
        if documents.is_multiple_of(COMMIT_EVERY_DOCUMENTS) {
            conn.execute_batch("COMMIT; BEGIN")?;
        }
        Ok(())
    })
    .map_err(|error| backend(format!("building search documents: {error}")))?;
    progress.documents(documents);
    drop(fts);
    drop(metadata);
    if stop.load(Ordering::SeqCst) {
        return Err(interrupted());
    }
    conn.execute(
        "INSERT INTO search_state
           (singleton, search_schema, projection_epoch, revision)
         VALUES (1, ?1, ?2, ?3)",
        params![
            SEARCH_SCHEMA_VERSION,
            state.projection_epoch,
            i64::try_from(state.search_revision)
                .map_err(|_| backend("canonical search revision exceeds SQLite integer range"))?,
        ],
    )
    .map_err(|error| backend(format!("recording private search state: {error}")))?;
    progress.stage(crate::SearchBuildStage::Optimizing);
    conn.execute_batch(SEARCH_INDEXES)
        .map_err(|error| backend(format!("building search metadata indexes: {error}")))?;
    progress.stage(crate::SearchBuildStage::Validating);
    conn.execute_batch("COMMIT")
        .map_err(|error| backend(format!("committing private search build: {error}")))?;
    if stop.load(Ordering::SeqCst) {
        return Err(interrupted());
    }
    validate_private_generation(conn)?;
    conn.execute_batch(
        "PRAGMA journal_mode = DELETE;
         PRAGMA synchronous = FULL;",
    )
    .map_err(|error| backend(format!("finalizing private search journal: {error}")))?;
    Ok(documents)
}

/// The gate on publication. In the bundled SQLite (3.44 and later) a
/// `quick_check` also runs every virtual table's integrity method, which for
/// FTS5 is the same checksum verification as its `'integrity-check'` command:
/// every stored document re-tokenized and compared with the inverted index,
/// row counts and column totals checked. One pass therefore covers both the
/// page walk and the FTS5 index; issuing the command as well repeated the
/// whole re-tokenization. The build connection is read-write, so CHECK
/// constraints are evaluated too.
fn validate_private_generation(conn: &Connection) -> Result<(), SearchError> {
    let quick: String = conn
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(|error| backend(format!("validating private search build: {error}")))?;
    if quick != "ok" {
        return Err(backend(format!(
            "private search quick_check returned {quick}"
        )));
    }
    Ok(())
}

fn generation_name(epoch: &str, revision: u64) -> String {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!(
        "{epoch}-{SEARCH_SCHEMA_VERSION}-{revision}-{}-{nonce}.sqlite",
        std::process::id()
    )
}

fn publish_manifest(search: &Fts5SidecarSearch, manifest: &Manifest) -> Result<(), SearchError> {
    let mut temporary = tempfile::NamedTempFile::new_in(&search.layout.root)
        .map_err(|error| backend(format!("creating search CURRENT temporary: {error}")))?;
    serde_json::to_writer(&mut temporary, manifest)
        .map_err(|error| backend(format!("serializing search CURRENT: {error}")))?;
    temporary
        .write_all(b"\n")
        .and_then(|()| temporary.as_file_mut().sync_all())
        .map_err(|error| backend(format!("syncing search CURRENT temporary: {error}")))?;
    temporary
        .persist(&search.layout.current)
        .map_err(|error| backend(format!("publishing search CURRENT: {}", error.error)))?;
    search.layout.sync_root()
}

fn full_build(
    search: &Fts5SidecarSearch,
    canonical: &Connection,
    state: &ProjectionState,
    stop: &AtomicBool,
) -> Result<SearchAck, SearchError> {
    search.layout.create()?;
    let temporary = tempfile::NamedTempFile::new_in(&search.layout.generations)
        .map_err(|error| backend(format!("creating private search generation: {error}")))?;
    let temporary = temporary.into_temp_path();
    let mut conn = Connection::open(&temporary)
        .map_err(|error| backend(format!("opening private search generation: {error}")))?;
    let documents = queries::search_document_count(canonical)
        .map_err(|error| backend(format!("counting search work: {error}")))?;
    search.progress.start(&state.projection_epoch, documents);
    let interrupt = conn.get_interrupt_handle();
    interrupted_on_stop(&interrupt, stop, || {
        finish_private_generation(
            &mut conn,
            state,
            canonical,
            search.canonical_path(),
            stop,
            &search.progress,
        )
    })?;
    search.progress.stage(crate::SearchBuildStage::Publishing);
    drop(conn);
    if stop.load(Ordering::SeqCst) {
        return Err(interrupted());
    }
    synced_unless_stopped(&temporary, stop)?;
    let generation = generation_name(&state.projection_epoch, state.search_revision);
    let destination = search.layout.generations.join(&generation);
    temporary
        .persist(&destination)
        .map_err(|error| backend(format!("publishing search generation: {}", error.error)))?;
    search.layout.sync_generations()?;
    publish_manifest(
        search,
        &Manifest {
            format: 1,
            generation: generation.clone(),
            projection_epoch: state.projection_epoch.clone(),
            search_schema: SEARCH_SCHEMA_VERSION,
        },
    )?;
    prune_generations(&search.layout, &generation);
    search.progress.clear();
    Ok(SearchAck {
        projection_epoch: state.projection_epoch.clone(),
        revision: state.search_revision,
    })
}

fn repair_generation(
    search: &Fts5SidecarSearch,
    canonical: &Connection,
    state: &ProjectionState,
    manifest: &Manifest,
    generation: &GenerationState,
    stop: &AtomicBool,
) -> Result<SearchAck, SearchError> {
    let repairs = queries::search_repairs(canonical, generation.revision, state.search_revision)
        .map_err(|error| backend(format!("reading search repairs: {error}")))?;
    if repairs.is_empty() {
        return full_build(search, canonical, state, stop);
    }
    let mut conn = open_generation(&search.layout, manifest, false)?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;",
    )
    .map_err(|error| backend(format!("configuring search repair journal: {error}")))?;
    let tx = conn
        .transaction()
        .map_err(|error| backend(format!("starting search repair: {error}")))?;
    let mut delete_fts = tx
        .prepare(
            "DELETE FROM message_fts
             WHERE rowid IN (
               SELECT id FROM search_document WHERE session_id = ?1
             )",
        )
        .map_err(|error| backend(format!("preparing search text repair: {error}")))?;
    let mut delete_metadata = tx
        .prepare("DELETE FROM search_document WHERE session_id = ?1")
        .map_err(|error| backend(format!("preparing search metadata repair: {error}")))?;
    let mut metadata = tx
        .prepare(
            "INSERT INTO search_document
               (id, timeline_id, session_id, runtime_id, agent, project_id,
                ts, kind, is_error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )
        .map_err(|error| backend(format!("preparing repaired search metadata: {error}")))?;
    let mut fts = tx
        .prepare(
            "INSERT INTO message_fts(rowid, prose, target, intent, change, tool)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .map_err(|error| backend(format!("preparing repaired search text: {error}")))?;
    for repair in &repairs {
        if stop.load(Ordering::SeqCst) {
            return Err(backend("search repair interrupted"));
        }
        if repair.kind != "session" {
            return Err(backend(format!(
                "unsupported search repair kind {}",
                repair.kind
            )));
        }
        delete_fts
            .execute(params![repair.key])
            .map_err(|error| backend(format!("deleting stale search text: {error}")))?;
        delete_metadata
            .execute(params![repair.key])
            .map_err(|error| backend(format!("deleting stale search metadata: {error}")))?;
        queries::visit_session_search_documents(canonical, &repair.key, |document| {
            insert_document(search.canonical_path(), document, &mut metadata, &mut fts)
        })
        .map_err(|error| backend(format!("reloading repaired search session: {error}")))?;
    }
    drop(fts);
    drop(metadata);
    drop(delete_metadata);
    drop(delete_fts);
    tx.execute(
        "UPDATE search_state SET revision = ?1 WHERE singleton = 1",
        params![
            i64::try_from(state.search_revision)
                .map_err(|_| backend("canonical search revision exceeds SQLite integer range"))?
        ],
    )
    .map_err(|error| backend(format!("advancing repaired search revision: {error}")))?;
    tx.commit()
        .map_err(|error| backend(format!("committing search repair: {error}")))?;
    Ok(SearchAck {
        projection_epoch: state.projection_epoch.clone(),
        revision: state.search_revision,
    })
}

/// Bring the sidecar through one canonical snapshot. The caller applies the
/// returned acknowledgement through the canonical store's single writer.
pub fn synchronize_fts5_once(
    search: &Fts5SidecarSearch,
    stop: &AtomicBool,
) -> Result<Option<SearchAck>, SearchError> {
    let (canonical, state) = canonical_snapshot(search.canonical_path())?;
    if !state.canonical_ready {
        return Ok(None);
    }
    let manifest = read_manifest(&search.layout).ok().flatten();
    let Some(manifest) = manifest else {
        return full_build(search, &canonical, &state, stop).map(Some);
    };
    let generation_conn = match open_generation(&search.layout, &manifest, true) {
        Ok(conn) => conn,
        Err(_) => return full_build(search, &canonical, &state, stop).map(Some),
    };
    let generation = match generation_state(&generation_conn) {
        Ok(generation) => generation,
        Err(_) => return full_build(search, &canonical, &state, stop).map(Some),
    };
    drop(generation_conn);
    if generation.projection_epoch != state.projection_epoch
        || generation.revision > state.search_revision
    {
        return full_build(search, &canonical, &state, stop).map(Some);
    }
    if generation.revision < state.search_revision {
        return repair_generation(search, &canonical, &state, &manifest, &generation, stop)
            .map(Some);
    }
    Ok(Some(SearchAck {
        projection_epoch: state.projection_epoch,
        revision: state.search_revision,
    }))
}

/// The first outcome of a worker's synchronization: measurement only (the
/// daemon's `search-ready` milestone on the fresh RAM path). A paused
/// worker's first synchronization runs after its first wake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstSync {
    /// At this instant a synchronization had left a generation of the
    /// canonical epoch selected: searches answer from it from then on.
    Published(Instant),
    /// At this instant a synchronization failed (the worker retries, and
    /// readiness reads `failed` meanwhile).
    Failed(Instant),
    /// The worker stopped, or its thread ended, before either.
    Stopped,
}

#[derive(Debug, Default)]
struct FirstSyncCell {
    outcome: Mutex<Option<FirstSync>>,
    settled: Condvar,
}

impl FirstSyncCell {
    /// Record `outcome` unless one is recorded already.
    fn settle(&self, outcome: FirstSync) {
        let mut slot = self.outcome.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(outcome);
            self.settled.notify_all();
        }
    }
}

/// Settles [`FirstSync::Stopped`] however the worker thread ends, a panic
/// included, so a waiter never outlives its worker.
struct StoppedOnExit(Arc<FirstSyncCell>);

impl Drop for StoppedOnExit {
    fn drop(&mut self) {
        self.0.settle(FirstSync::Stopped);
    }
}

/// A handle on a worker's [`FirstSync`]; it never touches the worker.
#[derive(Debug, Clone)]
pub struct FirstSyncWatch(Arc<FirstSyncCell>);

impl FirstSyncWatch {
    /// Block until the worker's first synchronization outcome, or its end.
    pub fn wait(&self) -> FirstSync {
        let slot = self
            .0
            .outcome
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let slot = self
            .0
            .settled
            .wait_while(slot, |slot| slot.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        slot.expect("settled above")
    }

    /// The outcome, if one is recorded.
    pub fn get(&self) -> Option<FirstSync> {
        *self
            .0
            .outcome
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct Fts5SearchWorker {
    stop: Arc<AtomicBool>,
    wake: SyncSender<()>,
    acknowledgements: Receiver<SearchAck>,
    first: Arc<FirstSyncCell>,
    thread: Option<JoinHandle<()>>,
}

impl Fts5SearchWorker {
    pub fn start(search: Fts5SidecarSearch) -> Self {
        Self::start_inner(search, false)
    }

    /// Construct the detached worker without touching the canonical path
    /// until [`Fts5SearchWorker::wake`]. Fresh serve binds before its durable
    /// projection exists; probing that path every 200 ms would turn an
    /// expected cold state into a misleading search failure.
    pub fn start_paused(search: Fts5SidecarSearch) -> Self {
        Self::start_inner(search, true)
    }

    fn start_inner(search: Fts5SidecarSearch, paused: bool) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (wake, commands) = std::sync::mpsc::sync_channel(1);
        let (acknowledgements_tx, acknowledgements) = std::sync::mpsc::sync_channel(8);
        let thread_stop = stop.clone();
        let first = Arc::new(FirstSyncCell::default());
        let thread_first = StoppedOnExit(Arc::clone(&first));
        let thread = std::thread::Builder::new()
            .name("rosetta-search".into())
            .spawn(move || {
                let first = thread_first;
                let mut first_settled = false;
                let mut last_ack = None;
                if paused {
                    let _ = commands.recv();
                }
                while !thread_stop.load(Ordering::SeqCst) {
                    match synchronize_fts5_once(&search, &thread_stop) {
                        Ok(ack) => {
                            search.set_worker_error(None);
                            if ack.is_some() && !first_settled {
                                first.0.settle(FirstSync::Published(Instant::now()));
                                first_settled = true;
                            }
                            if ack != last_ack {
                                let delivered = if let Some(candidate) = ack.clone() {
                                    match acknowledgements_tx.try_send(candidate) {
                                        Ok(()) => true,
                                        Err(TrySendError::Full(_)) => false,
                                        Err(TrySendError::Disconnected(_)) => break,
                                    }
                                } else {
                                    true
                                };
                                if delivered {
                                    last_ack = ack;
                                }
                            }
                        }
                        Err(_) if thread_stop.load(Ordering::SeqCst) => break,
                        Err(error) => {
                            search.set_worker_error(Some(error.to_string()));
                            if !first_settled {
                                first.0.settle(FirstSync::Failed(Instant::now()));
                                first_settled = true;
                            }
                            last_ack = None;
                        }
                    }
                    let _ = commands.recv_timeout(WORKER_POLL);
                }
            })
            .expect("starting search worker thread");
        Self {
            stop,
            wake,
            acknowledgements,
            first,
            thread: Some(thread),
        }
    }

    /// Watch this worker's first synchronization outcome without touching
    /// the worker (measurement only).
    pub fn first_sync(&self) -> FirstSyncWatch {
        FirstSyncWatch(Arc::clone(&self.first))
    }

    pub fn wake(&self) {
        let _ = self.wake.try_send(());
    }

    pub fn drain_acknowledgements(&self) -> impl Iterator<Item = SearchAck> + '_ {
        self.acknowledgements.try_iter()
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Fts5SearchWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.wake.try_send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A committed generation with a few documents, as the build leaves it.
    fn generation(dir: &tempfile::TempDir) -> Connection {
        let conn = Connection::open(dir.path().join("generation.sqlite")).unwrap();
        conn.execute_batch(SEARCH_DDL).unwrap();
        conn.execute_batch("BEGIN").unwrap();
        for id in 1..=200_i64 {
            conn.execute(
                "INSERT INTO search_document
                   (id, timeline_id, session_id, runtime_id, agent, project_id, ts, kind, is_error)
                 VALUES (?1, ?2, 's1', 'rt1', 'codex', NULL, ?1, 'agent', NULL)",
                params![id, format!("t{id}")],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message_fts(rowid, prose, target, intent, change, tool)
                 VALUES (?1, ?2, '', '', '', '')",
                params![id, format!("alpha document number {id} beta")],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO search_state (singleton, search_schema, projection_epoch, revision)
             VALUES (1, ?1, 'epoch', 0)",
            params![SEARCH_SCHEMA_VERSION],
        )
        .unwrap();
        conn.execute_batch(SEARCH_INDEXES).unwrap();
        conn.execute_batch("COMMIT").unwrap();
        conn
    }

    #[test]
    fn quick_check_runs_the_fts5_index_verification() {
        let dir = tempfile::TempDir::new().unwrap();
        let conn = generation(&dir);
        validate_private_generation(&conn).unwrap();

        // Text removed behind FTS5's back: every page is still well formed,
        // so only the inverted-index verification can notice.
        conn.execute("DELETE FROM message_fts_content WHERE id <= 5", [])
            .unwrap();
        let error = validate_private_generation(&conn).unwrap_err();
        assert!(
            error.to_string().contains("malformed inverted index"),
            "{error}"
        );
    }

    #[test]
    fn quick_check_evaluates_check_constraints() {
        let dir = tempfile::TempDir::new().unwrap();
        let conn = generation(&dir);
        conn.execute_batch(
            "PRAGMA ignore_check_constraints = ON;
             UPDATE search_state SET revision = -1;
             PRAGMA ignore_check_constraints = OFF;",
        )
        .unwrap();
        let error = validate_private_generation(&conn).unwrap_err();
        assert!(error.to_string().contains("CHECK constraint"), "{error}");
    }

    /// A canonical projection of one session with `messages` messages.
    fn canonical(dir: &tempfile::TempDir, messages: i64) -> std::path::PathBuf {
        use rosetta_core::IngestOp;
        use rosetta_core::rows::{
            MessageKind, MessageRow, RuntimeRow, SessionRole, SessionRow, StreamState,
        };
        let path = dir.path().join("projection.sqlite");
        let mut store = rosetta_store::Store::open(&path).unwrap();
        let mut ops = vec![
            IngestOp::Runtime(RuntimeRow {
                id: "rt1".into(),
                kind: "codex".into(),
                data_root: "/agent".into(),
                enabled: true,
                account: None,
                config: None,
                skills: None,
                versions_seen: None,
                discovered_at: 1,
                label: None,
                provenance: Default::default(),
            }),
            IngestOp::SessionMeta(SessionRow {
                id: "s1".into(),
                native_session_id: "s1".into(),
                runtime_id: "rt1".into(),
                project_id: None,
                cwd: None,
                parent_session_id: None,
                delegation: None,
                root_session_id: "s1".into(),
                role: SessionRole::Main,
                title: None,
                summary: None,
                started_at: 1,
                updated_at: 2,
                activity: None,
                stream_state: StreamState::Indexed,
            }),
        ];
        for ordinal in 0..messages {
            ops.extend(IngestOp::project_message(MessageRow {
                timeline_id: format!("m{ordinal}"),
                session_id: "s1".into(),
                ordinal,
                kind: MessageKind::Agent,
                subtype: None,
                uuid: None,
                parent_uuid: None,
                ts: Some(1_000 + ordinal),
                model: None,
                effort: None,
                content: Some(format!("alpha reply number {ordinal} beta")),
                tool: None,
                attachments: Vec::new(),
                citations: Vec::new(),
                group: None,
                response: None,
                block_index: None,
                branch_tool_id: None,
                usage: None,
                agent_version: None,
                src_cursor: None,
                src_offset: None,
            }));
        }
        store
            .apply(&rosetta_store::Batch {
                ops,
                ..rosetta_store::Batch::default()
            })
            .unwrap();
        path
    }

    /// Build a private generation of the projection at `path` into `dir`.
    fn build(
        dir: &tempfile::TempDir,
        path: &Path,
        stop: &AtomicBool,
    ) -> (Result<u64, SearchError>, Connection) {
        let (canonical, state) = canonical_snapshot(path).unwrap();
        let mut conn = Connection::open(dir.path().join("private.sqlite")).unwrap();
        let built = finish_private_generation(
            &mut conn,
            &state,
            &canonical,
            path,
            stop,
            &crate::progress::BuildProgress::default(),
        );
        (built, conn)
    }

    #[test]
    fn a_build_whose_stop_is_raised_neither_commits_nor_checks_its_generation() {
        // Fewer documents than the visit's own stop check counts: the stop is
        // seen only after the last one. The commit and the check that follow
        // each take time in proportion to the generation, and a store's
        // delete and the daemon's stop wait for this build to end.
        let dir = tempfile::TempDir::new().unwrap();
        let path = canonical(&dir, 10);
        let (built, conn) = build(&dir, &path, &AtomicBool::new(true));
        let error = built.unwrap_err();
        assert!(error.to_string().contains("interrupted"), "{error}");
        let states: i64 = conn
            .query_row("SELECT count(*) FROM search_state", [], |row| row.get(0))
            .unwrap();
        assert_eq!(states, 0, "an interrupted build records no search state");
    }

    #[test]
    fn a_build_committed_in_parts_holds_every_document_and_passes_its_check() {
        let dir = tempfile::TempDir::new().unwrap();
        let messages = 2 * COMMIT_EVERY_DOCUMENTS as i64 + 3;
        let path = canonical(&dir, messages);
        let (built, conn) = build(&dir, &path, &AtomicBool::new(false));
        assert_eq!(built.unwrap(), messages as u64);
        let count = |sql: &str| -> i64 { conn.query_row(sql, [], |row| row.get(0)).unwrap() };
        assert_eq!(count("SELECT count(*) FROM search_document"), messages);
        assert_eq!(count("SELECT count(*) FROM message_fts"), messages);
        assert_eq!(count("SELECT count(*) FROM search_state"), 1);
        assert_eq!(
            count("SELECT count(*) FROM message_fts WHERE message_fts MATCH 'reply'"),
            messages
        );
        let autocommit = conn.is_autocommit();
        assert!(autocommit, "the build leaves no transaction open");
        validate_private_generation(&conn).unwrap();
    }

    #[test]
    fn a_statement_under_way_ends_once_the_stop_is_raised() {
        // Two billion rows: minutes of work for one statement, which ends at
        // once only if the raised stop interrupts it.
        let conn = Connection::open_in_memory().unwrap();
        let stop = AtomicBool::new(false);
        let started = Instant::now();
        let counted = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                stop.store(true, Ordering::SeqCst);
            });
            interrupted_on_stop(&conn.get_interrupt_handle(), &stop, || {
                conn.query_row(
                    "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n LIMIT 2000000000)
                     SELECT count(*) FROM n",
                    [],
                    |row| row.get::<_, i64>(0),
                )
            })
        });
        let error = counted.unwrap_err();
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted),
            "{error}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_watcher_with_no_stop_leaves_the_build_alone() {
        let conn = Connection::open_in_memory().unwrap();
        let sql = "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n LIMIT 200000)
                   SELECT count(*) FROM n";
        let stop = AtomicBool::new(false);
        let counted = interrupted_on_stop(&conn.get_interrupt_handle(), &stop, || {
            conn.query_row(sql, [], |row| row.get::<_, i64>(0))
        });
        assert_eq!(counted.unwrap(), 200_000);
    }

    #[test]
    fn a_generation_is_synced_unless_the_stop_is_raised() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("private.sqlite");
        std::fs::write(&path, b"generation").unwrap();
        synced_unless_stopped(&path, &AtomicBool::new(false)).unwrap();
        let error = synced_unless_stopped(&path, &AtomicBool::new(true)).unwrap_err();
        assert!(error.to_string().contains("interrupted"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), b"generation");
    }
}
