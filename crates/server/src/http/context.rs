//! `GET /api/sessions/{id}/context`: what a session's context window held at
//! its model's last request, part by part.
//!
//! No projection holds it. The agent's own record says it, and the daemon
//! reads that record when somebody asks, through its [`SessionContextProbe`];
//! the server knows no agent. A session and its runtime come from the hub's
//! mirror.
//!
//! A read grant for the session opens it, as it opens the session's text.

use axum::extract::{Path as UrlPath, State};
use axum::response::Json;

use rosetta_protocol::{ContextUnavailable, SessionContextResponse};

use super::{AppState, Failure};

/// What a session's agent wrote of its context window, asked by the route.
/// The daemon answers from its adapters; nothing here opens a file of an
/// agent's.
pub trait SessionContextProbe: Send + Sync {
    /// For one session, named by its agent `kind`, the `data_root` its
    /// runtime's id is minted from, and the agent's own id for it.
    fn context(
        &self,
        kind: &str,
        data_root: &str,
        native_session_id: &str,
    ) -> SessionContextResponse;
}

/// `GET /api/sessions/{id}/context`.
pub(super) async fn read(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<Json<SessionContextResponse>, Failure> {
    let Some(session) = state.hub.session(&id) else {
        return Err(Failure::not_found(format!("no session {id}")));
    };
    let Some(probe) = state.session_context.clone() else {
        return Ok(Json(SessionContextResponse::Unavailable {
            reason: ContextUnavailable::Unsupported,
            retryable: false,
        }));
    };
    let runtimes = state.hub.runtimes();
    let Some(runtime) = runtimes.into_iter().find(|r| r.id == session.runtime_id) else {
        // The mirror takes a session's runtime in on its own; until it has,
        // there is no root to look in.
        return Ok(Json(SessionContextResponse::Unavailable {
            reason: ContextUnavailable::Missing,
            retryable: true,
        }));
    };
    // The record is a file of the agent's, and may be a long one: off the
    // async pool.
    tokio::task::spawn_blocking(move || {
        probe.context(
            &runtime.kind,
            &runtime.data_root,
            &session.native_session_id,
        )
    })
    .await
    .map(Json)
    .map_err(|error| Failure::internal(format!("session context task failed: {error}")))
}
