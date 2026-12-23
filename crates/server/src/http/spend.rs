//! `GET /api/spend` (ARCHITECTURE §4.1.3): what root sessions and their
//! subagents used and what it cost at list prices, over their whole life and in
//! one window. The sessions come from the hub's mirror, the figures from one
//! read in the store that owns each ([`rosetta_store::spend`]).
//!
//! Not a grant route: it spans sessions, so it needs the bearer.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::response::Json;
use rosetta_core::rows::Ms;
use rosetta_protocol::{SpendPrices, SpendResponse};
use rosetta_store::spend::{SpendAsk, roots_with_usage, session_spend};
use serde::Deserialize;

use super::activity::{by_store, named_sessions};
use super::{AppState, Failure, MAX_LIMIT, ProjectionReader, now_ms, store_err, with_read};

/// The shortest step an ask may ask for.
pub const MIN_STEP_MS: Ms = 1_000;
/// The most steps a window may hold.
pub const MAX_STEPS: Ms = 10_000;

#[derive(Deserialize)]
pub(super) struct SpendQuery {
    since_ms: Option<Ms>,
    until_ms: Option<Ms>,
    step_ms: Option<Ms>,
    /// Comma-separated root session ids to narrow to.
    sessions: Option<String>,
    split: Option<String>,
    #[serde(default)]
    members: bool,
    #[serde(default)]
    worked: bool,
}

pub(super) async fn spend(
    State(state): State<AppState>,
    Query(query): Query<SpendQuery>,
) -> Result<Json<SpendResponse>, Failure> {
    let as_of_ms = now_ms();
    let Some(since) = query.since_ms else {
        return Err(Failure::bad_request("since_ms is required"));
    };
    let until = query.until_ms.unwrap_or(as_of_ms);
    if until <= since {
        return Err(Failure::bad_request("until_ms must follow since_ms"));
    }
    if let Some(step) = query.step_ms
        && (step < MIN_STEP_MS || until.saturating_sub(since) / step > MAX_STEPS)
    {
        return Err(Failure::bad_request(format!(
            "step_ms must be at least {MIN_STEP_MS}, and the window at most {MAX_STEPS} steps"
        )));
    }
    if query.split.as_deref().is_some_and(|split| split != "kind") {
        return Err(Failure::bad_request("split must be kind"));
    }
    let ask = SpendAsk {
        since,
        until,
        step: query.step_ms,
        kinds: query.split.is_some(),
        members: query.members,
        worked: query.worked,
    };
    let named = named_sessions(query.sessions.as_deref())?;

    // The rows of a store that is still being built are not all there yet: it
    // is left out, and the answer says so.
    let stores = projections(&state);
    let mut whole = stores.iter().all(|store| store.is_published());
    if !stores.is_empty() && !stores.iter().any(|store| store.is_published()) {
        return Err(Failure::not_ready(
            "spend is available after canonical publication",
        ));
    }
    let mut spent: HashSet<String> = HashSet::new();
    if named.is_none() {
        for store in stores.into_iter().filter(|store| store.is_published()) {
            spent.extend(
                with_read(store, move |conn| {
                    roots_with_usage(conn, since, until).map_err(store_err)
                })
                .await?,
            );
        }
    }
    let (roots, cut) = state.hub.recent_sessions(MAX_LIMIT as usize, |session| {
        session.id == session.root_session_id
            && match &named {
                Some(ids) => ids.contains(session.id.as_str()),
                None => {
                    spent.contains(&session.id)
                        || session.activity.is_some_and(|bounds| {
                            bounds.last_at >= since && bounds.first_at < until
                        })
                }
            }
    });
    let runtimes: Arc<HashMap<String, String>> = Arc::new(
        state
            .hub
            .runtimes()
            .into_iter()
            .map(|runtime| (runtime.id, runtime.kind))
            .collect(),
    );
    let mut sessions = Vec::new();
    for (projection, roots) in by_store(&state, roots) {
        if !projection.is_published() {
            whole = false;
            continue;
        }
        let runtimes = runtimes.clone();
        sessions.extend(
            with_read(projection, move |conn| {
                roots
                    .into_iter()
                    .map(|(at, root)| {
                        let runtime = runtimes.get(&root.runtime_id).unwrap_or(&root.runtime_id);
                        let spend = session_spend(conn, &root, runtime, &ask).map_err(store_err)?;
                        Ok((at, spend))
                    })
                    .collect::<Result<Vec<_>, Failure>>()
            })
            .await?,
        );
    }
    sessions.sort_by_key(|(at, _)| *at);
    let book = rosetta_pricing::current();
    // A named session that was not found can be in a store still being built.
    let all_named = named.is_some_and(|ids| ids.len() == sessions.len());
    Ok(Json(SpendResponse {
        as_of_ms,
        since_ms: since,
        until_ms: until,
        step_ms: ask.step,
        prices: SpendPrices {
            name: book.version().to_owned(),
            date: book.date[..10].to_owned(),
        },
        truncated: cut || !(whole || all_named),
        sessions: sessions.into_iter().map(|(_, spend)| spend).collect(),
    }))
}

/// Every store this daemon serves.
fn projections(state: &AppState) -> Vec<Arc<ProjectionReader>> {
    let stores = state.stores.all();
    if stores.len() <= 1 && !state.serves_no_store() {
        return vec![state.current().projection.clone()];
    }
    stores
        .iter()
        .map(|store| store.projection.clone())
        .collect()
}
