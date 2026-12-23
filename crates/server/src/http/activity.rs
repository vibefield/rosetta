//! `GET /api/activity`: which top-level sessions were active in a time window,
//! and the turns that made them so. The sessions come from the hub's mirror
//! (their activity bounds), the turns from one bounded read per session tree
//! ([`rosetta_store::turns::turn_spans`]), made in the store that owns the
//! session: a monitor draws a day of lanes from one ask, never by paging
//! every timeline.
//!
//! Not a grant route: it spans sessions, so it needs the bearer.

use std::collections::HashSet;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::response::Json;
use rosetta_core::rows::{Ms, SessionRow, StreamState};
use rosetta_protocol::{ActivityResponse, ActivitySession};
use rosetta_store::turns::turn_spans_visible;
use serde::Deserialize;

use super::{
    AppState, Failure, ProjectionReader, clamp_limit, now_ms, selector_values, store_err, with_read,
};

/// The widest window one ask may read.
pub const MAX_ACTIVITY_WINDOW_MS: Ms = 7 * 24 * 60 * 60 * 1000;
/// A silence inside a turn is reported once it passes this, unless asked otherwise.
pub const DEFAULT_GAP_MS: Ms = 15 * 60 * 1000;
/// The shortest silence an ask may ask about: finer than this is a timeline read.
pub const MIN_GAP_MS: Ms = 60 * 1000;
/// The most sessions one ask may name.
pub const MAX_ACTIVITY_SESSIONS: usize = 256;
const DEFAULT_ACTIVITY_LIMIT: i64 = 200;

#[derive(Deserialize)]
pub(super) struct ActivityQuery {
    since_ms: Option<Ms>,
    until_ms: Option<Ms>,
    /// Comma-separated top-level session ids to narrow to.
    sessions: Option<String>,
    gap_ms: Option<Ms>,
    limit: Option<i64>,
}

pub(super) async fn activity(
    State(state): State<AppState>,
    Query(query): Query<ActivityQuery>,
) -> Result<Json<ActivityResponse>, Failure> {
    let Some(since_ms) = query.since_ms else {
        return Err(Failure::bad_request("since_ms is required"));
    };
    let until_ms = query.until_ms.unwrap_or_else(now_ms);
    if until_ms <= since_ms || until_ms - since_ms > MAX_ACTIVITY_WINDOW_MS {
        return Err(Failure::bad_request(format!(
            "until_ms must follow since_ms by at most {MAX_ACTIVITY_WINDOW_MS} ms"
        )));
    }
    let gap_ms = query.gap_ms.unwrap_or(DEFAULT_GAP_MS);
    if gap_ms < MIN_GAP_MS {
        return Err(Failure::bad_request(format!(
            "gap_ms must be at least {MIN_GAP_MS}"
        )));
    }
    let named = named_sessions(query.sessions.as_deref())?;
    let limit = clamp_limit(query.limit, DEFAULT_ACTIVITY_LIMIT) as usize;

    // Roots only: a delegated thread's turns are its root's (turn_spans walks
    // the tree). Bounds that miss the window cannot hold a turn inside it.
    let (roots, truncated) = state.hub.recent_sessions(limit, |session| {
        session.parent_session_id.is_none()
            && named
                .as_ref()
                .is_none_or(|ids| ids.contains(session.id.as_str()))
            && session
                .activity
                .is_some_and(|bounds| bounds.last_at >= since_ms && bounds.first_at <= until_ms)
    });

    let mut sessions = Vec::new();
    for (projection, roots) in by_store(&state, roots) {
        sessions.extend(read_turns(projection, roots, since_ms, until_ms, gap_ms).await?);
    }
    sessions.sort_by_key(|(at, _)| *at);
    let sessions = sessions.into_iter().map(|(_, session)| session).collect();
    Ok(Json(ActivityResponse {
        since_ms,
        until_ms,
        gap_ms,
        sessions,
        truncated,
    }))
}

/// The sessions an ask names, when it names any.
pub(super) fn named_sessions(raw: Option<&str>) -> Result<Option<HashSet<&str>>, Failure> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let ids = selector_values(raw, "sessions").collect::<Result<HashSet<_>, _>>()?;
    if ids.len() > MAX_ACTIVITY_SESSIONS {
        return Err(Failure::bad_request(format!(
            "sessions exceeds {MAX_ACTIVITY_SESSIONS} ids"
        )));
    }
    Ok(Some(ids))
}

/// A root beside its place in the answer.
pub(super) type Placed = (usize, SessionRow);

/// Each root beside the store that owns it (the first store when the hub
/// knows no owner), so an ask reads each store once and puts the answers back
/// in the mirror's order.
pub(super) fn by_store(
    state: &AppState,
    roots: Vec<SessionRow>,
) -> Vec<(Arc<ProjectionReader>, Vec<Placed>)> {
    let stores = state.stores.all();
    let mut groups: Vec<(Arc<ProjectionReader>, Vec<Placed>)> = if stores.len() <= 1 {
        vec![(state.current().projection.clone(), Vec::new())]
    } else {
        stores
            .iter()
            .map(|store| (store.projection.clone(), Vec::new()))
            .collect()
    };
    for (at, root) in roots.into_iter().enumerate() {
        let group = if groups.len() == 1 {
            0
        } else {
            state
                .hub
                .owner(&root.id)
                .and_then(|owner| stores.iter().position(|store| store.name == owner))
                .unwrap_or(0)
        };
        groups[group].1.push((at, root));
    }
    groups.retain(|(_, roots)| !roots.is_empty());
    groups
}

/// The turns of `roots` (each beside its place in the answer) from one
/// store's projection. A fresh daemon's Pending rows are not public until
/// their tree's readiness commit, exactly as the timeline route withholds
/// them: a Pending root's turns are withheld, and no admitted root's tree
/// walk counts a Pending member (the mirror's activity bounds hold the same
/// barrier, so a Pending root is normally not selected at all).
async fn read_turns(
    projection: Arc<ProjectionReader>,
    roots: Vec<Placed>,
    since_ms: Ms,
    until_ms: Ms,
    gap_ms: Ms,
) -> Result<Vec<(usize, ActivitySession)>, Failure> {
    let hide_pending = !projection.is_published();
    with_read(projection, move |conn| {
        roots
            .into_iter()
            .map(|(at, session)| {
                let withheld = hide_pending && session.stream_state == StreamState::Pending;
                let turns = if withheld {
                    Vec::new()
                } else {
                    turn_spans_visible(conn, &session.id, since_ms, until_ms, gap_ms, hide_pending)
                        .map_err(store_err)?
                };
                Ok((
                    at,
                    ActivitySession {
                        session,
                        turns,
                        turns_withheld: withheld,
                    },
                ))
            })
            .collect::<Result<Vec<_>, Failure>>()
    })
    .await
}
