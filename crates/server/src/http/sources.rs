//! `GET /api/session-sources`: whether agents still hold the sessions this
//! daemon has read.
//!
//! The daemon keeps a session whose agent no longer has it, and reads it as
//! before. An agent continues a session only from its own copy, so a host
//! asks here before it offers that. The route reads no projection: a session
//! and its runtime come from the hub's mirror, and what an agent's root holds
//! comes from the daemon's [`SessionSourceProbe`], which knows the agents'
//! names. The server holds no adapter, so with no probe every answer is
//! `null`.
//!
//! Bearer only: the answer says what is on this machine's disk, which no
//! session grant reads.

use std::collections::HashMap;

use axum::extract::{Query, State};
use axum::response::Json;

use rosetta_protocol::{SessionSource, SessionSourcesResponse};

use super::{AppState, Failure, selector_values};

/// Sessions one call may ask about.
pub const MAX_SESSION_SOURCES: usize = 256;

/// What the agents' own roots hold, asked by the route. The daemon answers
/// from its adapters; nothing here opens a file of an agent's.
pub trait SessionSourceProbe: Send + Sync {
    /// For one runtime, named by its agent `kind` and the `data_root` its id
    /// is minted from, whether each of `native_session_ids` has its own
    /// transcript in that root now: one answer per id, in order. `None`: it
    /// cannot say. `fresh` asks for a look made after the call began; without
    /// it an answer may be a little old.
    fn present(
        &self,
        kind: &str,
        data_root: &str,
        native_session_ids: &[String],
        fresh: bool,
    ) -> Vec<Option<bool>>;
}

#[derive(serde::Deserialize)]
pub(super) struct SourcesQuery {
    /// Comma-separated canonical session ids.
    session_id: Option<String>,
    /// `1`: look at the roots again before answering.
    fresh: Option<u8>,
}

/// `GET /api/session-sources`.
pub(super) async fn list(
    State(state): State<AppState>,
    Query(query): Query<SourcesQuery>,
) -> Result<Json<SessionSourcesResponse>, Failure> {
    let raw = query
        .session_id
        .as_deref()
        .ok_or_else(|| Failure::bad_request("session_id names the sessions to ask about"))?;
    let asked = selector_values(raw, "session_id").collect::<Result<Vec<_>, _>>()?;
    if asked.len() > MAX_SESSION_SOURCES {
        return Err(Failure::bad_request(format!(
            "session_id exceeds {MAX_SESSION_SOURCES} ids"
        )));
    }
    let fresh = match query.fresh {
        None | Some(0) => false,
        Some(1) => true,
        Some(_) => return Err(Failure::bad_request("fresh is 0 or 1")),
    };

    // Each asked session the mirror holds, under the runtime that names its
    // root. A session whose runtime the mirror does not hold has no root to
    // look in, and is answered `null`.
    let runtimes: HashMap<String, (String, String)> = state
        .hub
        .runtimes()
        .into_iter()
        .map(|runtime| (runtime.id, (runtime.kind, runtime.data_root)))
        .collect();
    let mut sources = Vec::with_capacity(asked.len());
    let mut by_root: HashMap<(String, String), Vec<(usize, String)>> = HashMap::new();
    for id in asked {
        let Some(session) = state.hub.session(id) else {
            continue;
        };
        if let Some(root) = runtimes.get(&session.runtime_id) {
            by_root
                .entry(root.clone())
                .or_default()
                .push((sources.len(), session.native_session_id));
        }
        sources.push(SessionSource {
            session_id: session.id,
            present: None,
        });
    }
    let Some(probe) = state.session_sources.clone() else {
        return Ok(Json(SessionSourcesResponse { sources }));
    };
    // A look walks a directory tree: off the async pool, one root at a time.
    let answered = tokio::task::spawn_blocking(move || {
        let mut answered = Vec::new();
        for ((kind, data_root), sessions) in by_root {
            let (slots, natives): (Vec<usize>, Vec<String>) = sessions.into_iter().unzip();
            let present = probe.present(&kind, &data_root, &natives, fresh);
            answered.extend(slots.into_iter().zip(present));
        }
        answered
    })
    .await
    .map_err(|error| Failure::internal(format!("session sources task failed: {error}")))?;
    for (slot, present) in answered {
        sources[slot].present = present;
    }
    Ok(Json(SessionSourcesResponse { sources }))
}
