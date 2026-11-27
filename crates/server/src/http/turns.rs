//! A session read by turns, over three routes a grant for that session opens:
//! a page of turns, the outline of every turn, and one turn's rows (or one
//! run's range inside it).
//!
//! Each route reads the session's watermark and its turns in one SQLite
//! snapshot. A page keeps the exact-watermark rule: a `watermark` that is not
//! the session's current one answers 410 `cursor_expired`, never a rebase.
//! A session still behind the admission barrier answers with no turn and
//! `withheld: true`. A missing session or turn answers 404 with the code
//! `not_found` in its body, which is how a client tells it from a daemon that
//! has no such route (a bare 404, or a grant's 401 `wrong-route`).

use axum::extract::{Path as UrlPath, Query, State};
use axum::response::Json;
use rusqlite::Connection;

use rosetta_core::rows::StreamState;
use rosetta_protocol::{TimelineCursor, TimelinePage, TurnOutline, TurnPage};
use rosetta_store::{queries, turn_read};

use super::{AppState, Failure, MAX_LIMIT, store_err, with_read};

/// Turns a page answers when the caller names no limit.
const DEFAULT_TURNS: i64 = 20;
/// The most turns one page answers.
const MAX_TURNS: i64 = 100;
/// Rows one turn's page answers when the caller names no limit.
const DEFAULT_TURN_ROWS: i64 = 200;

#[derive(serde::Deserialize)]
pub(super) struct PageQuery {
    limit: Option<i64>,
    before: Option<i64>,
    since: Option<i64>,
    watermark: Option<String>,
}

#[derive(serde::Deserialize)]
pub(super) struct RowsQuery {
    first: Option<i64>,
    last: Option<i64>,
    limit: Option<i64>,
    cursor: Option<String>,
}

/// A limit the caller named, refused outside `1..=max` (a page has a good
/// answer for a bad number: say it).
fn bounded_limit(limit: Option<i64>, default: i64, max: i64) -> Result<i64, Failure> {
    let limit = limit.unwrap_or(default);
    if (1..=max).contains(&limit) {
        Ok(limit)
    } else {
        Err(Failure::bad_request(format!(
            "limit must be between 1 and {max}"
        )))
    }
}

/// The session's gates, read inside the route's one snapshot: 404 when there
/// is no such session, then its watermark, and whether its rows are still
/// withheld behind the admission barrier.
fn session_gate(
    conn: &Connection,
    id: &str,
    hide_pending: bool,
) -> Result<(String, bool), Failure> {
    let Some(state) = queries::session_stream_state(conn, id).map_err(store_err)? else {
        return Err(Failure::not_found(format!("no session {id}")));
    };
    let watermark = queries::session_watermark(conn, id).map_err(store_err)?;
    Ok((watermark, hide_pending && state == StreamState::Pending))
}

/// `GET /api/sessions/{id}/turns`: the newest `limit` turns whose opener is
/// before `before` and at or after `since`, oldest first.
pub(super) async fn page(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Query(query): Query<PageQuery>,
) -> Result<Json<TurnPage>, Failure> {
    let state = super::stores::for_session(&state, &id).await;
    let limit = bounded_limit(query.limit, DEFAULT_TURNS, MAX_TURNS)?;
    let hide_pending = !state.projection.is_published();
    with_read(state.projection.clone(), move |conn| {
        let (watermark, withheld) = session_gate(conn, &id, hide_pending)?;
        if query
            .watermark
            .as_deref()
            .is_some_and(|asked| asked != watermark)
        {
            return Err(Failure::cursor_expired());
        }
        if withheld {
            return Ok(Json(TurnPage {
                session_id: id,
                watermark,
                turns: Vec::new(),
                more_before: false,
                withheld: true,
            }));
        }
        let window =
            turn_read::turn_page(conn, &id, query.before, query.since, limit).map_err(store_err)?;
        Ok(Json(TurnPage {
            session_id: id,
            watermark,
            turns: window.turns,
            more_before: window.more_before,
            withheld: false,
        }))
    })
    .await
}

/// `GET /api/sessions/{id}/turns/outline`: every turn of the session as a
/// mark, oldest first.
pub(super) async fn outline(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<Json<TurnOutline>, Failure> {
    let state = super::stores::for_session(&state, &id).await;
    let hide_pending = !state.projection.is_published();
    with_read(state.projection.clone(), move |conn| {
        let (watermark, withheld) = session_gate(conn, &id, hide_pending)?;
        let turns = if withheld {
            Vec::new()
        } else {
            turn_read::turn_outline(conn, &id).map_err(store_err)?
        };
        Ok(Json(TurnOutline {
            session_id: id,
            watermark,
            turns,
            withheld,
        }))
    })
    .await
}

/// `GET /api/sessions/{id}/turns/{key}/rows`: one turn's rows, oldest first,
/// the newest `limit` of them, paged older by the timeline's own cursor.
/// `first` and `last` narrow the read to one run's range, clamped to the
/// turn's own.
pub(super) async fn rows(
    State(state): State<AppState>,
    UrlPath((id, key)): UrlPath<(String, String)>,
    Query(query): Query<RowsQuery>,
) -> Result<Json<TimelinePage>, Failure> {
    let state = super::stores::for_session(&state, &id).await;
    let limit = bounded_limit(query.limit, DEFAULT_TURN_ROWS, MAX_LIMIT)?;
    let hide_pending = !state.projection.is_published();
    with_read(state.projection.clone(), move |conn| {
        let (watermark, withheld) = session_gate(conn, &id, hide_pending)?;
        let empty = |watermark: String| TimelinePage {
            entries: Vec::new(),
            cursor: None,
            watermark,
        };
        if withheld {
            return Ok(Json(empty(watermark)));
        }
        let Some((turn_first, turn_last)) =
            turn_read::turn_range(conn, &id, &key).map_err(store_err)?
        else {
            return Err(Failure::not_found(format!("no turn {key} in session {id}")));
        };
        let before = match query.cursor.as_deref() {
            None => None,
            Some(text) => {
                let cursor = TimelineCursor::decode(text).ok_or_else(Failure::cursor_expired)?;
                if cursor.session_id != id || cursor.watermark != watermark {
                    return Err(Failure::cursor_expired());
                }
                Some(cursor.before)
            }
        };
        let first = query
            .first
            .map_or(turn_first, |first| first.max(turn_first));
        let last = query.last.map_or(turn_last, |last| last.min(turn_last));
        if first > last {
            return Ok(Json(empty(watermark)));
        }
        let entries =
            queries::timeline_range_visible(conn, &id, first, last, before, limit, hide_pending)
                .map_err(store_err)?;
        // A full page leaves older rows to read, unless its oldest row is the
        // first of the range.
        let cursor = if entries.len() as i64 == limit {
            entries
                .first()
                .filter(|oldest| oldest.ordinal > first)
                .map(|oldest| {
                    TimelineCursor {
                        session_id: id.clone(),
                        before: oldest.ordinal,
                        watermark: watermark.clone(),
                    }
                    .encode()
                })
        } else {
            None
        };
        Ok(Json(TimelinePage {
            entries,
            cursor,
            watermark,
        }))
    })
    .await
}
