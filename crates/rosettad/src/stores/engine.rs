//! One store's engine: the projection set a daemon serves, and every step that
//! keeps it, from its lock to its last closing line.
//!
//! `serve` has two halves. The daemon's half (`crate::serve::serve`) reads the
//! flags, the enrollment record, the access policy and the export root, makes
//! the one [`Hub`], and owns the transport: the async runtime, the listener,
//! the stop signal, the router, the announcement and the ready line. This half
//! is the store's: the projection lock, the recovery lines, the mode choice (a
//! fresh RAM build, a warm live start, or the disk-progressive cold engine),
//! the store and its read router, cold control, the footprint meter, health,
//! consent, the boost ledger, search and its worker, discovery, the three serve
//! modes, the live loop and every closing line.
//!
//! The engine meets the transport at the points where `serve` always did: it
//! starts it once its parts are ready and before it reads anything (so the
//! transport binds before any ingest, and says ready before discovery), stops
//! it where it is done serving, and closes it when it returns. Everything else
//! runs as it ran inside `serve`, in the same order.
//!
//! Every item outside this file is named by its crate path, so the file can
//! move without a change.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use rosetta_adapter_support::AgentAdapter;
use rosetta_capture::{NotifyEvents, SourceWake};
use rosetta_pipeline::{
    IngestOptions, Instrument, LiveOptions, LiveRunner, SessionFile, SliceBudget, StreamReport,
};
use rosetta_search::{Fts5SearchWorker, Fts5SidecarSearch, SearchBackend, SearchReadiness};
use rosetta_server::{
    BoostLedger, ConsentGate, DaemonHealth, Hub, ProjectionReader, RuntimeIdentity,
};
use rosetta_store::{Store, queries};

use crate::Flags;
use crate::cold_stage::ServeColdStage;
use crate::engine::{
    BackfillRuntime, ColdCx, ColdEngine, StreamMeter, absorb_effects, acknowledge_search, now_ms,
};
use crate::enroll::{Enrollment, RuntimeTarget, discovered_by_kind};
use crate::ingestion_control::ColdControl;
use crate::recovery::restart_incomplete_projection;
use crate::runtime_ledger::{is_layout_root, open_runtime_ledger};
use crate::serve::commands::LedgerCommandReader;
use crate::serve::control;
use crate::serve::named;
use crate::serve::turn::{Turn, Turns};
use crate::serve::{
    CONSENT_POLL, apply_file_consent, await_initial_search, consented_targets, counter_source,
    generation_consent, live_step, run_warm_live_serve, update_live_health,
};
use crate::stores::sources::Census;
use crate::stores::spec::SourceSpec;
use crate::{identity_name, ledger_root, open_progressive_backfill, projection_lock};

/// The home store: a daemon of one store serves it at the `--db` paths. It
/// is never said on any surface: no line prints it and no route answers it.
pub(crate) use rosetta_server::HOME_STORE;

/// What one engine is given: its store's name and projection, and the
/// daemon's settings it runs under.
pub(crate) struct EngineSpec<'a> {
    /// The store's name. Nothing prints or answers it.
    pub(crate) name: &'a str,
    pub(crate) flags: &'a Flags,
    /// The store's projection. Every other path of the store derives from it
    /// (its lock, its search sidecar, its media, its cold control, and its
    /// ledger root unless `--ledger` names one).
    pub(crate) db: PathBuf,
    pub(crate) adapters: Vec<&'static dyn AgentAdapter>,
    pub(crate) enrollment: Option<Enrollment>,
    pub(crate) opts: IngestOptions,
    pub(crate) live: LiveOptions,
    /// The daemon's counters. Every engine adds to the same ones.
    pub(crate) instrument: Arc<Instrument>,
    pub(crate) slice_budget: Option<SliceBudget>,
    /// The daemon's start, the base of every `milestone:` line.
    pub(crate) started: Instant,
    /// A store of a record: its sources, which are its runtimes, each
    /// consented by being there. `None` for the home store, whose runtimes
    /// come from discovery and `enrollment`.
    pub(crate) sources: Option<Vec<SourceSpec>>,
    /// The daemon's one fresh build at a time, when it serves several stores.
    pub(crate) turns: Option<Arc<Turns>>,
    /// Whether this engine samples the process's memory itself. A daemon of
    /// several stores samples once for all of them.
    pub(crate) memory: bool,
}

/// What an engine hands its transport to serve: the store's own objects and
/// nothing of the daemon's.
pub(crate) struct EngineParts {
    /// The store's projection path: the routes' asset and search roots.
    pub(crate) db: PathBuf,
    pub(crate) projection: Arc<ProjectionReader>,
    pub(crate) search: Fts5SidecarSearch,
    pub(crate) health: Arc<DaemonHealth>,
    pub(crate) consent: Arc<ConsentGate>,
    /// Attached only where the disk cold engine drains boosts.
    pub(crate) boost: Option<Arc<BoostLedger>>,
    pub(crate) commands: Arc<LedgerCommandReader>,
    /// Mirror rows the hub warmed from this store's standing projection.
    pub(crate) warmed: usize,
    /// The engine's stop flag. A stop signal sets it, and the writer finishes
    /// its current commit.
    pub(crate) stop: Arc<AtomicBool>,
    /// Cold control's cancel flag, set with `stop`.
    pub(crate) cancel: Option<Arc<AtomicBool>>,
    /// What the store keeps on disk, read when it is asked.
    pub(crate) footprint: rosetta_server::FootprintSource,
    /// The runtimes the engine reads, said once its consent is settled: a
    /// daemon of one store lists them as its store's sources.
    pub(crate) reading: Arc<crate::stores::set::Reading>,
    /// Where a reload hands the engine a new selection, which its live loop
    /// takes in (`stores::reselect`).
    pub(crate) reselect: std::sync::mpsc::Sender<crate::stores::reselect::ReselectRequest>,
}

/// The daemon's side of an engine.
///
/// [`run`] calls `start` once, when its parts are ready and before it reads
/// anything; `stop` at most once, where it is done serving; and `close` once
/// when it returns, from wherever it returns once `start` was called (a
/// `start` that failed included).
pub(crate) trait Transport {
    /// Serve `parts`. For one store: bind, arm the stop signal, mount the
    /// router, announce, and print the ready line.
    fn start(&mut self, parts: &EngineParts) -> Result<(), String>;
    /// Stop serving and wait until it has stopped. A failed wait is
    /// `server: …` or `server task: …`.
    fn stop(&mut self) -> Result<(), String>;
    /// Release whatever `start` holds for this engine.
    fn close(&mut self);
}

/// Closes the transport when [`run`] returns, wherever it returns from. It is
/// made just before the transport starts, so what `run` made before it (the
/// search worker, the footprint meter, the memory sampler, the store, the
/// lock) is released after what the transport holds, and what `run` makes
/// later is released before: the order `serve` has always shut down in.
struct Opened<'t>(&'t mut dyn Transport);

impl Opened<'_> {
    fn start(&mut self, parts: &EngineParts) -> Result<(), String> {
        self.0.start(parts)
    }

    fn stop(&mut self) -> Result<(), String> {
        self.0.stop()
    }
}

impl Drop for Opened<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Run one store's engine: the projection lock, the mode choice, the store,
/// its search and its health, discovery and consent, then the serve mode the
/// projection calls for, to its last closing line. `hub` is the daemon's; the
/// engine warms it from its store and feeds it every commit.
pub(crate) fn run(
    spec: EngineSpec<'_>,
    hub: &Arc<Hub>,
    transport: &mut dyn Transport,
) -> Result<(), String> {
    let EngineSpec {
        name,
        flags,
        db,
        adapters,
        enrollment,
        opts,
        live,
        instrument,
        slice_budget,
        started,
        sources,
        turns,
        memory,
    } = spec;
    // Every hub call on this thread is made in the store's name, and every
    // `milestone:` line of a named store says it (`serve::named`). The home
    // store's lines are a daemon of one store's, unchanged.
    let _serving = named::serve_as(name);
    let census = match &sources {
        Some(sources) => Census::Sources(sources),
        None => Census::Discover {
            adapters: &adapters,
            enrollment: enrollment.as_ref(),
        },
    };
    // The record is the truth of what is consented, as an enrollment file is.
    let file = enrollment.is_some() || sources.is_some();
    let _projection_lock = projection_lock(&db)?;
    let public_ledgers = ledger_root(flags, &db);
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
        // A named store's RAM projection carries its name, so two engines
        // never share one.
        let uri = match &sources {
            None => format!(
                "file:rosetta-cold-{}-{}?mode=memory&cache=shared",
                std::process::id(),
                now_ms()
            ),
            Some(_) => format!(
                "file:rosetta-cold-{}-{name}-{}?mode=memory&cache=shared",
                std::process::id(),
                now_ms()
            ),
        };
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
    let _memory = memory
        .then(|| {
            crate::ingest_metrics::MemorySampler::start(
                started,
                !warm_live,
                flags.json && flags.profile,
            )
        })
        .flatten();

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
    let paths = crate::footprint::FootprintPaths::serve(&db, &public_ledgers, cold_temp.as_deref());
    let paths = if sources.is_some() {
        paths.with_recovery()
    } else {
        paths
    };
    let footprint = crate::footprint::FootprintMeter::start(paths, projection_reader.clone());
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
    named::set_hide_pending(hub, fresh_fast);
    let consent = Arc::new(ConsentGate::new());
    // Only the disk ColdEngine drains boosts (and closes the ledger when its
    // loop ends). Every other mode attaches none, so the route says queued:false.
    let boost = (progressive && !flags.stop_after_meta).then(|| Arc::new(BoostLedger::new()));
    let warmed = named::warm(hub, store.conn()).map_err(|error| error.to_string())?;
    let search = Fts5SidecarSearch::new(db.clone());
    let search_worker = if fresh_fast {
        Fts5SearchWorker::start_paused(search.clone())
    } else {
        Fts5SearchWorker::start(search.clone())
    };

    let commands = Arc::new(LedgerCommandReader::new(
        public_ledgers.clone(),
        crate::registry(),
    ));
    let (reselect, reselects) = std::sync::mpsc::channel();
    let parts = EngineParts {
        db: db.clone(),
        projection: projection_reader.clone(),
        search: search.clone(),
        health: health.clone(),
        consent: consent.clone(),
        boost: boost.clone(),
        commands: commands.clone(),
        warmed,
        stop: stop.clone(),
        cancel: control.as_ref().map(|control| control.cancel()),
        footprint: footprint.source(),
        reading: Arc::default(),
        reselect,
    };
    // Bound before any ingest work, and ready before control waits or
    // discovery runs. Closed when this returns, from wherever it returns.
    let mut transport = Opened(transport);
    transport.start(&parts)?;

    if !warm_live && let Some(control) = &control {
        if control.pause_requested() {
            control.stopped(None)?;
        }
        if control.wait().is_err() {
            let _ = transport.stop();
            search_worker.stop();
            return Ok(());
        }
    }
    // A build waits for the daemon's one turn before it reads anything; a
    // warm start never waits. It is given back once the build is published.
    let turn = Turn::default();
    if !warm_live && let Some(turns) = &turns {
        let Some(taken) = turns.take(&stop) else {
            let _ = transport.stop();
            search_worker.stop();
            return Ok(());
        };
        turn.hold(taken);
        println!(
            "milestone: build-started elapsed_s={:.2}{}",
            started.elapsed().as_secs_f64(),
            named::milestone_tail(),
        );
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
    let targets = census.targets(&flags.home, &opts, &instrument)?;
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
        .filter(|runtime| !file && runtime.enabled && is_layout_root(&runtime.data_root))
        .map(|runtime| runtime.kind.clone())
        .collect();
    if sources.is_some() {
        // A runtime this store holds that no source of the record names
        // this start is read no further; what it holds stays public.
        for unnamed in persisted_rows
            .iter()
            .filter(|runtime| named::unselected(&opts, &runtime.id))
        {
            eprintln!(
                "{}",
                rosetta_pipeline::MetaReport::no_selection_note(&crate::enroll::runtime_name(
                    &unnamed.kind,
                    None,
                    (!is_layout_root(&unnamed.data_root)).then_some(&unnamed.data_root),
                ))
            );
        }
    }
    for retired in persisted_rows.iter().filter(|runtime| {
        sources.is_none()
            && runtime.enabled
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
    if !file {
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
    // A store's sources are consented by being in the record: a store never
    // waits for a roll call.
    if sources.is_some() {
        consented.extend(targets.iter().map(|target| target.id().to_string()));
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
            let (ids, dropped) = generation_consent(generation, &targets, file, &consented)?;
            for notice in dropped {
                println!("{notice}");
            }
            ids
        }
        None => BTreeSet::new(),
    };
    consented.extend(generation_consented.iter().cloned());
    if file {
        apply_file_consent(&mut store, hub, &persisted_rows, &consented, &opts)?;
    }
    // The roll call lists native layout roots only. A daemon of several
    // stores keeps one roll call of its own (`serve::stores`).
    if sources.is_none() {
        consent.publish_named(
            targets
                .iter()
                .filter(|target| !target.is_enrolled())
                .map(|target| target.roll_call_row(consented.contains(target.id())))
                .collect(),
        );
    }
    if consented.is_empty() && !warm_live && sources.is_none() {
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
            apply_file_consent(&mut store, hub, &persisted_rows, &consented, &opts)?;
        }
        if grant_arrived {
            crate::ingest_metrics::consent_granted(started, flags.json);
        }
    }
    parts.reading.say(consented_targets(&targets, &consented));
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
            flags,
            &db,
            census,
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
            hub,
            &search_worker,
            &search,
            &stop,
            started,
            control.as_ref().expect("cold serve owns a controller"),
            &commands,
            &turn,
            Some(&reselects),
        );
        let (mut store, absorbed) = match outcome {
            Ok(done) => done,
            Err(error) if stop.load(Ordering::SeqCst) => {
                eprintln!(
                    "cold ingest paused — staged raw ledger retained for the next app start ({error})"
                );
                let _ = transport.stop();
                search_worker.stop();
                return Ok(());
            }
            Err(error) => {
                let _ = transport.stop();
                search_worker.stop();
                return Err(error);
            }
        };

        transport.stop()?;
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
            flags,
            &targets,
            &consented,
            &live_opts,
            &live,
            &instrument,
            store,
            &public_ledgers,
            &health,
            hub,
            &search_worker,
            &search,
            &stop,
            Some(&reselects),
        )?;
        transport.stop()?;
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
        let runtime = named::persisted_runtime(target, &opts); // consent, persisted for the next start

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
        for note in meta.selection_notes(&target.name()) {
            eprintln!("{note}");
        }
        let stream_meter = StreamMeter::new(&instrument);
        health.ingest_skim_done(&runtime.id, meta.sessions as u64, meta.files_skimmed as u64);
        // Every skim's lists fan out the moment its batch commits.
        absorb_effects(&mut store, hub)?;
        let roster = files.clone();
        backfills.push(BackfillRuntime {
            adapter,
            runtime,
            name: target.name(),
            root: target.root.clone(),
            discovery_truncated: target.census.walk_truncated,
            events: Box::new(events),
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
        if backfills.is_empty() && sources.is_none() {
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
        let published = absorb_effects(&mut store, hub)?;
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
            crate::unreadable::say(&entry.name, &entry.meta.unreadable);
        }
        while !stop.load(Ordering::SeqCst) {
            std::thread::sleep(CONSENT_POLL);
        }

        transport.stop()?;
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
        hub,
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
        if backfills.is_empty() && sources.is_none() {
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
            "milestone: canonical-ready elapsed_s={:.2}{}",
            started.elapsed().as_secs_f64(),
            named::milestone_tail(),
        );
        turn.release();
        crate::ingest_metrics::after_canonical_ready(started, &instrument);

        // Canonical reads are public now. Let the initial detached generation
        // finish without competing source scans or live SQLite writes; the
        // watchers created before backfill retain every intervening hint.
        await_initial_search(&mut store, &search, &search_worker, &stop)?;
        // The milestone is a claim the sweep harness trusts: a failed or
        // interrupted build must not masquerade as a fast search-ready.
        match search.state().readiness {
            SearchReadiness::Ready => println!(
                "milestone: search-ready elapsed_s={:.2}{}",
                started.elapsed().as_secs_f64(),
                named::milestone_tail(),
            ),
            SearchReadiness::Failed => println!(
                "milestone: search-failed elapsed_s={:.2}{}",
                started.elapsed().as_secs_f64(),
                named::milestone_tail(),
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
                entry.events,
                entry.roster,
                live_opts.clone(),
                live.clone(),
                Some(ledger),
            )
            .with_admission_sources(entry.meta.admission_sources);
            runners.push((identity, runner, 0_u64));
        }
        let published = absorb_effects(&mut store, hub)?;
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
            while let Some(request) = crate::stores::reselect::take(Some(&reselects)) {
                let runners = runners
                    .iter_mut()
                    .map(|(identity, runner, _)| (&*identity, runner));
                crate::stores::reselect::answer(
                    request,
                    runners,
                    &mut store,
                    &instrument,
                    &health,
                    hub,
                )?;
            }
            if store.reprice().map_err(|error| error.to_string())? {
                hub.usage_moved_all();
            }
            for (identity, runner, _) in &mut runners {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                more_hints |= live_step(runner.tick_ready(&mut store, &instrument), &stop)
                    .map_err(|error| error.to_string())?;
                update_live_health(&health, identity, runner);
                absorbed += absorb_effects(&mut store, hub)? as u64;
            }
            search_worker.wake();
            acknowledge_search(&mut store, &search_worker)?;
            absorbed += absorb_effects(&mut store, hub)? as u64;
        }
    } else {
        println!(
            "interrupted during backfill — committed progress retained for resume, shutting down"
        );
    }

    transport.stop()?;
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
