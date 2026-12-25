//! `rosettad serve` — the daemon: watch-style live ingest on the main
//! thread, the L3 HTTP/WS transport on a tokio runtime, and the hot tier
//! between them. The topology keeps every iron rule intact: the single
//! synchronous writer owns the store on this thread; async lives only in
//! the server; the hub absorbs drained effects strictly after commit.
//!
//! The transport binds FIRST — `/api/status` answers from process start and
//! carries the cold-start meters, so the app is never met by a refused
//! connection. Consent gates all reading: discovery fills the roll-call
//! board, and a runtime is ingested only if it was enrolled on an earlier
//! run (the projection's `enabled` flags), named on the command line, or
//! chosen in the app while the daemon waits. On a normal first run,
//! source-free metadata enters a named canonical RAM projection immediately;
//! closed sources stream in behind the Pending barrier, reconciled runtimes
//! are admitted in completion order, and the read router switches to the
//! validated disk copy at the durability barrier.
//! Existing/resumable projections and metadata-audit mode retain the sliced
//! `ColdEngine`: metadata effects drain between passes, watcher hints and
//! boosts can reorder its lanes, and scoped row effects serve only sessions
//! readers currently hold open.
//!
//! The work is in two halves. This module is the daemon's: the flags, the
//! enrollment record, the access policy, the one hub and the transport. The
//! store's half, from the projection lock to the last closing line, is
//! [`engine`], which this module starts once for its one store.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::ingestion_control::ColdControl;
use crate::stores::engine;
use rosetta_capture::{NotifyEvents, SourceWake};

/// A Windows supervisor cannot deliver Unix SIGINT. It opts into a private
/// pipe and closes its write end on shutdown (also closed on parent exit).
/// Only serve owns that pipe. Interactive invocations retain Ctrl+C.
async fn stop_requested() -> std::io::Result<()> {
    if rosetta_admission::managed() {
        // The capacity channel owns stdin, including the explicit supervised
        // drain command on Windows. There must never be a second reader.
        tokio::select! {
            _ = async {
                while !crate::admission::stopping() {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            } => return Ok(()),
            signal = tokio::signal::ctrl_c() => return signal,
        }
    }
    #[cfg(windows)]
    if std::env::var_os("ROSETTAD_STOP_ON_STDIN_EOF").as_deref() == Some(std::ffi::OsStr::new("1"))
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        // A blocking task in the runtime would keep it alive after Ctrl+C.
        if let Err(error) = std::thread::Builder::new()
            .name("rosetta-host".into())
            .spawn(move || {
                let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
                let _ = tx.send(());
            })
        {
            // An unmonitored child could outlive its owner. Drain immediately.
            eprintln!("cannot monitor supervisor pipe: {error}");
            return Ok(());
        }
        tokio::select! {
            _ = rx => return Ok(()),
            signal = tokio::signal::ctrl_c() => return signal,
        }
    }
    tokio::signal::ctrl_c().await
}

#[cfg(test)]
mod command_stage_tests;
pub(crate) mod commands;
pub(crate) mod control;
mod daemon;
#[cfg(test)]
mod inprocess;
pub(crate) mod named;
mod resume;
#[cfg(test)]
mod resume_kill_tests;
pub(crate) mod turn;
use rosetta_pipeline::{
    IngestOptions, Instrument, InstrumentSnapshot, LiveOptions, LiveRunner, Metric, PipelineError,
    RebuildOptions, SessionFile, SliceBudget, meta_ingest_inventory_into,
    rebuild_runtime_with_options,
};
use rosetta_search::{Fts5SearchWorker, Fts5SidecarSearch, SearchBackend, SearchReadiness};
use rosetta_server::{
    AppState, DaemonHealth, EnrolledRuntimes, Hub, HubConfig, IngestCounterSource, IngestCounters,
    ProjectionReader, RuntimeIdentity, RuntimeTick, router,
};
use rosetta_store::{Store, queries};

use crate::cold_stage::{ColdEnrollment, ColdGeneration, ServeColdStage};
use crate::engine::{BackfillRuntime, absorb_effects, acknowledge_search, now_ms};
use crate::enroll::{Enrollment, RuntimeTarget, discovered_by_kind, runtime_name};
use crate::runtime_ledger::{ledger_dir, note_unread, open_runtime_ledger};
use crate::{
    AppliedColdRuntime, ColdCaptureRequest, Flags, identity_name, install_rebuilt_projection,
    ledger_root, make_single_file, parse_flags, record_fresh_failures, registry, selected,
    unreadable,
};

const DEFAULT_ADDR: &str = "127.0.0.1:4640";
pub(crate) const CONSENT_POLL: Duration = Duration::from_millis(200);

#[cfg(test)]
#[path = "serve_tests.rs"]
mod tests;

/// The consented targets a serve mode iterates, in target order.
pub(crate) fn consented_targets<'a>(
    targets: &'a [RuntimeTarget],
    consented: &'a BTreeSet<String>,
) -> impl Iterator<Item = &'a RuntimeTarget> + 'a {
    targets
        .iter()
        .filter(move |target| consented.contains(target.id()))
}

/// Map a resumed generation's consent onto this start's targets: its
/// discovered kinds go to those kinds' discovered targets, its enrolled
/// runtimes to the file's entries of the same id.
///
/// A generation is durable evidence, never standing consent. With an
/// `--enroll` file this start, one it holds that the file no longer consents
/// is DROPPED from the resume — the daemon starts, ingests everything still
/// consented, and says on stdout what it left behind. Un-consenting
/// mid-backfill is an ordinary user action (and retiring a persona an ordinary
/// supervisor one); a daemon that refuses to start until a human runs
/// `rosettad rebuild` would strand every other runtime over one revocation.
/// The staged evidence itself is never touched: it publishes with the ledger
/// and `rosettad rebuild` still recovers it, so the drop costs rows, not bytes.
///
/// `file` says whether this start has a record (an `--enroll` file, or a
/// record of stores): the record, not the generation, is then what consents.
///
/// Returns the generation's ids that this start resumes, and one printable
/// notice per dropped runtime.
pub(crate) fn generation_consent(
    generation: &ColdGeneration,
    targets: &[RuntimeTarget],
    file: bool,
    consented: &BTreeSet<String>,
) -> Result<(BTreeSet<String>, Vec<String>), String> {
    let by_kind = discovered_by_kind(targets);
    let mut resumed = BTreeSet::new();
    let mut dropped = Vec::new();
    let dropped_notice = |name: String, reason: &str| {
        format!(
            "{name}: {reason}; dropped from the resumed cold generation — its staged evidence stays in the ledger (`rosettad rebuild` recovers it)"
        )
    };
    for kind in &generation.enabled_agents {
        let target = by_kind.get(kind.as_str());
        if file && !target.is_some_and(|target| consented.contains(target.id())) {
            dropped.push(dropped_notice(
                runtime_name(kind, None, None),
                "this start's --enroll file no longer consents it",
            ));
            continue;
        }
        match target {
            Some(target) => {
                resumed.insert(target.id().to_string());
            }
            None => {
                return Err(format!(
                    "cold generation names unavailable adapters: {kind}"
                ));
            }
        }
    }
    for runtime in generation.enrolled_runtimes() {
        // Enrolled runtimes are consented by construction, so "consented this
        // start" is exactly "named by this start's file".
        if !consented.contains(&runtime.id) {
            dropped.push(dropped_notice(
                runtime_name(&runtime.kind, None, Some(&runtime.data_root)),
                "this start's --enroll file no longer names it",
            ));
            continue;
        }
        resumed.insert(runtime.id.clone());
    }
    Ok((resumed, dropped))
}

/// With an `--enroll` file the projection's `enabled` flags are a PROJECTION
/// of the file, not a second consent source, so re-derive every persisted row
/// from this start's consent — in both directions. Retiring matters because
/// `/api/runtimes` and the roll call must not advertise consent nobody is
/// acting on; re-enabling matters because the identity upsert deliberately
/// never resets the flag (re-discovery must not revoke a user's choice), so a
/// row retired by an earlier start would otherwise read disabled forever while
/// its runtime was being watched. Rows are retired, never purged: everything
/// under them stays public.
pub(crate) fn apply_file_consent(
    store: &mut Store,
    hub: &Hub,
    persisted_rows: &[rosetta_core::rows::RuntimeRow],
    consented: &BTreeSet<String>,
    opts: &IngestOptions,
) -> Result<(), String> {
    let mut changed = 0_usize;
    for runtime in persisted_rows {
        // A runtime whose source takes in only chosen sessions is read, but
        // its flag never says the whole root was consented (`named`).
        let enabled = consented.contains(&runtime.id) && named::persists_enabled(opts, &runtime.id);
        if store
            .set_runtime_enabled(&runtime.id, enabled)
            .map_err(|error| format!("re-deriving consent for {}: {error:?}", runtime.id))?
        {
            changed += 1;
        }
    }
    if changed != 0 {
        // The mirror was warmed before consent was known; publish the diffs so
        // the routes that read it answer from this start's truth.
        absorb_effects(store, hub)?;
    }
    Ok(())
}

/// A live meter over the pipeline's always-on atomic counters: the status
/// endpoint reads deltas since `baseline` while the writer thread is blocked
/// inside a backfill call.
pub(crate) fn counter_source(
    instrument: &Arc<Instrument>,
    baseline: InstrumentSnapshot,
) -> IngestCounterSource {
    let instrument = instrument.clone();
    Arc::new(move || {
        let delta = instrument.snapshot().delta_since(&baseline);
        IngestCounters {
            files_skimmed: delta.get(Metric::FilesSkimmed),
            bytes_read: delta.get(Metric::PayloadBytes),
            sessions_discovered: delta.get(Metric::SessionsDiscovered),
            records: delta.get(Metric::RecordsFramed),
        }
    })
}

/// Give the first detached generation a clean I/O window after canonical
/// publication. HTTP remains live and source watchers are already armed, so
/// agent writes queue as hints while the disposable index builds. A failed
/// search projection never blocks canonical live ingest.
pub(crate) fn await_initial_search(
    store: &mut Store,
    search: &Fts5SidecarSearch,
    worker: &Fts5SearchWorker,
    stop: &AtomicBool,
) -> Result<(), String> {
    worker.wake();
    while !stop.load(Ordering::SeqCst) {
        acknowledge_search(store, worker)?;
        if matches!(
            search.state().readiness,
            SearchReadiness::Ready | SearchReadiness::Failed
        ) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

pub(crate) fn cmd_serve(args: &[String]) -> Result<(), String> {
    // Milestone base for the sweep harness: every `milestone:` line below
    // reports seconds since this instant, and `clock: wall_ms=` anchors it
    // to the wall clock (measurement only).
    let clock = crate::ingest_metrics::ServeClock::now();
    let flags = parse_flags(args)?;
    clock.announce(flags.json);
    serve(flags, clock.started())
}

/// [`cmd_serve`] with its flags parsed. In-crate tests call it directly to
/// set the hidden knobs no flag spells (a walk probe, the chunk bound).
///
/// The daemon's half: what the flags, the record and the access policy say,
/// the one hub, and the transport. The store's half, from the projection lock
/// to the last closing line, is [`engine::run`].
pub(crate) fn serve(flags: Flags, started: Instant) -> Result<(), String> {
    let db = flags.db.clone().ok_or("serve needs --db PATH")?;
    // Both single-store and format-2 service pass through here, before
    // discovery, startup recovery, database creation and listener readiness.
    flags.configure_scratch(&db)?;
    crate::prices::load(&db);
    // The starter-slice budget is the tunable under sweep: unset = the
    // blessed default, `--slice-budget 0` = whole files, anything else = a
    // byte target with the default record floor.
    let slice_budget = match flags.slice_budget {
        None => Some(SliceBudget::STARTER),
        Some(0) => None,
        Some(max_bytes) => Some(SliceBudget {
            max_bytes,
            min_records: SliceBudget::STARTER.min_records,
        }),
    };
    let addr: SocketAddr = flags
        .addr
        .clone()
        .unwrap_or_else(|| DEFAULT_ADDR.to_string())
        .parse()
        .map_err(|error| format!("bad --addr: {error}"))?;
    let live = LiveOptions::default();
    let instrument = Arc::new(Instrument::new());
    let adapters = selected(&flags)?;
    // The supervisor's file is validated before anything binds or reads: a
    // bad entry is a startup refusal the supervisor sees at once. Either
    // format: a format-1 file is one store, the home store.
    let record = flags
        .enroll
        .as_deref()
        .map(|path| crate::stores::load(path, &registry(), &flags.home))
        .transpose()?;
    for warning in record.iter().flat_map(|record| &record.warnings) {
        eprintln!("{warning}");
    }
    // So are the access policy's secret files (docs/AUTH.md). Read once:
    // the supervisor may delete them after the ready event.
    let auth = Arc::new(crate::auth_files::load_policy(&flags)?);
    // The export door's root (RO-32), admitted before anything binds: a
    // missing or non-directory root is a startup refusal, never a 500 later.
    let export_root = flags
        .export_root
        .as_deref()
        .map(rosetta_server::ExportRoot::new)
        .transpose()?;
    let (enrollment, record) = match record {
        Some(record) if record.format1.is_none() => (None, Some(record)),
        Some(record) => (record.format1, None),
        None => (None, None),
    };
    if let Some(record) = record {
        // A record of stores: one engine per store behind one transport.
        return daemon::serve_stores(daemon::Daemon {
            flags,
            started,
            db,
            record,
            addr,
            live,
            slice_budget,
            auth,
            export_root,
        });
    }
    let opts = Enrollment::ingest_options(enrollment.as_ref());
    let enrolled_presentation = Arc::new(EnrolledRuntimes::new(
        enrollment
            .iter()
            .flat_map(|enrollment| enrollment.presentation()),
    ));
    // The daemon's one hub. The engine warms its mirror from the standing
    // projection and feeds it every commit; the transport's routes read it.
    let hub = Arc::new(Hub::new(HubConfig::default(), now_ms() as u64));
    let mut transport = ServeTransport {
        flags: &flags,
        db: &db,
        addr,
        hub: hub.clone(),
        auth,
        enrolled: enrolled_presentation,
        export_root,
        running: None,
    };
    engine::run(
        engine::EngineSpec {
            name: engine::HOME_STORE,
            flags: &flags,
            db: db.clone(),
            adapters,
            enrollment,
            opts,
            live,
            instrument,
            slice_budget,
            started,
            sources: None,
            turns: None,
            memory: true,
        },
        &hub,
        &mut transport,
    )
}

/// The daemon's transport, over one store's parts: the async runtime, the
/// listener, the stop signal, the router, the announcement and the ready
/// line. It comes up when the engine says its parts are ready, before any
/// ingest work: `/api/status` answers from then on.
struct ServeTransport<'a> {
    flags: &'a Flags,
    /// The daemon's `--db`, which the announcement names.
    db: &'a Path,
    addr: SocketAddr,
    hub: Arc<Hub>,
    auth: Arc<rosetta_server::AuthPolicy>,
    enrolled: Arc<EnrolledRuntimes>,
    export_root: Option<rosetta_server::ExportRoot>,
    running: Option<Running>,
}

/// A started transport. Closing it drops these in field order: the
/// announcement file is removed, the server's task is let go, its shutdown
/// channel closes, and the async runtime shuts down.
struct Running {
    _announcement: Option<crate::announce::AnnounceGuard>,
    server: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
    shutdown: tokio::sync::watch::Sender<bool>,
    runtime: tokio::runtime::Runtime,
}

impl engine::Transport for ServeTransport<'_> {
    fn start(&mut self, parts: &engine::EngineParts) -> Result<(), String> {
        let addr = self.addr;
        let tokio_runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("starting async runtime: {error}"))?;
        let listener = tokio_runtime
            .block_on(tokio::net::TcpListener::bind(addr))
            .map_err(|error| format!("binding {addr}: {error}"))?;
        let local = listener
            .local_addr()
            .map_err(|error| format!("reading bound address: {error}"))?;

        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        {
            // The first ctrl-c lets the writer finish its current commit.
            let stop = parts.stop.clone();
            let cancel = parts.cancel.clone();
            tokio_runtime.spawn(async move {
                if stop_requested().await.is_ok() {
                    stop.store(true, Ordering::SeqCst);
                    if let Some(cancel) = &cancel {
                        cancel.store(true, Ordering::SeqCst);
                    }
                    eprintln!(
                        "stopping — finishing the current commit; ctrl-c again to force quit"
                    );
                }
                if tokio::signal::ctrl_c().await.is_ok() {
                    std::process::exit(130);
                }
            });
        }
        let mut state = AppState::with_search(
            self.hub.clone(),
            parts.db.clone(),
            Arc::new(parts.search.clone()),
        )
        .with_projection(parts.projection.clone())
        .with_daemon_health(parts.health.clone())
        .with_consent(parts.consent.clone())
        .with_enrolled(self.enrolled.clone())
        .with_auth(self.auth.clone())
        .with_raw_commands(parts.commands.clone())
        .with_session_sources(Arc::new(crate::session_sources::RootRosters::new(
            registry(),
            self.flags.home.clone(),
        )))
        .with_session_context(Arc::new(crate::session_context::SessionContexts::new(
            registry(),
            self.flags.home.clone(),
        )));
        if let Some(boost) = &parts.boost {
            state = state.with_boost(boost.clone());
        }
        if let Some(root) = self.export_root.take() {
            state = state.with_export_root(root);
        }
        // The store routes are answered by the daemon's control, set after
        // the last builder: a daemon of one store lists its one store in
        // format 1 with the sources its engine reads.
        let home =
            crate::stores::set::Stores::home(self.db, self.hub.clone(), parts.reading.clone());
        home.serve(
            engine::HOME_STORE,
            crate::stores::set::Served {
                projection: parts.projection.clone(),
                search: state.search.clone(),
                health: Some(parts.health.clone()),
                footprint: Some(parts.footprint.clone()),
            },
        );
        state.control = Some(Arc::new(home));
        let server = tokio_runtime.spawn({
            let router = router(state);
            async move {
                axum::serve(listener, router)
                    .with_graceful_shutdown(async move {
                        let _ = shutdown_rx.wait_for(|stopped| *stopped).await;
                    })
                    .await
            }
        });
        // Announce before the ready line, so a parent that relays the origin can
        // also point siblings at the file. The guard lives until the engine
        // closes the transport: every return and unwind removes the file.
        let announcement = announce_ready(self.flags, self.db, local, &self.auth, parts.warmed)?;
        self.running = Some(Running {
            _announcement: announcement,
            server: Some(server),
            shutdown: shutdown_tx,
            runtime: tokio_runtime,
        });
        Ok(())
    }

    fn stop(&mut self) -> Result<(), String> {
        let Some(running) = &mut self.running else {
            return Ok(());
        };
        let _ = running.shutdown.send(true);
        let Some(server) = running.server.take() else {
            return Ok(());
        };
        match running.runtime.block_on(server) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(format!("server: {error}")),
            Err(error) => Err(format!("server task: {error}")),
        }
    }

    fn close(&mut self) {
        self.running = None;
    }
}

/// Announce the daemon (with `--announce`) and print its ONE ready line: the
/// JSON event, or the human line with the mirror rows `warmed`. The guard
/// removes the announcement when it drops.
fn announce_ready(
    flags: &Flags,
    db: &Path,
    local: SocketAddr,
    auth: &rosetta_server::AuthPolicy,
    warmed: usize,
) -> Result<Option<crate::announce::AnnounceGuard>, String> {
    let announcement = if flags.announce {
        let dir = flags
            .announce_dir
            .clone()
            .or_else(crate::announce::default_dir)
            .ok_or("--announce needs --announce-dir DIR: no home directory to derive one")?;
        let db = std::path::absolute(db).map_err(|error| format!("resolving --db: {error}"))?;
        Some(crate::announce::announce(
            &dir,
            &crate::announce::Announcement {
                schema: crate::announce::ANNOUNCEMENT_SCHEMA.into(),
                origin: format!("http://{local}"),
                pid: std::process::id(),
                protocol_version: rosetta_server::PROTOCOL_VERSION,
                db,
                started_at: now_ms(),
            },
        )?)
    } else {
        None
    };
    if flags.json {
        let mut ready = serde_json::json!({
            "event": "ready", "origin": format!("http://{local}"),
            "protocol_version": rosetta_server::PROTOCOL_VERSION,
            // Which access modes are on — never the secrets themselves.
            "auth": {
                "bearer": auth.bearer_required(),
                "grants": auth.grants_enabled(),
                "origins": auth.extra_origins(),
            },
        });
        if flags.scratch_root.is_some() {
            // Acknowledge only this binding. Never put a local path or an
            // unimplemented capacity/lease protocol on the ready line.
            ready["capture_scratch"] = serde_json::json!(1);
        }
        if flags.capacity_stdio {
            let (version, source) = crate::admission::sqlite_build()
                .ok_or("missing managed SQLite build verification")?;
            ready["vault_capacity"] = serde_json::json!(1);
            ready["sqlite_version"] = serde_json::json!(version);
            ready["sqlite_source_id"] = serde_json::json!(source);
        }
        if let Some(guard) = &announcement {
            ready["announce"] = serde_json::Value::from(guard.path().display().to_string());
        }
        println!("{ready}");
    } else {
        let access = match (auth.bearer_required(), auth.grants_enabled()) {
            (false, _) => "open on its listener",
            (true, false) => "bearer required",
            (true, true) => "bearer required, grants accepted",
        };
        println!("serving http://{local} — {warmed} mirror rows warm, {access} (ctrl-c to stop)");
    }
    Ok(announcement)
}

#[allow(clippy::too_many_arguments)]
fn run_resumed_fresh_serve(
    flags: &Flags,
    db: &Path,
    targets: &[RuntimeTarget],
    consented: &BTreeSet<String>,
    generation_consented: &BTreeSet<String>,
    opts: &IngestOptions,
    live: &LiveOptions,
    instrument: &Arc<Instrument>,
    mut store: Store,
    temp: tempfile::TempPath,
    ledger_stage: ServeColdStage,
    projection_reader: &Arc<ProjectionReader>,
    health: &Arc<DaemonHealth>,
    hub: &Arc<Hub>,
    search_worker: &Fts5SearchWorker,
    search: &Fts5SidecarSearch,
    stop: &Arc<AtomicBool>,
    started: Instant,
    control: &ColdControl,
    retain_view: bool,
    turn: &turn::Turn,
    reselects: Option<&crate::stores::reselect::Inbox>,
) -> Result<(Store, u64), String> {
    let cold_cancel = control.cancel();
    let restoring_hub = Hub::new(HubConfig::default(), now_ms() as u64);
    let public_hub = hub;
    let hub = if retain_view {
        &restoring_hub
    } else {
        public_hub
    };
    store.observe_meta_effects();
    let wake = SourceWake::default();
    let stage_root = ledger_stage.path().to_path_buf();
    // Publication needs every source at a terminal generation, so a source
    // caught mid-append, or lost after part of it was read, ends where its
    // file stopped here too, and an unclean one activates, exactly as on a
    // fresh build's closed walk; the live runner lands the rest.
    let cold_opts = IngestOptions {
        starter_budget: None,
        audit_files_per_run: 0,
        private_build: true,
        cancel: Some(cold_cancel.clone()),
        ..opts.clone()
    };
    let mut events = BTreeMap::new();
    let mut applied = Vec::new();
    let mut failures = Vec::new();
    let mut handled = BTreeSet::new();
    // This build writes into the RAM generation readers target, but its rows
    // are final only after the global reconciliation and finalization below.
    let mut withheld = resume::WithheldReadiness::default();
    let mut done = Vec::new();
    let board = Arc::new(rosetta_server::ProgressBoard::new());
    let status_board = board.clone();
    health.ingest_project_source(Arc::new(move || status_board.snapshot()));
    // Every session this attempt has not opened before waits for its
    // publication, across a launch or in process after a pause alike.
    for target in consented_targets(targets, consented) {
        health.ingest_admission_course(target.id(), rosetta_server::AdmissionCourse::AtPublication);
    }

    let mut remaining = consented_targets(targets, consented).peekable();
    while let Some(target) = remaining.next() {
        let adapter = target.adapter;
        let name = target.name();
        handled.insert(target.id().to_string());
        if !target.active() {
            return Err(format!(
                "cannot resume {name} cold generation: data root {} is unavailable",
                target.root.display()
            ));
        }
        if cold_cancel.load(Ordering::SeqCst) {
            return Err("cold resume cancelled before runtime replay".to_string());
        }

        // Watch before touching either recovery evidence or today's inventory.
        // Hints queue while sealed generations rebuild into the fresh RAM view.
        let watcher = NotifyEvents::watch_with_wake(&target.root, &wake)
            .map_err(|error| error.to_string())?;
        let runtime = named::persisted_runtime(target, opts);
        let ledger_dir = ledger_dir(&stage_root, &runtime);
        let baseline = instrument.snapshot();
        health.ingest_stream(&runtime.id, counter_source(instrument, baseline));
        health.ingest_phase(rosetta_server::IngestPhase::Restoring);

        let (unsealed, restored_prefixes) = if has_ledger_segments(&ledger_dir)? {
            let report = rebuild_runtime_with_options(
                adapter,
                &runtime,
                &ledger_dir,
                &mut store,
                instrument,
                RebuildOptions {
                    flush_reconciliation: false,
                    cancel: Some(cold_cancel.clone()),
                    withhold_session_health: true,
                    restore_prefixes: true,
                    ..RebuildOptions::default()
                },
            )
            .map_err(|error| format!("replaying {name} staged ledger: {error}"))?;
            note_unread(&name, &report);
            withheld.replayed(report.session_health);
            if report.torn_segments != 0 {
                println!(
                    "{name}: recovered {} sealed ledger segments ({} torn tail ignored)",
                    report.segments, report.torn_segments
                );
            } else {
                println!(
                    "{name}: recovered {} sealed ledger segments",
                    report.segments
                );
            }
            (report.unsealed_sources, report.restored_prefixes)
        } else {
            Default::default()
        };

        // Current bounded metadata settles the roster after replay; each
        // raw-only source is then fenced against it, or closed if it is gone.
        let mut ledger = open_runtime_ledger(&stage_root, &runtime)?
            .with_codec(flags.cold_ledger_codec)
            .defer_sync_until_flush()
            .into_async_bounded(crate::runtime_ledger::COLD_LEDGER_QUEUE_BYTES);
        health.ingest_skim(
            &runtime.id,
            counter_source(instrument, instrument.snapshot()),
        );
        let (mut meta, mut roster) = meta_ingest_inventory_into(
            adapter,
            &runtime,
            &target.root,
            &mut store,
            &target.census.inventory,
            target.census.walk_truncated,
            &cold_opts,
            instrument,
            Some(&mut ledger),
        )
        .map_err(|error| format!("{name} resume metadata: {error}"))?;
        for note in meta.selection_notes(&name) {
            eprintln!("{note}");
        }
        let missing = resume::settle_interrupted_sources(
            &name,
            adapter,
            &runtime,
            &ledger_dir,
            &mut store,
            &mut ledger,
            &unsealed,
            &roster,
            &meta,
            &cold_opts,
            instrument,
            &mut withheld,
        )?;

        // Replayed and current metadata must reach the public mirror before
        // the first-pass stamp; payload catch-up may still take a long time.
        absorb_effects(&mut store, hub)?;
        health.ingest_skim_done(&runtime.id, meta.sessions as u64, meta.files_skimmed as u64);
        let ownership = queries::session_list(store.conn(), None, i64::MAX)
            .map_err(|error| format!("reading resumed progress ownership: {error}"))?
            .into_iter()
            .map(|session| (session.id, session.project_id))
            .collect();
        let mut observed_opts = cold_opts.clone();
        observed_opts.progress = Some(crate::cold_progress::ColdProgress::observe(
            &runtime.id,
            &roster,
            &ownership,
            board.clone(),
            health.clone(),
            false,
        ));
        if !retain_view && remaining.peek().is_none() {
            health.ingest_metadata_ready(now_ms());
        }
        health.ingest_stream(
            &runtime.id,
            counter_source(instrument, instrument.snapshot()),
        );
        let mut stream = restored_prefixes
            .catch_up(
                adapter,
                &runtime,
                &target.root,
                &mut roster,
                &mut store,
                &observed_opts,
                instrument,
                &mut ledger,
                withheld.caught_up(),
            )
            .map_err(|error| format!("{name} resume source catch-up: {error}"))?;
        stream.files_missing += missing;
        let refused = failures.len();
        let tolerated = record_fresh_failures(
            &name,
            target.census.walk_truncated,
            &meta,
            &stream,
            &mut failures,
        );
        if let Some(line) = tolerated.filter(|_| failures.len() == refused) {
            println!("{line}");
        }
        unreadable::say(&name, unreadable::of(&meta, &stream));
        meta.admission_sources
            .observe_unreadable(&stream.unreadable);
        instrument
            .ledger_write(&mut ledger, |ledger| ledger.flush())
            .map_err(|error| error.to_string())?;
        absorb_effects(&mut store, hub)?;
        let session_ids = queries::session_list(store.conn(), None, i64::MAX)
            .map_err(|error| format!("reading {name} resumed sessions: {error}"))?
            .into_iter()
            .filter(|session| session.runtime_id == runtime.id)
            .map(|session| session.id)
            .collect::<Vec<_>>();
        named::invalidate(hub, session_ids.iter().map(String::as_str), now_ms());
        // Done on the board only once public, which is at publication here.
        done.extend(
            session_ids
                .into_iter()
                .map(|id| (ownership.get(&id).cloned().flatten(), id)),
        );
        health.ingest_done(&runtime.id, stream.payload_bytes, stream.records);
        events.insert(runtime.id.clone(), watcher);
        applied.push(AppliedColdRuntime {
            adapter,
            runtime,
            identity: target.identity(),
            root: target.root.clone(),
            roster,
            ledger: Some(ledger),
            admission_sources: meta.admission_sources,
            // Replay and the resumed backfill leave the cursor rows as the
            // only evidence; the first poll reads them.
            poll_evidence: Default::default(),
        });
    }

    // Every runtime this start RESUMES must have been handled above.
    // `generation_consent` has already removed the ones an `--enroll` file
    // no longer consents, so a miss here is a kind the selection dropped.
    let unavailable = generation_consented
        .difference(&handled)
        .filter_map(|id| targets.iter().find(|target| target.id() == id))
        .map(RuntimeTarget::name)
        .collect::<Vec<_>>();
    if !unavailable.is_empty() {
        return Err(format!(
            "cold generation names unavailable adapters: {}",
            unavailable.join(", ")
        ));
    }
    if !failures.is_empty() {
        return Err(failures.join("; "));
    }
    if applied.is_empty() {
        return Err("nothing to resume: cold generation has no enrolled runtimes".to_string());
    }

    instrument
        .flush_bulk_reconciliation(&mut store)
        .map_err(|error| format!("reconciling resumed projection: {error}"))?;
    for output in &mut applied {
        drop(output.ledger.take());
    }
    let mut store = publish_fresh_ram_projection(
        store,
        temp,
        db,
        ledger_stage,
        projection_reader,
        instrument,
        health,
        control,
        stop,
        Some(withheld),
    )?;
    for (project, session_id) in &done {
        board.session_done(project.as_deref(), session_id);
    }
    let hub = public_hub;
    // Lift the barrier as the fresh path does: re-read what it shaped and
    // announce a library it withheld (RO-35), then re-read the rest.
    named::reveal_pending(hub, store.conn()).map_err(|error| error.to_string())?;
    named::rewarm(hub, store.conn()).map_err(|error| error.to_string())?;
    // A build writes its hour rows in one pass that names no session.
    hub.usage_moved_all();
    health.ingest_metadata_ready(now_ms());
    let sessions =
        queries::session_list(store.conn(), None, i64::MAX).map_err(|error| error.to_string())?;
    named::invalidate(hub, sessions.iter().map(|row| row.id.as_str()), now_ms());
    control.succeeded()?;
    println!(
        "milestone: canonical-ready elapsed_s={:.2}{}",
        started.elapsed().as_secs_f64(),
        named::milestone_tail(),
    );
    // Published: the next store's build may read.
    turn.release();
    crate::ingest_metrics::after_canonical_ready(started, instrument);
    // The detached build's first outcome prints without anything waiting.
    crate::ingest_metrics::observe_first_search(started, search_worker.first_sync());
    // Before any runner writes: old members and caches nothing names go.
    search_worker.wake();
    crate::image_renditions::prune_after_publication(store.conn(), db);

    let public_ledgers = ledger_root(flags, db);
    let mut runners = Vec::with_capacity(applied.len());
    for output in applied {
        let watcher = events
            .remove(&output.runtime.id)
            .ok_or_else(|| format!("lost {} resume watcher", identity_name(&output.identity)))?;
        let ledger = open_runtime_ledger(&public_ledgers, &output.runtime)?;
        let runner = LiveRunner::resume_from_roster(
            output.adapter,
            output.runtime,
            output.root,
            Box::new(watcher),
            output.roster,
            opts.clone(),
            live.clone(),
            Some(ledger),
        )
        .with_poll_evidence(output.poll_evidence)
        .with_admission_sources(output.admission_sources);
        runners.push((output.identity, runner));
    }
    let absorbed = drive_live_runners(
        flags,
        &mut store,
        &mut runners,
        &wake,
        live.tick,
        instrument,
        health,
        hub,
        search_worker,
        search,
        stop,
        reselects,
    )?;
    Ok((store, absorbed))
}

fn has_ledger_segments(path: &Path) -> Result<bool, String> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("listing ledger {}: {error}", path.display())),
    };
    for entry in entries {
        let entry = entry.map_err(|error| format!("listing ledger {}: {error}", path.display()))?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.ends_with(".rledger"))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
fn run_fresh_fast_serve(
    flags: &Flags,
    db: &std::path::Path,
    targets: &[RuntimeTarget],
    consented: &BTreeSet<String>,
    opts: &IngestOptions,
    live: &LiveOptions,
    instrument: &Arc<Instrument>,
    mut store: Store,
    temp: tempfile::TempPath,
    ledger_stage: ServeColdStage,
    projection_reader: &Arc<ProjectionReader>,
    health: &Arc<DaemonHealth>,
    hub: &Arc<Hub>,
    search_worker: &Fts5SearchWorker,
    search: &Fts5SidecarSearch,
    stop: &Arc<AtomicBool>,
    started: Instant,
    control: &ColdControl,
    turn: &turn::Turn,
    reselects: Option<&crate::stores::reselect::Inbox>,
) -> Result<(Store, u64), String> {
    let cold_cancel = control.cancel();
    store
        .use_precomputed_bulk_ordinals()
        .map_err(|error| format!("enabling precomputed cold ordinals: {error}"))?;
    store.observe_meta_effects();

    // Watch before the first skim. Source changes during the RAM build queue
    // as hints and are replayed by the live runner after durable publication.
    let wake = SourceWake::default();
    let mut events = std::collections::BTreeMap::new();
    let mut requests = Vec::new();
    let cold_opts = IngestOptions {
        cancel: Some(cold_cancel.clone()),
        ..opts.clone()
    };
    for target in consented_targets(targets, consented) {
        if !target.active() {
            continue;
        }
        if cold_cancel.load(Ordering::SeqCst) {
            return Err("stopped before cold metadata completed".into());
        }
        let watcher = NotifyEvents::watch_with_wake(&target.root, &wake)
            .map_err(|error| error.to_string())?;
        events.insert(target.id().to_string(), watcher);
        requests.push(crate::cold_stream::ColdRuntimeRequest {
            name: target.name(),
            capture: ColdCaptureRequest {
                adapter: target.adapter,
                runtime: target.runtime.clone(),
                identity: target.identity(),
                root: target.root.clone(),
                inventory: target.census.inventory.clone(),
                discovery_truncated: target.census.walk_truncated,
                admission: flags.cold_admission(target.adapter),
                ledger_root: ledger_stage.path().to_path_buf(),
                opts: cold_opts.clone(),
                write_raw_ledger: true,
                async_raw_ledger: true,
                ledger_codec: flags.cold_ledger_codec,
                instrument: Arc::new(Instrument::new()),
            },
        });
    }
    // A store of a record may hold no source, or none that is there: it
    // publishes an empty projection and serves it. A daemon of one store
    // with nothing to read stays an error, as it always was.
    if requests.is_empty() && opts.selections.is_none() {
        return Err("nothing to serve: no enrolled runtimes".to_string());
    }

    // Metadata is planned off this thread, a few runtimes at once, and made
    // public here in registry order; each runtime's producer starts the
    // moment its own metadata is public instead of after every runtime's.
    // Every producer owns one planner and ledger and streams closed sources;
    // this thread is the only canonical writer. Rows land while capture
    // continues and each runtime is admitted — folded and flipped out of
    // Pending in one step — as its producer closes, so small agents become
    // browseable while a large agent is still parsing.
    let board = Arc::new(rosetta_server::ProgressBoard::new());
    let status_board = board.clone();
    health.ingest_project_source(Arc::new(move || status_board.snapshot()));
    let mut failures = Vec::new();
    let mut applied = if requests.is_empty() {
        Vec::new()
    } else {
        crate::cold_stream::build_streamed(
            requests,
            crate::cold_stream::StreamedCold {
                flags,
                store: &mut store,
                instrument,
                hub,
                health,
                board: &board,
                stop: &cold_cancel,
                started,
            },
            &mut failures,
        )?
    };
    if !failures.is_empty() {
        return Err(failures.join("; "));
    }

    health.ingest_phase(rosetta_server::IngestPhase::Finalizing);
    drop(board);
    // Async ledger workers have overlapped almost all payload IO. One
    // pre-publication barrier now drains and fsyncs each runtime, after which
    // no staged writer survives the directory rename.
    for output in &mut applied {
        if let Some(ledger) = output.ledger.as_mut() {
            instrument
                .ledger_write(ledger, |ledger| ledger.flush())
                .map_err(|error| error.to_string())?;
        }
    }
    instrument
        .flush_bulk_reconciliation(&mut store)
        .map_err(|error| format!("reconciling whole projection: {error}"))?;
    for output in &mut applied {
        drop(output.ledger.take());
    }

    let mut store = publish_fresh_ram_projection(
        store,
        temp,
        db,
        ledger_stage,
        projection_reader,
        instrument,
        health,
        control,
        stop,
        None,
    )?;
    named::reveal_pending(hub, store.conn()).map_err(|error| error.to_string())?;
    // A build writes its hour rows in one pass that names no session.
    hub.usage_moved_all();
    control.succeeded()?;
    println!(
        "milestone: canonical-ready elapsed_s={:.2}{}",
        started.elapsed().as_secs_f64(),
        named::milestone_tail(),
    );
    // Published: the next store's build may read.
    turn.release();
    crate::ingest_metrics::after_canonical_ready(started, instrument);
    // The detached build's first outcome prints without anything waiting.
    crate::ingest_metrics::observe_first_search(started, search_worker.first_sync());
    // Before any runner writes: old members and caches nothing names go.
    search_worker.wake();
    crate::image_renditions::prune_after_publication(store.conn(), db);

    if flags.json && flags.profile {
        crate::bench::emit_profile("serve-cold", instrument);
        crate::cold_stream::emit_shared_cache_locks(projection_reader);
    }

    // Reattach live ledger handles at their public paths. Watchers and
    // rosters were armed before capture, so no source write can disappear in
    // the RAM-to-disk handoff.
    let public_ledgers = ledger_root(flags, db);
    let mut runners = Vec::with_capacity(applied.len());
    for output in applied {
        let watcher = events
            .remove(&output.runtime.id)
            .ok_or_else(|| format!("lost {} cold watcher", identity_name(&output.identity)))?;
        let ledger = open_runtime_ledger(&public_ledgers, &output.runtime)?;
        let runner = LiveRunner::resume_from_roster(
            output.adapter,
            output.runtime,
            output.root,
            Box::new(watcher),
            output.roster,
            opts.clone(),
            live.clone(),
            Some(ledger),
        )
        .with_poll_evidence(output.poll_evidence)
        .with_admission_sources(output.admission_sources);
        runners.push((output.identity, runner));
    }
    let absorbed = drive_live_runners(
        flags,
        &mut store,
        &mut runners,
        &wake,
        live.tick,
        instrument,
        health,
        hub,
        search_worker,
        search,
        stop,
        reselects,
    )?;
    Ok((store, absorbed))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_warm_live_serve(
    flags: &Flags,
    targets: &[RuntimeTarget],
    consented: &BTreeSet<String>,
    opts: &IngestOptions,
    live: &LiveOptions,
    instrument: &Arc<Instrument>,
    mut store: Store,
    public_ledgers: &Path,
    health: &Arc<DaemonHealth>,
    hub: &Arc<Hub>,
    search_worker: &Fts5SearchWorker,
    search: &Fts5SidecarSearch,
    stop: &Arc<AtomicBool>,
    // A store's engine takes a reload's new selection here once it is live;
    // a daemon of one store passes none.
    reselects: Option<&crate::stores::reselect::Inbox>,
) -> Result<(Store, u64), String> {
    let wake = SourceWake::default();
    let mut runners = Vec::new();
    let mut metadata_complete = true;
    let mut first_readings = BTreeSet::new();

    // THE FIRST TAIL. Every runtime's inventory reads the head and tail of
    // every file it has, which on a large history is most of a restart. A
    // line appended while the daemon was down to a session the projection
    // already holds needs none of that: each runtime's runner is built from
    // the known sources of its newest transcripts and caught up on them
    // first, and its rows are published, before any runtime's inventory
    // starts. That work is bounded, whatever the history's size.
    let mut early_published = 0;
    let mut tailing = Vec::new();
    for target in consented_targets(targets, consented) {
        if !target.active() {
            eprintln!(
                "{}: enrolled data root is unavailable; standing canonical data remains public",
                target.name()
            );
            continue;
        }
        if stop.load(Ordering::SeqCst) {
            return Ok((store, 0));
        }
        let started = Instant::now();
        let before = instrument.snapshot();
        let tailed = warm_tail(
            target,
            opts,
            live,
            instrument,
            &mut store,
            public_ledgers,
            hub,
            &wake,
            stop,
        )?;
        let Some(runner) = tailed.filter(|_| !stop.load(Ordering::SeqCst)) else {
            return Ok((store, 0));
        };
        early_published += absorb_effects(&mut store, hub)? as u64;
        search_worker.wake();
        if flags.json && flags.profile {
            crate::bench::emit_command_stage_profile(
                "serve",
                "warm-tail",
                Some(target.kind()),
                started,
                &before,
                instrument,
            );
        }
        tailing.push((target, runner));
        #[cfg(test)]
        tests::after_first_tail(stop);
    }

    // THE INVENTORY, per runtime as before, into the runner that tailed it.
    for (target, mut runner) in tailing {
        let adapter = target.adapter;
        let name = target.name();
        if stop.load(Ordering::SeqCst) {
            metadata_complete = false;
            break;
        }
        let started = Instant::now();
        let before = instrument.snapshot();
        let runtime = named::persisted_runtime(target, opts);
        let (meta, roster) = match meta_ingest_inventory_into(
            adapter,
            &runtime,
            &target.root,
            &mut store,
            &target.census.inventory,
            target.census.walk_truncated,
            opts,
            instrument,
            runner.ledger_mut(),
        ) {
            Ok(result) => result,
            Err(PipelineError::Cancelled) if stop.load(Ordering::SeqCst) => return Ok((store, 0)),
            Err(error) => return Err(format!("{name} warm metadata catch-up: {error}")),
        };
        // A stop that arrived while the batch applied is honoured here, its
        // rows committed: nothing below is owed to a daemon on its way out,
        // least of all the mirror's refresh of what it just applied.
        if stop.load(Ordering::SeqCst) {
            return Ok((store, 0));
        }
        for note in meta.selection_notes(&name) {
            eprintln!("{note}");
        }
        if meta.walk_truncated
            || meta.files_unidentified > 0
            || meta.files_unfinished > 0
            || meta.files_vanished > 0
            || meta.files_unreadable > 0
        {
            eprintln!(
                "{name}: warm inventory changed during scan (truncated={}, unidentified={}, unfinished={}, vanished={}, unreadable={}); live admission will retry",
                meta.walk_truncated,
                meta.files_unidentified,
                meta.files_unfinished,
                meta.files_vanished,
                meta.files_unreadable
            );
        }
        // The board says what this start found of the runtime. What stands
        // is readable, so it is done; a runtime whose history nothing has
        // read is an import this start owes, and says so below.
        health.ingest_skim_done(&runtime.id, meta.sessions as u64, meta.files_skimmed as u64);
        health.ingest_stream_total(&runtime.id, 0);
        if first_reading_owed(&store, &runtime.id, &roster)? {
            first_readings.insert(runtime.id.clone());
            health.ingest_runtime_stage(&runtime.id, rosetta_server::BackfillState::Streaming);
        } else {
            health.ingest_done(&runtime.id, 0, 0);
        }
        runner.take_inventory(roster, meta.admission_sources);
        unreadable::say(&name, &runner.take_unreadable());
        if flags.json && flags.profile {
            crate::bench::emit_command_stage_profile(
                "serve",
                "warm-skim",
                Some(target.kind()),
                started,
                &before,
                instrument,
            );
        }
        runners.push((target.identity(), runner));
    }

    // Warm starts already serve a complete projection, but the first current
    // inventory pass has its own process-local boundary. Publish its metadata
    // before recording it. A start that owes no first reading reopens no cold
    // phase and no progress meter.
    if stop.load(Ordering::SeqCst) {
        return Ok((store, 0));
    }
    let metadata_absorbed = early_published + absorb_effects(&mut store, hub)? as u64;
    if metadata_complete {
        health.ingest_metadata_ready(now_ms());
    }

    // A FIRST READING ON A WARM START. Consent for a runtime can arrive after
    // the first import (the app's roll call, a persona enrolled later): the
    // projection is published, so this start is warm, and the runtime's whole
    // history is read by its startup catch-up. That is an import, however it
    // is carried, and the board reports it as one: the phase is backfilling,
    // the runtime streams with its own counters and is then done, and the
    // phase returns to live when the last of them is. Before this the board
    // stayed live with every runtime queued, and a reader saw nothing happen
    // for as long as the reading took.
    let mut first_absorbed = 0;
    if !first_readings.is_empty() && !stop.load(Ordering::SeqCst) {
        // Metadata effects only: each session's readiness reaches the hub as
        // it settles. The rows themselves are not fanned out hot, which
        // would hold a whole history's rows in memory for nobody.
        store.observe_meta_effects();
        health.ingest_phase(rosetta_server::IngestPhase::Backfilling);
        search_worker.wake();
        for (identity, runner) in runners
            .iter_mut()
            .filter(|(identity, _)| first_readings.contains(&identity.id))
        {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let name = identity_name(identity);
            let before = instrument.snapshot();
            health.ingest_stream(
                &identity.id,
                counter_source(instrument, instrument.snapshot()),
            );
            println!("{name}: first reading on a warm start");
            // Newest trees first, a bounded piece at a time: each piece's
            // conversations open, and reach the hub, before the next starts.
            // The catch-up that enters live mode settles whatever is left.
            loop {
                let read = live_step(
                    runner.first_reading_step(&mut store, instrument, FIRST_READING_STEP_BYTES),
                    stop,
                )
                .map_err(|error| format!("{name} first reading: {error}"))?;
                if !read || stop.load(Ordering::SeqCst) {
                    break;
                }
                update_live_health(health, identity, runner);
                search_worker.wake();
                first_absorbed += absorb_effects(&mut store, hub)? as u64;
            }
            if stop.load(Ordering::SeqCst) {
                break;
            }
            live_step(runner.catch_up(&mut store, instrument), stop)
                .map_err(|error| format!("{name} first reading: {error}"))?;
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let read = instrument.snapshot().delta_since(&before);
            health.ingest_done(
                &identity.id,
                read.get(Metric::PayloadBytes),
                read.get(Metric::RecordsFramed),
            );
            update_live_health(health, identity, runner);
            search_worker.wake();
            acknowledge_search(&mut store, search_worker)?;
            first_absorbed += absorb_effects(&mut store, hub)? as u64;
        }
    }

    let absorbed = drive_live_runners(
        flags,
        &mut store,
        &mut runners,
        &wake,
        live.tick,
        instrument,
        health,
        hub,
        search_worker,
        search,
        stop,
        reselects,
    )?;
    Ok((store, metadata_absorbed + first_absorbed + absorbed))
}

/// One runtime's first tail at a warm start, before any inventory: arm its
/// watcher, open its ledger, build its runner from the sources the projection
/// already holds among the census's newest transcripts (one store read of a
/// bounded number of paths, never every cursor of the runtime) and catch
/// those up. The rows are committed; the caller publishes them. `None` when a
/// stop arrived.
#[allow(clippy::too_many_arguments)]
fn warm_tail(
    target: &RuntimeTarget,
    opts: &IngestOptions,
    live: &LiveOptions,
    instrument: &Instrument,
    store: &mut Store,
    public_ledgers: &Path,
    hub: &Hub,
    wake: &SourceWake,
    stop: &AtomicBool,
) -> Result<Option<LiveRunner<'static>>, String> {
    let name = target.name();
    // Watch before anything is tailed or skimmed: both passes are scans after
    // the watch. The forced catch-up after the inventory combines queued
    // hints with cursor-relative stat evidence, closing the offline and
    // scan/watch races for whatever the first tail leaves.
    let watcher =
        NotifyEvents::watch_with_wake(&target.root, wake).map_err(|error| error.to_string())?;
    let runtime = named::persisted_runtime(target, opts);
    let ledger = open_runtime_ledger(public_ledgers, &runtime)?;
    let newest = LiveRunner::first_tail_paths(
        target.adapter,
        &target.census.inventory,
        LiveRunner::FIRST_TAIL_SOURCES,
    );
    let known = instrument
        .time(Metric::LivePollCheckpointNanos, || {
            queries::known_sources(store.conn(), &runtime.id, &newest, false)
        })
        .map_err(|error| format!("{name} known sources: {error:?}"))?;
    let mut runner = match LiveRunner::from_known_sources(
        target.adapter,
        runtime,
        target.root.clone(),
        Box::new(watcher),
        known,
        &target.census.inventory,
        opts.clone(),
        live.clone(),
        Some(ledger),
        instrument,
    ) {
        Ok(runner) => runner,
        Err(PipelineError::Cancelled) if stop.load(Ordering::SeqCst) => return Ok(None),
        Err(error) => return Err(format!("{name} warm tail: {error}")),
    };
    // A reader may already hold one of these sessions open. Its rows reach
    // the hub as the cold paths' do: scoped to the sessions readers watch,
    // so nothing else is held for nobody until the live loop widens it.
    store.observe_effects_watched(hub.watched_sessions());
    live_step(runner.catch_up(store, instrument), stop)
        .map_err(|error| format!("{name} warm tail: {error}"))?;
    Ok(Some(runner))
}

/// A startup catch-up shorter than this is routine repair, not an import
/// worth a sign, unless nothing of the runtime has been read at all.
const FIRST_READING_MIN_BYTES: u64 = 256 * 1024 * 1024;

/// A first reading commits, settles and publishes this much of the sources
/// at a time (one tree at least), so its conversations open as it goes.
const FIRST_READING_STEP_BYTES: u64 = 32 * 1024 * 1024;

/// Whether this warm start owes the runtime a first reading: sessions its
/// roster names that nothing has read yet. All of them (consent that arrived
/// after the first import), or enough of them to take time (a first reading
/// that was interrupted, or long growth while the daemon was down). A session
/// no source rosters stays pending and is owed nothing here.
fn first_reading_owed(
    store: &Store,
    runtime_id: &str,
    roster: &[SessionFile],
) -> Result<bool, String> {
    let pending = queries::pending_runtime_sessions(store.conn(), runtime_id)
        .map_err(|error| format!("reading pending sessions: {error:?}"))?;
    if pending.is_empty() {
        return Ok(false);
    }
    let mut rostered = BTreeSet::new();
    let mut owed = BTreeSet::new();
    let mut owed_bytes = 0u64;
    for file in roster.iter().filter(|file| !file.ledger_only) {
        rostered.insert(file.session_id.as_str());
        if pending.contains(&file.session_id) {
            owed.insert(file.session_id.as_str());
            owed_bytes = owed_bytes.saturating_add(file.read_len());
        }
    }
    Ok(!owed.is_empty() && (owed.len() == rostered.len() || owed_bytes >= FIRST_READING_MIN_BYTES))
}

// @atlas step live.tick
#[allow(clippy::too_many_arguments)]
fn drive_live_runners(
    flags: &Flags,
    store: &mut Store,
    runners: &mut [(RuntimeIdentity, LiveRunner<'static>)],
    wake: &SourceWake,
    idle_wait: Duration,
    instrument: &Instrument,
    health: &DaemonHealth,
    hub: &Hub,
    search_worker: &Fts5SearchWorker,
    search: &Fts5SidecarSearch,
    stop: &AtomicBool,
    reselects: Option<&crate::stores::reselect::Inbox>,
) -> Result<u64, String> {
    // A stop that arrived on the way here is honoured before the mirror
    // absorbs whatever the caller last committed.
    if stop.load(Ordering::SeqCst) {
        return Ok(0);
    }
    store.observe_meta_effects();
    store.observe_effects();
    health.ingest_live();
    let mut absorbed = absorb_effects(store, hub)? as u64;

    // Every caller reaches this point with the published projection open as
    // the sole writer, so the detached build can start now instead of after
    // the first catch-up: it reads one canonical snapshot and records that
    // snapshot's search revision, and whatever the catch-ups below commit
    // meanwhile is revision-stamped `search_dirty` work for its next pass. A
    // warm worker is already running; the extra wake only brings its next
    // pass forward.
    search_worker.wake();

    // One non-blocking recovery pass is part of entering live mode. It catches
    // offline growth and the private-public handoff even if the OS watcher
    // dropped or coalesced the corresponding event.
    for (identity, runner) in runners.iter_mut() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let catch_up_started = Instant::now();
        let catch_up_before = instrument.snapshot();
        live_step(runner.catch_up(store, instrument), stop)
            .map_err(|error| format!("{} startup catch-up: {error}", identity_name(identity)))?;
        if stop.load(Ordering::SeqCst) {
            return Ok(absorbed);
        }
        if flags.json && flags.profile {
            crate::bench::emit_command_stage_profile(
                "serve",
                "live-catch-up",
                Some(&identity.kind),
                catch_up_started,
                &catch_up_before,
                instrument,
            );
        }
        update_live_health(health, identity, runner);
        search_worker.wake();
        acknowledge_search(store, search_worker)?;
        absorbed += absorb_effects(store, hub)? as u64;
    }

    // Every selected path is strictly below its live writer's current segment.
    // Existing plain evidence is rediscovered here on warm starts too, so a
    // shutdown need not finish compression or persist a separate work queue.
    let mut closed = Vec::new();
    for (_, runner) in runners.iter() {
        match runner.closed_ledger_segments() {
            Ok(paths) => closed.extend(paths),
            Err(error) => eprintln!("ledger compression deferred: {error}"),
        }
    }
    let _compression = if closed.is_empty() || stop.load(Ordering::SeqCst) {
        None
    } else {
        let search = search.clone();
        match crate::ledger_compression::BackgroundCompression::start(closed, move || {
            search.state().readiness == SearchReadiness::Ready
        }) {
            Ok(worker) => Some(worker),
            Err(error) => {
                eprintln!("ledger compression deferred: {error}");
                None
            }
        }
    };
    let _renditions = crate::image_renditions::start_after_catch_up(
        flags.image_renditions,
        store.conn(),
        search,
        stop,
    );

    let mut remaining = flags.ticks;
    let mut more_hints = false;
    while !stop.load(Ordering::SeqCst) {
        match &mut remaining {
            Some(0) => break,
            Some(count) => *count -= 1,
            None => {}
        }
        if !more_hints {
            wake.wait(idle_wait);
        }
        more_hints = false;
        // A reload's new selection for this store, taken in at once.
        while let Some(request) = crate::stores::reselect::take(reselects) {
            let runners = runners
                .iter_mut()
                .map(|(identity, runner)| (&*identity, runner));
            crate::stores::reselect::answer(request, runners, store, instrument, health, hub)?;
        }
        if store.reprice().map_err(|error| error.to_string())? {
            hub.usage_moved_all();
        }
        for (identity, runner) in runners.iter_mut() {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            more_hints |= live_step(runner.tick_ready(store, instrument), stop)
                .map_err(|error| error.to_string())?;
            update_live_health(health, identity, runner);
            // Publish this runtime's commits before doing work for the next.
            absorbed += absorb_effects(store, hub)? as u64;
        }
        search_worker.wake();
        acknowledge_search(store, search_worker)?;
        absorbed += absorb_effects(store, hub)? as u64;
    }
    for (identity, runner) in runners.iter() {
        let report = runner.report();
        println!(
            "{}: {} ticks — {} events, {} polls, {} rows live",
            identity_name(identity),
            report.ticks,
            report.events,
            report.polls,
            report.stream.stats.messages_inserted + report.stream.stats.messages_updated,
        );
    }
    Ok(absorbed)
}

/// Live ingestion stops between durable batches. Its published database and
/// ledger must take the normal orderly-close path when the host requests it.
pub(crate) fn live_step<T: Default>(
    result: Result<T, PipelineError>,
    stop: &AtomicBool,
) -> Result<T, PipelineError> {
    match result {
        Err(PipelineError::Cancelled) if stop.load(Ordering::SeqCst) => Ok(T::default()),
        other => other,
    }
}

/// What one step of a runner leaves to say: its counters to the health
/// surface, and on stderr the files it could not read, each once.
pub(crate) fn update_live_health(
    health: &DaemonHealth,
    identity: &RuntimeIdentity,
    runner: &mut LiveRunner<'_>,
) {
    unreadable::say(&identity_name(identity), &runner.take_unreadable());
    let report = runner.report();
    health.update(
        identity,
        RuntimeTick {
            ticks: report.ticks,
            events: report.events,
            polls: report.polls,
            rescans: report.rescans,
            admissions: report.admissions,
            live_rows: report.stream.stats.messages_inserted + report.stream.stats.messages_updated,
        },
        now_ms(),
    );
}

#[allow(clippy::too_many_arguments)]
fn publish_fresh_ram_projection(
    mut store: Store,
    temp: tempfile::TempPath,
    db: &std::path::Path,
    mut ledger_stage: ServeColdStage,
    projection_reader: &ProjectionReader,
    instrument: &Instrument,
    health: &DaemonHealth,
    control: &ColdControl,
    stop: &Arc<AtomicBool>,
    withheld: Option<resume::WithheldReadiness>,
) -> Result<Store, String> {
    health.ingest_phase(rosetta_server::IngestPhase::Finalizing);
    // Large rollups and CREATE INDEX run inside a single SQLite statement.
    // Only the private writer gets this hook. Its transaction may roll back
    // on shutdown while the staged ledger remains the recovery source.
    let shutdown = Arc::clone(stop);
    store
        .progress_handler(16_384, Some(move || shutdown.load(Ordering::Relaxed)))
        .map_err(|error| format!("installing projection shutdown handler: {error}"))?;
    let finalized = instrument.finish_bulk_load(&mut store);
    store
        .progress_handler(0, None::<fn() -> bool>)
        .map_err(|error| format!("removing projection shutdown handler: {error}"))?;
    finalized.map_err(|error| format!("finalizing canonical RAM projection: {error}"))?;
    control.publishing()?;
    // A resumed build's rows are final only now (finalization neither reads
    // nor writes readiness). Past the publication fence no pause can keep
    // this view, and the backup below carries the states it commits.
    if let Some(withheld) = withheld {
        withheld.commit(&mut store)?;
    }
    health.ingest_phase(rosetta_server::IngestPhase::Publishing);
    instrument.time(Metric::PublishNanos, || {
        crate::publication::stage_ram_projection(store.conn(), &temp, || {
            stop.load(Ordering::SeqCst)
        })
        .map_err(|error| format!("backing up canonical RAM projection: {error}"))?;
        let finished = rusqlite::Connection::open(&*temp)
            .map_err(|error| format!("opening staged durable projection: {error}"))?;
        make_single_file(&finished, "staged durable projection")?;
        drop(finished);
        crate::publication::sync_file(&temp)
            .map_err(|error| format!("syncing staged durable projection: {error}"))?;

        // Past the first rename the publication must finish as a unit. Until
        // then a stop can leave the durable ledger for the next launch.
        if stop.load(Ordering::SeqCst) {
            return Err("private projection installation interrupted by shutdown".into());
        }
        ledger_stage.publish()?;
        install_rebuilt_projection(db, temp.as_ref())?;
        let _installed = temp.keep();

        // The switch precedes dropping the writer. Any request that captured
        // the old target owns its RAM keeper; every later request opens disk.
        projection_reader.publish_file(db.to_path_buf());
        ledger_stage.complete()?;
        Ok::<(), String>(())
    })?;
    instrument.time(Metric::PublishReleaseNanos, || {
        drop(store);
        Store::open(db).map_err(|error| format!("opening published projection: {error}"))
    })
}
