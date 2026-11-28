//! `/api/status` over a daemon that serves several stores.
//!
//! Every store keeps a [`DaemonHealth`] of its own, so one store's counters
//! never mix with another's. This module folds them into the one answer a
//! reader asks for:
//!
//! - `daemon.stores` says each store's state, phase, readiness and
//!   metadata stamp, in record order;
//! - both runtime lists (`daemon.runtimes`, `daemon.ingest.runtimes`) carry
//!   every store's rows, each tagged with its `store`. One runtime id appears
//!   once per store that has a source over it, so a reader keys the rows by
//!   the pair;
//! - the top-level phase is `live` only when every named store is live,
//!   otherwise the first non-live store's phase in record order, and no new
//!   phase value stands for the fold;
//! - `metadata_ready_at` is the latest of the stores' stamps, and `null` until
//!   every named store has one;
//! - storage is summed, over stores that all measured it;
//! - the top-level `canonical_ready` is true only when every named store's
//!   is, and `artifacts_revision` is the hub's one value over every store.
//!
//! A store that is retired (read, never written) or being deleted is listed
//! but is not "named": it holds no daemon phase back and no readiness.
//!
//! The stores judged are the ones the daemon's control lists, not only the
//! ones the set serves: a store the record names that has no handle in the
//! set (it failed to start, or is being rebuilt) is listed by its row's state,
//! not canonical, with no health of its own.
//!
//! A daemon of one store never comes here (its control lists one store and
//! the set serves it, or it has no control and serves at most one): its
//! status is the one health's snapshot, byte for byte as before, with none of
//! the added fields.
//!
//! `HubStatus` is the hub's, one for the daemon. Its `meta_events` counts the
//! diffs the hub made (a store's warm among them), not the diffs a reader took.

use std::sync::Arc;

use rosetta_core::rows::Ms;
use rosetta_protocol::{
    DaemonMemory, DaemonStatus, DaemonStorage, IngestPhase, IngestProgress, ProjectBackfill,
    StatusResponse, StoreState, StoreStatus, StoresResponse,
};
use rosetta_search::SearchState;
use rosetta_store::{queries, schema};

use super::DaemonHealth;
use crate::http::{AppState, Failure, with_read};
use crate::hub::Hub;
use crate::stores::StoreHandle;

/// The name a split's remnant is served under, read-only, until it is deleted.
const LEGACY_STORE: &str = "_legacy";

/// What the fold reads of one store.
pub(crate) struct StoreFacts {
    pub name: String,
    pub state: StoreState,
    pub canonical_ready: bool,
    pub health: Option<Arc<DaemonHealth>>,
}

impl StoreFacts {
    /// A store the record names, or still serves for a change that is on
    /// its way. A retired or deleting store is not: it is read, not run.
    fn named(&self) -> bool {
        !matches!(self.state, StoreState::Retired | StoreState::Deleting)
    }
}

/// The phase a store with no health of its own is in, from its state alone.
fn phase_of_state(state: StoreState) -> IngestPhase {
    match state {
        StoreState::Live | StoreState::Retired | StoreState::Deleting => IngestPhase::Live,
        StoreState::Starting | StoreState::Failed => IngestPhase::Discovering,
        StoreState::Building | StoreState::Rebuilding | StoreState::Splitting => {
            IngestPhase::Backfilling
        }
    }
}

/// A store's phase: its own health's, except that it never says live while
/// its state says it is not.
fn store_phase(state: StoreState, own: Option<IngestPhase>) -> IngestPhase {
    match own {
        Some(IngestPhase::Live)
            if matches!(
                state,
                StoreState::Starting
                    | StoreState::Building
                    | StoreState::Splitting
                    | StoreState::Rebuilding
                    | StoreState::Failed
            ) =>
        {
            phase_of_state(state)
        }
        Some(phase) => phase,
        None => phase_of_state(state),
    }
}

/// The stores the daemon-wide folds judge: the named ones, or every store
/// when none is named.
fn judged(facts: &[StoreFacts]) -> Vec<&StoreFacts> {
    let named: Vec<&StoreFacts> = facts.iter().filter(|store| store.named()).collect();
    if named.is_empty() {
        facts.iter().collect()
    } else {
        named
    }
}

/// The top-level `canonical_ready`: true only when every named store's is.
pub(crate) fn canonical_ready_of(facts: &[StoreFacts]) -> bool {
    judged(facts).iter().all(|store| store.canonical_ready)
}

/// `daemon` of the status over `facts`, in record order. `None` when no store
/// has a health to read (a state served without an ingest loop).
pub(crate) fn fold(facts: &[StoreFacts], hub: &Hub, now_ms: Ms) -> Option<DaemonStatus> {
    let snapshots: Vec<(&StoreFacts, Option<DaemonStatus>)> = facts
        .iter()
        .map(|store| {
            let snapshot = store
                .health
                .as_ref()
                .map(|health| health.snapshot(hub, now_ms));
            (store, snapshot)
        })
        .collect();
    if snapshots.iter().all(|(_, snapshot)| snapshot.is_none()) {
        return None;
    }

    let started_at = snapshots
        .iter()
        .filter_map(|(_, snapshot)| snapshot.as_ref())
        .map(|snapshot| snapshot.started_at)
        .min()
        .unwrap_or(now_ms);

    let mut runtimes = Vec::new();
    let mut ingest_runtimes = Vec::new();
    let mut stores = Vec::with_capacity(snapshots.len());
    let mut phases = Vec::with_capacity(snapshots.len());
    for (store, snapshot) in &snapshots {
        let own = snapshot.as_ref().map(|snapshot| snapshot.ingest.phase);
        let phase = store_phase(store.state, own);
        phases.push((*store, phase));
        stores.push(StoreStatus {
            name: store.name.clone(),
            state: store.state,
            phase,
            canonical_ready: store.canonical_ready,
            metadata_ready_at: snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.ingest.metadata_ready_at),
        });
        if let Some(snapshot) = snapshot {
            for row in &snapshot.runtimes {
                let mut row = row.clone();
                row.store = Some(store.name.clone());
                runtimes.push(row);
            }
            for row in &snapshot.ingest.runtimes {
                let mut row = row.clone();
                row.store = Some(store.name.clone());
                ingest_runtimes.push(row);
            }
        }
    }

    // Live only when every named store is; else the first one that is not.
    let judged_names: Vec<&str> = judged(facts)
        .iter()
        .map(|store| store.name.as_str())
        .collect();
    let first_not_live = phases
        .iter()
        .find(|(store, phase)| {
            judged_names.contains(&store.name.as_str()) && *phase != IngestPhase::Live
        })
        .map(|(store, phase)| (store.name.clone(), *phase));
    let phase = first_not_live
        .as_ref()
        .map_or(IngestPhase::Live, |(_, phase)| *phase);

    // The latest stamp, once every judged store has one.
    let stamps: Vec<Option<Ms>> = stores
        .iter()
        .filter(|row| judged_names.contains(&row.name.as_str()))
        .map(|row| row.metadata_ready_at)
        .collect();
    let metadata_ready_at = if !stamps.is_empty() && stamps.iter().all(Option::is_some) {
        stamps.into_iter().flatten().max()
    } else {
        None
    };

    // The run is the one of the store that holds the phase back, else the
    // first store that has one.
    let run_of = |name: &str| {
        snapshots
            .iter()
            .find(|(store, _)| store.name == name)
            .and_then(|(_, snapshot)| snapshot.as_ref())
            .and_then(|snapshot| snapshot.ingest.run.clone())
    };
    let run = first_not_live
        .as_ref()
        .and_then(|(name, _)| run_of(name))
        .or_else(|| {
            snapshots
                .iter()
                .filter_map(|(_, snapshot)| snapshot.as_ref())
                .find_map(|snapshot| snapshot.ingest.run.clone())
        });

    let projects = merge_projects(
        snapshots
            .iter()
            .filter_map(|(_, snapshot)| snapshot.as_ref())
            .flat_map(|snapshot| snapshot.ingest.projects.iter()),
    );

    let first = snapshots
        .iter()
        .find_map(|(_, snapshot)| snapshot.as_ref())
        .expect("one store has a snapshot");
    Some(DaemonStatus {
        started_at,
        uptime_ms: u64::try_from(now_ms.saturating_sub(started_at)).unwrap_or(0),
        runtimes,
        hub: first.hub.clone(),
        ingest: IngestProgress {
            phase,
            run,
            metadata_ready_at,
            runtimes: ingest_runtimes,
            projects,
        },
        storage: sum_storage(
            snapshots
                .iter()
                .filter_map(|(_, snapshot)| snapshot.as_ref()),
        ),
        memory: first_memory(
            snapshots
                .iter()
                .filter_map(|(_, snapshot)| snapshot.as_ref()),
        ),
        stores: Some(stores),
    })
}

/// Stores that each hold a project's sessions add up under its id; the rows
/// keep the largest plans first, as one store's board does.
fn merge_projects<'a>(rows: impl Iterator<Item = &'a ProjectBackfill>) -> Vec<ProjectBackfill> {
    let mut merged: Vec<ProjectBackfill> = Vec::new();
    for row in rows {
        match merged
            .iter_mut()
            .find(|held| held.project_id == row.project_id)
        {
            Some(held) => {
                held.sessions_total += row.sessions_total;
                held.sessions_done += row.sessions_done;
                held.bytes_total += row.bytes_total;
                held.bytes_streamed += row.bytes_streamed;
            }
            None => merged.push(row.clone()),
        }
    }
    merged.sort_by_key(|row| std::cmp::Reverse(row.sessions_total));
    merged
}

/// What the daemon keeps, over every store that has a measurer. One store's
/// figure missing leaves the sum unknown, never a part of it, and the date is
/// the oldest measurement's: a figure is never fresher than its stalest part.
fn sum_storage<'a>(snapshots: impl Iterator<Item = &'a DaemonStatus>) -> Option<DaemonStorage> {
    let mut total: Option<DaemonStorage> = None;
    for snapshot in snapshots {
        let part = snapshot.storage?;
        total = Some(match total {
            None => part,
            Some(sum) => DaemonStorage {
                record_bytes: sum.record_bytes + part.record_bytes,
                archive_bytes: sum.archive_bytes + part.archive_bytes,
                search_bytes: sum.search_bytes + part.search_bytes,
                media_bytes: sum.media_bytes + part.media_bytes,
                measured_at: sum.measured_at.min(part.measured_at),
            },
        });
    }
    total
}

/// The process's own memory is one figure, read the same by every health.
fn first_memory<'a>(mut snapshots: impl Iterator<Item = &'a DaemonStatus>) -> Option<DaemonMemory> {
    snapshots.find_map(|snapshot| snapshot.memory)
}

fn now_ms() -> Ms {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as Ms)
        .unwrap_or(0)
}

/// What one store's projection says of itself: its schema is this build's and
/// its canonical rows are whole.
async fn canonical_ready(store: &StoreHandle) -> bool {
    if !store.projection.is_published() {
        return false;
    }
    let read = with_read(store.projection.clone(), |conn| {
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|error| Failure::internal(format!("{error}")))?;
        if version != schema::SCHEMA_VERSION {
            return Ok(false);
        }
        queries::projection_state(conn)
            .map(|state| state.canonical_ready)
            .map_err(|error| Failure::internal(format!("{error}")))
    })
    .await;
    read.unwrap_or(false)
}

/// A store's state: the daemon's own row for it when the daemon answers the
/// store routes, else what its projection shows.
fn state_of(store: &StoreHandle, rows: Option<&StoresResponse>) -> StoreState {
    if let Some(row) = rows.and_then(|rows| rows.stores.iter().find(|row| row.name == store.name)) {
        return row.state;
    }
    if store.name == LEGACY_STORE {
        return StoreState::Retired;
    }
    if store.projection.is_published() {
        StoreState::Live
    } else {
        StoreState::Building
    }
}

/// Whether the daemon's own row for a store, when it answers the store routes,
/// calls it canonical: false while a reload that added or widened one of its
/// sources waits for that source's first inventory. A store with no row has
/// nothing more to say.
fn row_ready(store: &StoreHandle, rows: Option<&StoresResponse>) -> bool {
    rows.and_then(|rows| rows.stores.iter().find(|row| row.name == store.name))
        .is_none_or(|row| row.canonical_ready)
}

/// The daemon's own rows of its stores, when a control answers the store
/// routes; `None` for a state with no control (or a list that did not answer).
pub(crate) async fn store_rows(state: &AppState) -> Option<StoresResponse> {
    let control = state.control.clone()?;
    tokio::task::spawn_blocking(move || control.list())
        .await
        .ok()
}

/// The rows the status judges: a store the record names, or one the set
/// serves. A folder that serves nothing and that the record does not name
/// (a retired folder that could not be read, a store whose delete is under
/// way) is left out.
fn judged_rows<'a>(
    rows: &'a StoresResponse,
    stores: &[Arc<StoreHandle>],
) -> impl Iterator<Item = &'a rosetta_protocol::StoreRow> {
    rows.stores
        .iter()
        .filter(|row| row.named || stores.iter().any(|store| store.name == row.name))
}

/// Whether `/api/status` answers as one store does, byte for byte as before:
/// a state with no control that serves at most one store, or a daemon whose
/// control judges exactly one store and whose set serves it. A daemon that
/// names two stores, one of them failed or being rebuilt, is not one.
pub(crate) fn answers_as_one_store(state: &AppState, rows: Option<&StoresResponse>) -> bool {
    let stores = state.stores.all();
    match rows {
        Some(rows) => {
            let judged: Vec<&rosetta_protocol::StoreRow> = judged_rows(rows, &stores).collect();
            matches!(
                (judged.as_slice(), stores.as_slice()),
                ([row], [store]) if row.name == store.name
            )
        }
        None if state.control.is_some() => stores.len() == 1,
        None => stores.len() <= 1,
    }
}

/// `GET /api/status` for a state that serves more than one store, or whose
/// control names a store its set does not serve. `rows` are the control's
/// (`store_rows`).
pub(crate) async fn status_across_stores(
    state: &AppState,
    rows: Option<StoresResponse>,
) -> StatusResponse {
    let stores = state.stores.all();
    let mut facts = Vec::with_capacity(stores.len());
    // A state given a health of its own, and none per store, speaks for its
    // first store.
    let health_of = |at: usize, store: &StoreHandle| {
        store
            .health
            .clone()
            .or_else(|| if at == 0 { state.health.clone() } else { None })
    };
    // The control's rows in their order, each with its handle when the set
    // serves it; then any store the set serves that no row names.
    if let Some(rows) = rows.as_ref() {
        for row in judged_rows(rows, &stores) {
            match stores.iter().position(|store| store.name == row.name) {
                Some(at) => {
                    let store = &stores[at];
                    facts.push(StoreFacts {
                        name: store.name.clone(),
                        state: row.state,
                        canonical_ready: canonical_ready(store).await && row.canonical_ready,
                        health: health_of(at, store),
                    });
                }
                None => facts.push(StoreFacts {
                    name: row.name.clone(),
                    state: row.state,
                    canonical_ready: false,
                    health: None,
                }),
            }
        }
    }
    for (at, store) in stores.iter().enumerate() {
        if facts.iter().any(|fact| fact.name == store.name) {
            continue;
        }
        facts.push(StoreFacts {
            name: store.name.clone(),
            state: state_of(store, rows.as_ref()),
            canonical_ready: canonical_ready(store).await && row_ready(store, rows.as_ref()),
            health: health_of(at, store),
        });
    }
    let daemon = fold(&facts, &state.hub, now_ms());
    if !crate::http::stores::any_published(state) {
        return StatusResponse {
            protocol_version: rosetta_protocol::PROTOCOL_VERSION,
            schema_version: schema::SCHEMA_VERSION,
            canonical_ready: false,
            search: SearchState::building(),
            daemon,
            artifacts_revision: None,
        };
    }
    StatusResponse {
        protocol_version: rosetta_protocol::PROTOCOL_VERSION,
        schema_version: schema::SCHEMA_VERSION,
        canonical_ready: canonical_ready_of(&facts),
        search: crate::http::stores::search_backend(state).state(),
        daemon,
        artifacts_revision: state.hub.library_revision(),
    }
}
