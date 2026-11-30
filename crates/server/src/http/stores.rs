//! The store routes, and which store answers for one session.
//!
//! - `GET /api/stores`, `GET /api/stores/{name}/sessions`,
//!   `POST /api/enrollment/reload` and `POST /api/stores/{name}/delete` are
//!   answered by the daemon's [`StoreControl`]. They need the daemon's bearer:
//!   no grant opens them. A state with no control (one store, a static reader)
//!   lists its stores and their sessions from what it serves, refuses a reload
//!   (its sets are not read from a record) and deletes nothing.
//! - [`for_session`] is how every per-session read finds its store: the store
//!   that owns the session (the hub's owner rule: the first store in record
//!   order that holds it listed and published), else the first store whose
//!   projection holds a row for it, else the first store.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::Json;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use rosetta_protocol::{
    ApiError, DeleteStoreResponse, ErrorCode, ReloadResponse, StoreRow, StoreSession,
    StoreSessionsResponse, StoreState, StoresResponse,
};
use rosetta_search::{CompositeSearch, KeepHit, SearchBackend, SearchHit};
use rosetta_store::queries;

use super::{AppState, Failure, with_read};
use crate::stores::{ControlError, HOME_STORE, StoreControl, StoreHandle};

/// Sessions one page of a store's sessions answers when none is named.
const MAX_STORE_SESSIONS: usize = 5_000;
/// A reload waits this long for its newly selected sessions by default.
const DEFAULT_RELOAD_WAIT_MS: u64 = 2_000;
/// The longest a reload may be asked to wait.
const MAX_RELOAD_WAIT_MS: u64 = 10_000;

fn failure(status: StatusCode, code: ErrorCode, message: String) -> Failure {
    Failure(
        status,
        ApiError {
            details: None,
            code,
            message,
        },
    )
}

impl From<ControlError> for Failure {
    fn from(error: ControlError) -> Self {
        let message = error.to_string();
        match error {
            ControlError::Invalid(_) => Failure::bad_request(message),
            ControlError::Conflict(_) => {
                failure(StatusCode::CONFLICT, ErrorCode::InvalidTransition, message)
            }
            ControlError::NotFound(_) => Failure::not_found(message),
            ControlError::ShuttingDown => failure(
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorCode::ShuttingDown,
                message,
            ),
            ControlError::Internal(_) => Failure::internal(message),
        }
    }
}

/// Run one call of the daemon's control off the async pool: a reload waits
/// for its sessions, a delete for its engine to stop.
async fn control<T, F>(control: Arc<dyn StoreControl>, call: F) -> Result<T, Failure>
where
    T: Send + 'static,
    F: FnOnce(&dyn StoreControl) -> Result<T, ControlError> + Send + 'static,
{
    tokio::task::spawn_blocking(move || call(control.as_ref()))
        .await
        .map_err(|error| Failure::internal(format!("store control task failed: {error}")))?
        .map_err(Failure::from)
}

/// `GET /api/stores`.
pub(super) async fn list(State(state): State<AppState>) -> Result<Json<StoresResponse>, Failure> {
    match state.control.clone() {
        Some(daemon) => control(daemon, |control| Ok(control.list()))
            .await
            .map(Json),
        None => Ok(Json(served_stores(&state))),
    }
}

/// A state with no control: one row for each store it serves, format 1.
fn served_stores(state: &AppState) -> StoresResponse {
    let stores = state
        .stores
        .all()
        .iter()
        .map(|store| {
            let published = store.projection.is_published();
            StoreRow {
                name: store.name.clone(),
                state: if published {
                    StoreState::Live
                } else {
                    StoreState::Building
                },
                named: true,
                sources: Vec::new(),
                sessions: state.hub.owned_count(&store.name) as u64,
                bytes: None,
                measured_at: None,
                canonical_ready: published,
                search: store.search.state(),
                error: None,
            }
        })
        .collect();
    StoresResponse {
        format: 1,
        stores,
        legacy: None,
        split: None,
    }
}

#[derive(serde::Deserialize)]
pub(super) struct SessionsQuery {
    limit: Option<i64>,
    cursor: Option<String>,
}

/// `GET /api/stores/{name}/sessions`.
pub(super) async fn sessions(
    State(state): State<AppState>,
    UrlPath(name): UrlPath<String>,
    Query(query): Query<SessionsQuery>,
) -> Result<Json<StoreSessionsResponse>, Failure> {
    let limit = query.limit.unwrap_or(MAX_STORE_SESSIONS as i64);
    if !(1..=MAX_STORE_SESSIONS as i64).contains(&limit) {
        return Err(Failure::bad_request(format!(
            "limit must be between 1 and {MAX_STORE_SESSIONS}"
        )));
    }
    let limit = limit as usize;
    match state.control.clone() {
        Some(daemon) => control(daemon, move |control| {
            control.sessions(&name, query.cursor.as_deref(), limit)
        })
        .await
        .map(Json),
        None => served_sessions(&state, &name, query.cursor.as_deref(), limit).map(Json),
    }
}

/// A state with no control: the top-level sessions a store it serves owns,
/// read from the hub's mirror, ordered by session id. The cursor is the last
/// id answered, encoded.
fn served_sessions(
    state: &AppState,
    name: &str,
    cursor: Option<&str>,
    limit: usize,
) -> Result<StoreSessionsResponse, Failure> {
    if state.stores.get(name).is_none() {
        return Err(Failure::not_found(format!("no store {name}")));
    }
    let after = match cursor {
        None => None,
        Some(text) => Some(
            URL_SAFE_NO_PAD
                .decode(text)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .ok_or_else(|| Failure::bad_request("that cursor is not one this route gave"))?,
        ),
    };
    let runtimes = state.hub.runtimes();
    let mut rows: Vec<StoreSession> = state
        .hub
        .sessions()
        .into_iter()
        .filter(|session| session.parent_session_id.is_none())
        .filter(|session| {
            after
                .as_deref()
                .is_none_or(|after| session.id.as_str() > after)
        })
        .filter(|session| state.hub.owner(&session.id).as_deref() == Some(name))
        .map(|session| StoreSession {
            kind: runtimes
                .iter()
                .find(|runtime| runtime.id == session.runtime_id)
                .map(|runtime| runtime.kind.clone())
                .unwrap_or_default(),
            root: None,
            runtime_id: session.runtime_id,
            native_session_id: session.native_session_id,
            session_id: session.id,
            cwd: session.cwd,
            first_at: Some(session.started_at),
            last_at: Some(session.updated_at),
            bytes: None,
        })
        .collect();
    rows.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    let next = (rows.len() > limit).then(|| URL_SAFE_NO_PAD.encode(&rows[limit - 1].session_id));
    rows.truncate(limit);
    Ok(StoreSessionsResponse {
        name: name.to_owned(),
        sessions: rows,
        next,
    })
}

#[derive(serde::Deserialize)]
pub(super) struct ReloadQuery {
    wait_ms: Option<u64>,
}

/// `POST /api/enrollment/reload`. The route takes nothing from the request's
/// body, yet reads it whole (`_body`) before it starts: unread, a body that
/// crosses after the head is still in the socket when the answer closes the
/// connection, the connection is then reset instead of closed, and a client
/// can lose the answer to the reset (macOS does).
pub(super) async fn reload(
    State(state): State<AppState>,
    Query(query): Query<ReloadQuery>,
    _body: Bytes,
) -> Result<Json<ReloadResponse>, Failure> {
    let wait = query.wait_ms.unwrap_or(DEFAULT_RELOAD_WAIT_MS);
    if wait > MAX_RELOAD_WAIT_MS {
        return Err(Failure::bad_request(format!(
            "wait_ms must be between 0 and {MAX_RELOAD_WAIT_MS}"
        )));
    }
    let Some(daemon) = state.control.clone() else {
        return Err(Failure::bad_request(
            "this daemon reads no enrollment record to reload",
        ));
    };
    control(daemon, move |control| {
        control.reload(Duration::from_millis(wait))
    })
    .await
    .map(Json)
}

/// `POST /api/stores/{name}/delete`. Its body is read whole and unused, as
/// the reload's is.
pub(super) async fn delete(
    State(state): State<AppState>,
    UrlPath(name): UrlPath<String>,
    _body: Bytes,
) -> Result<Json<DeleteStoreResponse>, Failure> {
    let Some(daemon) = state.control.clone() else {
        return Err(if name == HOME_STORE {
            Failure::bad_request("the home store is deleted with its data root, never alone")
        } else {
            Failure::not_found(format!("no store {name}"))
        });
    };
    control(daemon, move |control| control.delete(&name))
        .await
        .map(Json)
}

/// The store that answers for `session_id`: its owner by the hub's rule,
/// else the first store whose projection holds a row for it, else the first
/// store. `None` only when the state serves no store.
pub(crate) async fn store_for(state: &AppState, session_id: &str) -> Option<Arc<StoreHandle>> {
    let stores = state.stores.all();
    if let Some(owner) = state.hub.owner(session_id)
        && let Some(store) = stores.iter().find(|store| store.name == owner)
    {
        return Some(store.clone());
    }
    if stores.len() > 1 {
        for store in &stores {
            let id = session_id.to_owned();
            let holds = with_read(store.projection.clone(), move |conn| {
                queries::session_stream_state(conn, &id)
                    .map(|state| state.is_some())
                    .map_err(|error| Failure::internal(error.to_string()))
            })
            .await
            .unwrap_or(false);
            if holds {
                return Some(store.clone());
            }
        }
    }
    stores.into_iter().next()
}

/// The state a per-session read runs with: the answering store's projection,
/// search, renditions, command reader, health and boost in place of the
/// state's own. A state that serves no store answers as it does now
/// (`AppState::current`): a daemon left with none finds no session.
pub(crate) async fn for_session(state: &AppState, session_id: &str) -> AppState {
    match store_for(state, session_id).await {
        Some(store) => state.scoped(&store),
        None => state.current(),
    }
}

/// The search a state answers with. One store (or none): that store's own
/// backend as the set holds it now (`AppState::current`), so one store
/// answers today's JSON, and a daemon left with no store is ready and finds
/// nothing. Several: one backend over every store's, in store
/// order, that keeps a hit only from the store that owns its session (a hit
/// of a session the hub does not know is kept).
pub(crate) fn search_backend(state: &AppState) -> Arc<dyn SearchBackend> {
    let stores = state.stores.all();
    if stores.len() <= 1 {
        return state.current().search.clone();
    }
    let hub = state.hub.clone();
    let keep: Arc<KeepHit> = Arc::new(move |store: &str, hit: &SearchHit| {
        hub.owner(&hit.session_id)
            .is_none_or(|owner| owner == store)
    });
    Arc::new(CompositeSearch::new(
        stores
            .iter()
            .map(|store| (store.name.clone(), store.search.clone()))
            .collect(),
        keep,
    ))
}

/// Whether a state reads a published projection: its one store's as the set
/// holds it now, or, over several stores, any store's (a store still building
/// is searched as building).
pub(crate) fn any_published(state: &AppState) -> bool {
    let stores = state.stores.all();
    if stores.len() <= 1 {
        return state.current().projection.is_published();
    }
    stores.iter().any(|store| store.projection.is_published())
}
