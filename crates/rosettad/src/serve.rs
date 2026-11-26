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

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::ingestion_control::ColdControl;
use rosetta_capture::{NotifyEvents, SourceWake};

#[cfg(test)]
mod command_stage_tests;
pub(crate) mod commands;
pub(crate) mod control;
#[cfg(test)]
mod inprocess;
mod resume;
#[cfg(test)]
mod resume_kill_tests;
use rosetta_pipeline::{
    IngestOptions, Instrument, InstrumentSnapshot, LiveOptions, LiveRunner, Metric, PipelineError,
    RebuildOptions, SessionFile, SliceBudget, StreamReport, meta_ingest_inventory_into,
    rebuild_runtime_with_options,
};
use rosetta_search::{Fts5SearchWorker, Fts5SidecarSearch, SearchBackend, SearchReadiness};
use rosetta_server::{
    AppState, BoostLedger, ConsentGate, DaemonHealth, EnrolledRuntimes, Hub, HubConfig,
    IngestCounterSource, IngestCounters, ProjectionReader, RuntimeIdentity, RuntimeTick, router,
};
use rosetta_store::{Store, queries};

use crate::cold_stage::{ColdEnrollment, ColdGeneration, ServeColdStage};
use crate::engine::{
    BackfillRuntime, ColdCx, ColdEngine, StreamMeter, absorb_effects, acknowledge_search, now_ms,
};
use crate::enroll::{Enrollment, RuntimeTarget, discovered_by_kind, resolve_targets, runtime_name};
use crate::recovery::restart_incomplete_projection;
use crate::runtime_ledger::{is_layout_root, ledger_dir, open_runtime_ledger};
use crate::{
    AppliedColdRuntime, ColdCaptureRequest, Flags, identity_name, install_rebuilt_projection,
    ledger_root, load_enrollment, make_single_file, open_progressive_backfill, parse_flags,
    projection_lock, record_fresh_failures, selected,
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
/// Returns the generation's ids that this start resumes, and one printable
/// notice per dropped runtime.
pub(crate) fn generation_consent(
    generation: &ColdGeneration,
    targets: &[RuntimeTarget],
    enrollment: Option<&Enrollment>,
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
        if enrollment.is_some() && !target.is_some_and(|target| consented.contains(target.id())) {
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
) -> Result<(), String> {
    let mut changed = 0_usize;
    for runtime in persisted_rows {
        if store
            .set_runtime_enabled(&runtime.id, consented.contains(&runtime.id))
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
pub(crate) fn serve(flags: Flags, started: Instant) -> Result<(), String> {
    let db = flags.db.clone().ok_or("serve needs --db PATH")?;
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
    // bad entry is a startup refusal the supervisor sees at once.
    let enrollment = load_enrollment(&flags)?;
    let opts = Enrollment::ingest_options(enrollment.as_ref());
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
    let enrolled_presentation = Arc::new(EnrolledRuntimes::new(
        enrollment
            .iter()
            .flat_map(|enrollment| enrollment.presentation()),
    ));
    let _projection_lock = projection_lock(&db)?;
    let public_ledgers = ledger_root(&flags, &db);
    // A named fresh-cold generation is the normal resume source. Inspect it
    // before the legacy archive/restart policy so an app restart never throws
    // away raw evidence that the previous process already captured.
    let pending_cold = if db.exists() {
        None
    } else {
        ServeColdStage::inspect(&public_ledgers, &db)?
    };
    let recovered = if flags.restart_incomplete && pending_cold.is_none() {
        restart_incomplete_projection(&db, &public_ledgers)?
    } else {
        None
    };
    // Kind-granular consent carried over from an archived projection: the
    // discovered kinds it had enabled. Its enrolled runtimes are recorded
    // only — their consent is this start's file.
    let recovered_enrollment = recovered
        .as_ref()
        .map(|recovery| recovery.enabled_agents.clone())
        .unwrap_or_default();
    if let Some(generation) = &pending_cold {
        println!(
            "recovery: resuming cold generation at {} — {} enrolled runtimes",
            generation.path.display(),
            generation.enabled_agents.len() + generation.enrolled_runtimes().count()
        );
    }
    if let Some(recovery) = &recovered {
        println!(
            "recovery: archived incomplete projection at {} — retained {} enrolled runtimes",
            recovery.path.display(),
            recovery.enabled_agents.len()
        );
        for runtime in &recovery.enrolled_runtimes {
            println!(
                "recovery: archived projection also held enrolled {} {} — consented only if this start's --enroll names it",
                runtime.kind, runtime.data_root
            );
        }
    }

    // A normal fresh app launch keeps canonical construction in RAM and lets
    // HTTP/WS read that same canonical shape progressively. Metadata is the
    // first public layer; closed reconciled runtimes follow. The validated
    // durable projection replaces the read target atomically at the end.
    // Metadata-audit mode deliberately retains the old disk-progressive seam
    // because its purpose is to leave that durable intermediate inspectable.
    let fresh_fast = !db.exists() && !flags.stop_after_meta;
    let (mut store, cold_temp, projection_reader) = if fresh_fast {
        let temp = crate::publication::cold_copy(&db)?;
        let uri = format!(
            "file:rosetta-cold-{}-{}?mode=memory&cache=shared",
            std::process::id(),
            now_ms()
        );
        let store = Store::open_shared_in_memory_for_rebuild_with_assets(&uri, &db)
            .map_err(|error| format!("opening canonical RAM projection: {error}"))?;
        let reader = Arc::new(ProjectionReader::shared_memory(&uri)?);
        (store, Some(temp), reader)
    } else {
        (
            open_progressive_backfill(&db)?,
            None,
            Arc::new(ProjectionReader::file(db.clone())),
        )
    };
    let progressive = store.is_progressive();
    let warm_live = !fresh_fast && !progressive && !flags.stop_after_meta;
    // 1 s memory samples while a cold build runs (every sample under
    // --json --profile); the guard stops the thread on every return.
    let _memory = crate::ingest_metrics::MemorySampler::start(
        started,
        !warm_live,
        flags.json && flags.profile,
    );

    // The transport comes up before any ingest work. A returning user's
    // mirror warms from the standing projection so the room is instantly
    // whole; a fresh install serves empty lists and honest meters.
    let stop = Arc::new(AtomicBool::new(false));
    let live_opts = IngestOptions {
        cancel: Some(stop.clone()),
        ..opts.clone()
    };
    let control = if flags.stop_after_meta {
        None
    } else {
        ColdControl::open(&db, &public_ledgers, warm_live, stop.clone())?
    };
    // The parts the daemon keeps on disk and the memory it holds, for the
    // status's `storage` and `memory`: walked only while a client asks, and
    // never on a request's thread (`footprint.rs`).
    let footprint = crate::footprint::FootprintMeter::start(
        crate::footprint::FootprintPaths::serve(&db, &public_ledgers, cold_temp.as_deref()),
        projection_reader.clone(),
    );
    let mut health = DaemonHealth::new(now_ms()).with_footprint(footprint.source());
    if let Some(control) = &control {
        health = health.with_ingestion(control.clone());
    }
    let health = Arc::new(health);
    if warm_live {
        // The standing canonical projection is already valid and readable.
        // Offline catch-up is live maintenance, not another cold backfill, so
        // returning users must never see their room veiled as stale.
        //
        // Consent this projection has never honoured is the exception: the
        // runtime it names has still to be found and read. Saying live before
        // that tells a reader who just asked for it that nothing is coming,
        // and a host that polls a finished index slowly would not look again
        // for a long while. The phase stays discovering until the warm serve
        // has taken its inventory and says what it owes.
        let unread = match &enrollment {
            Some(enrollment) => {
                let persisted = rosetta_store::queries::all_runtimes(store.conn())
                    .map_err(|error| format!("reading enrolled runtimes: {error:?}"))?;
                crate::enroll::names_unread_consent(enrollment, &adapters, &flags.home, &persisted)
            }
            None => false,
        };
        if !unread {
            health.ingest_live();
        }
    }
    let hub = Arc::new(Hub::new(HubConfig::default(), now_ms() as u64));
    hub.set_hide_pending(fresh_fast);
    let consent = Arc::new(ConsentGate::new());
    // Only the disk ColdEngine drains boosts (and closes the ledger when its
    // loop ends). Every other mode attaches none, so the route says queued:false.
    let boost = (progressive && !flags.stop_after_meta).then(|| Arc::new(BoostLedger::new()));
    let warmed = hub.warm(store.conn()).map_err(|error| error.to_string())?;
    let search = Fts5SidecarSearch::new(db.clone());
    let search_worker = if fresh_fast {
        Fts5SearchWorker::start_paused(search.clone())
    } else {
        Fts5SearchWorker::start(search.clone())
    };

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

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    {
        // The first ctrl-c lets the writer finish its current commit.
        let stop = stop.clone();
        let cancel = control.as_ref().map(|control| control.cancel());
        tokio_runtime.spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                stop.store(true, Ordering::SeqCst);
                if let Some(cancel) = &cancel {
                    cancel.store(true, Ordering::SeqCst);
                }
                eprintln!("stopping — finishing the current commit; ctrl-c again to force quit");
            }
            if tokio::signal::ctrl_c().await.is_ok() {
                std::process::exit(130);
            }
        });
    }
    let commands = Arc::new(commands::LedgerCommandReader::new(
        public_ledgers.clone(),
        crate::registry(),
    ));
    let mut state = AppState::with_search(hub.clone(), db.clone(), Arc::new(search.clone()))
        .with_projection(projection_reader.clone())
        .with_daemon_health(health.clone())
        .with_consent(consent.clone())
        .with_enrolled(enrolled_presentation)
        .with_auth(auth.clone())
        .with_raw_commands(commands.clone());
    if let Some(boost) = &boost {
        state = state.with_boost(boost.clone());
    }
    if let Some(root) = export_root {
        state = state.with_export_root(root);
    }
    let server = tokio_runtime.spawn({
        let mut shutdown_rx = shutdown_rx.clone();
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
    // also point siblings at the file. The guard lives to the end of serve:
    // every return and unwind below removes the file.
    let _announcement = if flags.announce {
        let dir = flags
            .announce_dir
            .clone()
            .or_else(crate::announce::default_dir)
            .ok_or("--announce needs --announce-dir DIR: no home directory to derive one")?;
        let db = std::path::absolute(&db).map_err(|error| format!("resolving --db: {error}"))?;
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
        if let Some(guard) = &_announcement {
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

    if !warm_live && let Some(control) = &control {
        if control.pause_requested() {
            control.stopped(None)?;
        }
        if control.wait().is_err() {
            let _ = shutdown_tx.send(true);
            let _ = tokio_runtime.block_on(server);
            search_worker.stop();
            return Ok(());
        }
    }

    // Mid-backfill readers ride the metadata effects seam: every committed
    // batch names exactly the identity rows it may have moved, and the
    // writer thread drains them into the mirror between passes — precise
    // diffs to /ws/meta with no polling cadence, no second read connection
    // pinning the cold WAL, and no hub mutation off the writer thread.
    // Budgeted slices keep passes short, so the drain cadence is bounded by
    // one slice.
    store.observe_meta_effects();

    // The census fills the roll-call board; consent decides what is read.
    // Targets: one Discovered per selected adapter, then this start's
    // Enrolled roots (`enroll.rs`). Consent is a set of runtime IDS.
    let discovery_started = Instant::now();
    let discovery_before = instrument.snapshot();
    let targets = resolve_targets(
        &adapters,
        &flags.home,
        enrollment.as_ref(),
        &opts,
        &instrument,
    )?;
    if flags.json && flags.profile {
        crate::bench::emit_command_stage_profile(
            "serve",
            "discovery",
            None,
            discovery_started,
            &discovery_before,
            &instrument,
        );
    }
    let by_kind = discovered_by_kind(&targets);
    let installed_ids = |kind: &str| {
        by_kind
            .get(kind)
            .filter(|target| target.installed())
            .map(|target| target.id().to_string())
    };
    // Consent for DISCOVERED kinds persists as the projection's `enabled`
    // flags on their `~`-rooted rows — enrollment happens once, and restarts
    // proceed without asking again. An enabled row with an absolute root is a
    // supervisor-enrolled runtime from an earlier start: the file is its
    // truth on every start, so one the file no longer names is not watched
    // (its rows stay public — "retired" for now).
    //
    // With an `--enroll` file this start, that persisted flag is NOT a consent
    // source at all. The file is the supervisor's record of what the user
    // chose, so it has to be able to REVOKE as well as grant: a union with the
    // projection could only ever add, and a kind un-checked in the app would
    // keep being watched from its own cache. The flags become a projection OF
    // the file, re-derived below.
    let persisted_rows = rosetta_store::queries::all_runtimes(store.conn())
        .map_err(|error| format!("reading enrolled runtimes: {error:?}"))?;
    let persisted: BTreeSet<String> = persisted_rows
        .iter()
        .filter(|runtime| {
            enrollment.is_none() && runtime.enabled && is_layout_root(&runtime.data_root)
        })
        .map(|runtime| runtime.kind.clone())
        .collect();
    for retired in persisted_rows.iter().filter(|runtime| {
        runtime.enabled
            && !is_layout_root(&runtime.data_root)
            && !targets.iter().any(|target| target.id() == runtime.id)
    }) {
        println!(
            "{} {}: enrolled on an earlier start but absent from --enroll; not watched (its rows stay public)",
            retired.kind, retired.data_root
        );
    }
    let mut consented: BTreeSet<String> = if warm_live {
        // Enrollment is user state, not a discovery result. A temporarily
        // missing root disables its runner below but must not silently revoke
        // consent from the standing canonical projection.
        persisted
            .iter()
            .filter_map(|kind| {
                by_kind
                    .get(kind.as_str())
                    .map(|target| target.id().to_string())
            })
            .collect()
    } else {
        persisted
            .iter()
            .filter_map(|kind| installed_ids(kind))
            .collect()
    };
    // Consent carried over from an ARCHIVED projection is persisted consent
    // too, so the file overrides it on the same grounds.
    if enrollment.is_none() {
        consented.extend(
            recovered_enrollment
                .iter()
                .filter_map(|kind| installed_ids(kind)),
        );
    }
    // `--agent` names kinds outright and `--all-agents` says everything
    // installed — both are consent from the command line, the headless
    // stand-in for the app's roll call. So is the file's `enabled_kinds`.
    if !flags.agents.is_empty() || flags.all_agents {
        consented.extend(
            targets
                .iter()
                .filter(|target| !target.is_enrolled() && target.installed())
                .map(|target| target.id().to_string()),
        );
    }
    if let Some(enrollment) = &enrollment {
        let (ids, warnings) = enrollment.enabled_discovered(&targets);
        for warning in warnings {
            eprintln!("{warning}");
        }
        consented.extend(ids);
        // Enrolled runtimes are consented by construction. They are never on
        // the roll call, never part of the one-shot gate, always ingested.
        consented.extend(enrollment.enrolled_ids());
    }
    // The generation is read AFTER this start's consent is settled, because
    // with a file present it may no longer name something the generation
    // holds — and then the generation, not the consent, is what gives way.
    let generation_consented = match &pending_cold {
        // The manifest is durable consent and its ledger may remain rebuildable
        // even if discovery currently cannot see the source root. The resume
        // branch below diagnoses an unavailable root instead of silently
        // dropping a still-consented runtime from the generation.
        Some(generation) => {
            let (ids, dropped) =
                generation_consent(generation, &targets, enrollment.as_ref(), &consented)?;
            for notice in dropped {
                println!("{notice}");
            }
            ids
        }
        None => BTreeSet::new(),
    };
    consented.extend(generation_consented.iter().cloned());
    if enrollment.is_some() {
        apply_file_consent(&mut store, &hub, &persisted_rows, &consented)?;
    }
    // The roll call lists native layout roots only.
    consent.publish(
        targets
            .iter()
            .filter(|target| !target.is_enrolled())
            .map(|target| target.discovery_row(consented.contains(target.id())))
            .collect(),
    );
    if consented.is_empty() && !warm_live {
        // Nothing enrolled and nobody said yes: the board is published and
        // NOTHING has been read. Wait for the roll call. (With at least one
        // enrolled runtime there is work, so this never arms.)
        let granted = consent.arm();
        health.ingest_await_consent();
        println!("no enrolled agents — choose in the app (or pass --all-agents)");
        let mut grant_arrived = false;
        loop {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            if let Some(control) = &control
                && control.pause_requested()
            {
                control.stopped(None)?;
                if control.wait().is_err() {
                    break;
                }
            }
            match granted.recv_timeout(CONSENT_POLL) {
                Ok(kinds) => {
                    // The grant names kinds; each maps to that kind's
                    // discovered target, exactly as the app has always meant.
                    consented.extend(kinds.iter().filter_map(|kind| installed_ids(kind)));
                    grant_arrived = true;
                    break;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        // A grant is consent arriving after the re-derivation above, so a row
        // an earlier start retired has to be re-enabled here too.
        if enrollment.is_some() {
            apply_file_consent(&mut store, &hub, &persisted_rows, &consented)?;
        }
        if grant_arrived {
            crate::ingest_metrics::consent_granted(started, flags.json);
        }
    }
    for target in consented_targets(&targets, &consented) {
        if target.active() {
            // Meter denominators are the STREAMABLE census — the files the
            // skim and stream phases will actually read. The full footprint
            // (inventory streams included) belongs to the roll call, not to
            // a progress meter that could then never reach 100%.
            health.ingest_register(
                &target.identity(),
                target.census.streamable_count as u64,
                target.census.streamable_bytes,
            );
            // On a warm start a runtime this projection already honoured is
            // readable now, whatever else this start has still to find: the
            // board never says it is waiting for a scan.
            if warm_live
                && persisted_rows
                    .iter()
                    .any(|row| row.enabled && row.id == target.id())
            {
                health.ingest_stream_total(target.id(), 0);
                health.ingest_done(target.id(), 0, 0);
            }
        }
    }

    if fresh_fast {
        let temp = cold_temp.expect("fresh fast serve owns a private projection file");
        let outcome = control::run_fresh(
            &flags,
            &db,
            &adapters,
            enrollment.as_ref(),
            &targets,
            &consented,
            &generation_consented,
            &live_opts,
            &live,
            &instrument,
            store,
            temp,
            pending_cold.is_some(),
            &projection_reader,
            &health,
            &hub,
            &search_worker,
            &search,
            &stop,
            started,
            control.as_ref().expect("cold serve owns a controller"),
            &commands,
        );
        let (mut store, absorbed) = match outcome {
            Ok(done) => done,
            Err(error) if stop.load(Ordering::SeqCst) => {
                eprintln!(
                    "cold ingest paused — staged raw ledger retained for the next app start ({error})"
                );
                let _ = shutdown_tx.send(true);
                let _ = tokio_runtime.block_on(server);
                search_worker.stop();
                return Ok(());
            }
            Err(error) => {
                let _ = shutdown_tx.send(true);
                let _ = tokio_runtime.block_on(server);
                search_worker.stop();
                return Err(error);
            }
        };

        let _ = shutdown_tx.send(true);
        match tokio_runtime.block_on(server) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(format!("server: {error}")),
            Err(error) => return Err(format!("server task: {error}")),
        }
        acknowledge_search(&mut store, &search_worker)?;
        search_worker.stop();
        println!("hub: {absorbed} live items fanned out");
        if flags.profile {
            println!("\n== profile ==\n{}", instrument.report());
        }
        return Ok(());
    }

    if warm_live {
        let (mut store, absorbed) = run_warm_live_serve(
            &flags,
            &targets,
            &consented,
            &live_opts,
            &live,
            &instrument,
            store,
            &public_ledgers,
            &health,
            &hub,
            &search_worker,
            &search,
            &stop,
        )?;
        let _ = shutdown_tx.send(true);
        match tokio_runtime.block_on(server) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(format!("server: {error}")),
            Err(error) => return Err(format!("server task: {error}")),
        }
        acknowledge_search(&mut store, &search_worker)?;
        search_worker.stop();
        println!("hub: {absorbed} live items fanned out");
        if flags.profile {
            println!("\n== profile ==\n{}", instrument.report());
        }
        return Ok(());
    }

    if let Some(control) = &control {
        control.configure(consented.iter().cloned().collect())?;
    }

    // Phase one: skim every enrolled runtime before reading any transcript.
    // This publishes the whole project/session roster first, so one large
    // runtime cannot hide every smaller runtime's lists.
    let wake = SourceWake::default();
    let mut backfills = Vec::new();
    let mut failures = Vec::new();
    let mut metadata_complete = true;
    for target in &targets {
        control::disk_boundary(control.as_deref(), &mut backfills)?;
        if !target.installed() && !target.is_enrolled() {
            println!("{}: not installed, skipping", target.name());
            continue;
        }
        if !consented.contains(target.id()) {
            println!("{}: installed but not enrolled, skipping", target.name());
            continue;
        }
        if stop.load(Ordering::SeqCst) {
            metadata_complete = false;
            break;
        }
        let adapter = target.adapter;
        let runtime = target.enabled_runtime(); // consent, persisted for the next start

        let events = NotifyEvents::watch_with_wake(&target.root, &wake)
            .map_err(|error| error.to_string())?;
        let mut ledger = open_runtime_ledger(&public_ledgers, &runtime)?;
        health.ingest_skim(
            &runtime.id,
            counter_source(&instrument, instrument.snapshot()),
        );
        let (meta, files) = rosetta_pipeline::meta_ingest_into(
            adapter,
            &runtime,
            &target.root,
            &mut store,
            &opts,
            &instrument,
            Some(&mut ledger),
        )
        .map_err(|error| error.to_string())?;
        let stream_meter = StreamMeter::new(&instrument);
        health.ingest_skim_done(&runtime.id, meta.sessions as u64, meta.files_skimmed as u64);
        // Every skim's lists fan out the moment its batch commits.
        absorb_effects(&mut store, &hub)?;
        let roster = files.clone();
        backfills.push(BackfillRuntime {
            adapter,
            runtime,
            name: target.name(),
            root: target.root.clone(),
            discovery_truncated: target.census.walk_truncated,
            events,
            ledger: Some(ledger),
            meta,
            roster,
            stream: StreamReport::default(),
            stream_meter,
        });
    }

    // This is the exact cold-start seam the audit mode exposes: all bounded
    // metadata batches are committed, while no complete source record has
    // entered the raw ledger or canonical message tables. Freeze the health
    // surface here even though the ordinary path immediately advances.
    if metadata_complete && !backfills.is_empty() {
        health.ingest_metadata_ready(now_ms());
    }
    if flags.stop_after_meta {
        if backfills.is_empty() {
            return Err("nothing to serve: no enrolled runtimes".to_string());
        }
        for entry in &mut backfills {
            let ledger = entry.ledger.as_mut().expect("a backfill owns its ledger");
            instrument
                .ledger_write(ledger, |ledger| ledger.flush())
                .map_err(|error| error.to_string())?;
        }

        // Nothing else will write in this mode: one precise drain of the
        // committed skims is the authoritative mirror state the app audits.
        let published = absorb_effects(&mut store, &hub)?;
        println!(
            "metadata ready — {published} mirror diffs published; complete-record streaming is paused (ctrl-c to stop)"
        );
        for entry in &backfills {
            println!(
                "{}: {} sessions, {} projects, {} matched files ({} skimmed, {} inventory-only, {} unidentified)",
                entry.name,
                entry.meta.sessions,
                entry.meta.projects,
                entry.meta.files_matched,
                entry.meta.files_skimmed,
                entry.meta.files_inventory_only,
                entry.meta.files_unidentified,
            );
        }
        while !stop.load(Ordering::SeqCst) {
            std::thread::sleep(CONSENT_POLL);
        }

        let _ = shutdown_tx.send(true);
        match tokio_runtime.block_on(server) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(format!("server: {error}")),
            Err(error) => return Err(format!("server task: {error}")),
        }
        search_worker.stop();
        if flags.profile {
            println!("\n== profile ==\n{}", instrument.report());
        }
        return Ok(());
    }

    // Phase two: the cold scheduler — live ▸ boost ▸ starter ▸ completion,
    // round-robin across runtimes inside the cold lanes. Starter, completion,
    // and live passes carry the slice budget so every session opens fast and
    // everything stays preemptible; a paused file requeues into completion;
    // boost requests jump the cold lanes and run unbudgeted so the opened
    // session finishes outright; watcher hints move not-yet-consumed work to
    // the live lane but never recreate a completed cold obligation. Later
    // growth belongs to the live runner, so continuous writers cannot block
    // canonical publication. Virtual snapshot members coalesce into one
    // physical pass. Per-file durability and the graceful-stop boundary are
    // unchanged.
    let audit_free = IngestOptions {
        audit_files_per_run: 0,
        ..opts.clone()
    };
    let sliced = IngestOptions {
        starter_budget: slice_budget,
        ..audit_free.clone()
    };
    // The plan: meta's settled certainty as data. Ownership comes from the
    // canonical rows the skims just committed; sessions the store cannot
    // prove an owner for stay in the honest unassigned bucket. The board
    // folds pass outcomes over it, and the app polls the fold off
    // /api/status from the first pass on.
    let rosters: Vec<Vec<SessionFile>> =
        backfills.iter().map(|entry| entry.roster.clone()).collect();
    let ownership: std::collections::BTreeMap<String, Option<String>> =
        queries::session_list(store.conn(), None, i64::MAX)
            .map_err(|error| format!("reading settled session ownership: {error}"))?
            .into_iter()
            .map(|session| (session.id, session.project_id))
            .collect();
    let mut engine = ColdEngine::new(rosters, &ownership, slice_budget, started);
    engine.publish_projects(&health);
    engine.bootstrap_whole_file(&store)?;
    let mut cx = ColdCx {
        control: control.as_deref(),
        store: &mut store,
        hub: &hub,
        health: &health,
        search_worker: &search_worker,
        instrument: &instrument,
        boost: boost
            .as_deref()
            .expect("the disk cold engine owns the boost ledger"),
        stop: &stop,
        opts: &opts,
        sliced: &sliced,
        audit_free: &audit_free,
        backfills: &mut backfills,
    };
    engine.run(&mut cx)?;
    engine.audit(&mut cx, &mut failures)?;
    let interrupted = stop.load(Ordering::SeqCst);
    if !failures.is_empty() {
        return Err(failures.join("; "));
    }

    let mut runners = Vec::new();
    let mut absorbed = 0_u64;
    if !interrupted {
        if backfills.is_empty() {
            return Err("nothing to serve: no enrolled runtimes".to_string());
        }
        for entry in &mut backfills {
            let ledger = entry.ledger.as_mut().expect("a backfill owns its ledger");
            instrument
                .ledger_write(ledger, |ledger| ledger.flush())
                .map_err(|error| error.to_string())?;
        }

        control::publish_disk(control.as_deref(), &mut backfills)?;
        if progressive {
            instrument
                .finish_progressive_load(&mut store)
                .map_err(|error| format!("finalizing progressive projection: {error}"))?;
        }
        if let Some(control) = &control {
            control.succeeded()?;
        }
        println!(
            "milestone: canonical-ready elapsed_s={:.2}",
            started.elapsed().as_secs_f64(),
        );
        crate::ingest_metrics::after_canonical_ready(started, &instrument);

        // Canonical reads are public now. Let the initial detached generation
        // finish without competing source scans or live SQLite writes; the
        // watchers created before backfill retain every intervening hint.
        await_initial_search(&mut store, &search, &search_worker, &stop)?;
        // The milestone is a claim the sweep harness trusts: a failed or
        // interrupted build must not masquerade as a fast search-ready.
        match search.state().readiness {
            SearchReadiness::Ready => println!(
                "milestone: search-ready elapsed_s={:.2}",
                started.elapsed().as_secs_f64(),
            ),
            SearchReadiness::Failed => println!(
                "milestone: search-failed elapsed_s={:.2}",
                started.elapsed().as_secs_f64(),
            ),
            _ => {}
        }

        // Backfill over: absorb the finalize gate's closing effects while
        // the scope is still the cold one, then widen row observation to
        // every session for the live loop.
        for mut entry in backfills {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let ledger = entry.ledger.take().expect("a backfill owns its ledger");
            let identity = targets
                .iter()
                .find(|target| target.id() == entry.runtime.id)
                .map(RuntimeTarget::identity)
                .unwrap_or_else(|| {
                    RuntimeIdentity::new(&entry.runtime.id, entry.adapter.kind(), None)
                });
            let runner = LiveRunner::resume_from_roster(
                entry.adapter,
                entry.runtime,
                entry.root,
                Box::new(entry.events),
                entry.roster,
                live_opts.clone(),
                live.clone(),
                Some(ledger),
            )
            .with_admission_sources(entry.meta.admission_sources);
            runners.push((identity, runner, 0_u64));
        }
        let published = absorb_effects(&mut store, &hub)?;
        store.observe_effects();
        health.ingest_live();
        println!("live — {published} closing mirror diffs published");

        // The ingest loop: ticks ARE the existing phases; the drain feeds
        // the hub strictly after each batch's commit.
        let mut remaining = flags.ticks;
        let mut more_hints = false;
        while !stop.load(Ordering::SeqCst) {
            match &mut remaining {
                Some(0) => break,
                Some(count) => *count -= 1,
                None => {}
            }
            if !more_hints {
                wake.wait(live.tick);
            }
            more_hints = false;
            for (identity, runner, _) in &mut runners {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                more_hints |= live_step(runner.tick_ready(&mut store, &instrument), &stop)
                    .map_err(|error| error.to_string())?;
                update_live_health(&health, identity, runner);
                absorbed += absorb_effects(&mut store, &hub)? as u64;
            }
            search_worker.wake();
            acknowledge_search(&mut store, &search_worker)?;
            absorbed += absorb_effects(&mut store, &hub)? as u64;
        }
    } else {
        println!(
            "interrupted during backfill — committed progress retained for resume, shutting down"
        );
    }

    let _ = shutdown_tx.send(true);
    match tokio_runtime.block_on(server) {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return Err(format!("server: {error}")),
        Err(error) => return Err(format!("server task: {error}")),
    }
    for (identity, runner, _) in &runners {
        let report = runner.report();
        println!(
            "{}: {} ticks — {} events, {} polls, {} rows live",
            identity_name(identity),
            report.ticks,
            report.events,
            report.polls,
            report.stream.stats.messages_inserted,
        );
    }
    acknowledge_search(&mut store, &search_worker)?;
    search_worker.stop();
    println!("hub: {absorbed} live items fanned out");
    if flags.profile {
        println!("\n== profile ==\n{}", instrument.report());
    }
    Ok(())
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
        let runtime = target.enabled_runtime();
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
                    allow_unsealed_sources: true,
                    cancel: Some(cold_cancel.clone()),
                    withhold_session_health: true,
                    ..RebuildOptions::default()
                },
            )
            .map_err(|error| format!("replaying {name} staged ledger: {error}"))?;
            withheld.replayed(report.session_health);
            if report.hard_errors != 0 {
                // Recovery is the same private build as fresh capture. Replay
                // retains the raw evidence and holds affected sessions
                // Streaming; a per-record parse failure must not prevent the
                // remaining sources from catching up and publishing. Structural
                // replay errors still propagate above, and finite rebuild keeps
                // its strict normalization gate.
                println!(
                    "{name}: tolerated staged ledger normalization errors (hard_errors={}); raw records retained and affected sessions stay Streaming",
                    report.hard_errors
                );
            }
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
        let (meta, mut roster) = meta_ingest_inventory_into(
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
        hub.invalidate_sessions(session_ids.iter().map(String::as_str), now_ms());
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
    hub.reveal_pending(store.conn())
        .map_err(|error| error.to_string())?;
    hub.rewarm(store.conn())
        .map_err(|error| error.to_string())?;
    health.ingest_metadata_ready(now_ms());
    let sessions =
        queries::session_list(store.conn(), None, i64::MAX).map_err(|error| error.to_string())?;
    hub.invalidate_sessions(sessions.iter().map(|row| row.id.as_str()), now_ms());
    control.succeeded()?;
    println!(
        "milestone: canonical-ready elapsed_s={:.2}",
        started.elapsed().as_secs_f64()
    );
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
    if requests.is_empty() {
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
    let mut applied = crate::cold_stream::build_streamed(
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
    )?;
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
    hub.reveal_pending(store.conn())
        .map_err(|error| error.to_string())?;
    control.succeeded()?;
    println!(
        "milestone: canonical-ready elapsed_s={:.2}",
        started.elapsed().as_secs_f64()
    );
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
        let runtime = target.enabled_runtime();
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
        if meta.walk_truncated
            || meta.files_unidentified > 0
            || meta.files_unfinished > 0
            || meta.files_vanished > 0
        {
            eprintln!(
                "{name}: warm inventory changed during scan (truncated={}, unidentified={}, unfinished={}, vanished={}); live admission will retry",
                meta.walk_truncated,
                meta.files_unidentified,
                meta.files_unfinished,
                meta.files_vanished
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
    let runtime = target.enabled_runtime();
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

pub(crate) fn update_live_health(
    health: &DaemonHealth,
    identity: &RuntimeIdentity,
    runner: &LiveRunner<'_>,
) {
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
        .conn()
        .progress_handler(16_384, Some(move || shutdown.load(Ordering::Relaxed)));
    let finalized = instrument.finish_bulk_load(&mut store);
    store.conn().progress_handler(0, None::<fn() -> bool>);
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
        std::fs::File::open(&*temp)
            .and_then(|file| file.sync_all())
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
