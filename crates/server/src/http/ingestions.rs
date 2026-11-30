use axum::Json;
use axum::extract::{Path, State, rejection::JsonRejection};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rosetta_protocol::{ErrorCode, Ingestion, IngestionAction, IngestionControlRequest};

use std::sync::Arc;

use super::{AppState, Failure};
use crate::ingestion::IngestionControl;

/// The cold run control that answers for run `id`: of the store whose run it
/// is. A daemon of one store has at most one; over several stores each
/// store's engine may hold its own, and the one whose run carries `id`
/// answers. When none does, the first control answers (its own refusal of
/// an unknown id), and with no control at all the daemon has no cold run.
fn control_for(state: &AppState, id: &str) -> Result<Arc<dyn IngestionControl>, Failure> {
    let stores = state.stores.all();
    let controls: Vec<Arc<dyn IngestionControl>> = if stores.len() <= 1 {
        state
            .current()
            .health
            .as_ref()
            .and_then(|health| health.ingestion())
            .cloned()
            .into_iter()
            .collect()
    } else {
        stores
            .iter()
            .filter_map(|store| store.health.as_ref())
            .filter_map(|health| health.ingestion())
            .cloned()
            .collect()
    };
    let first = controls.first().cloned();
    controls
        .into_iter()
        .find(|control| control.snapshot().id == id)
        .or(first)
        .ok_or_else(|| Failure::not_found("this daemon has no cold run"))
}

fn response(run: Ingestion, accepted: bool) -> Response {
    let location = format!("/api/ingestions/{}", run.id);
    (
        if accepted {
            StatusCode::ACCEPTED
        } else {
            StatusCode::OK
        },
        [
            (header::CACHE_CONTROL, "no-store".to_owned()),
            (header::LOCATION, location),
            (header::RETRY_AFTER, "1".to_owned()),
        ],
        Json(run),
    )
        .into_response()
}

pub(super) async fn get(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let result = (|| {
        let control = control_for(&state, &id)?;
        let run = control.snapshot();
        if run.id != id {
            return Err(Failure::not_found("unknown ingestion"));
        }
        Ok(response(run, false))
    })();
    no_store(result.unwrap_or_else(IntoResponse::into_response))
}

pub(super) async fn pause(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    request: Result<Json<IngestionControlRequest>, JsonRejection>,
) -> Response {
    command(state, id, headers, request, IngestionAction::Pause).await
}

pub(super) async fn resume(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    request: Result<Json<IngestionControlRequest>, JsonRejection>,
) -> Response {
    command(state, id, headers, request, IngestionAction::Resume).await
}

async fn command(
    state: AppState,
    id: String,
    headers: HeaderMap,
    request: Result<Json<IngestionControlRequest>, JsonRejection>,
    action: IngestionAction,
) -> Response {
    let result = async {
        let Json(request) =
            request.map_err(|_| Failure::bad_request("expected a JSON expected_revision"))?;
        let field = |name| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| Failure::bad_request(format!("missing {name}")))
        };
        let index = field("x-rosetta-index-id")?;
        let key = field("idempotency-key")?;
        if key.len() != 36
            || !key.bytes().enumerate().all(|(i, byte)| {
                if [8, 13, 18, 23].contains(&i) {
                    byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
        {
            return Err(Failure::bad_request("Idempotency-Key must be a UUID"));
        }
        let control = control_for(&state, &id)?;
        let reply = tokio::task::spawn_blocking(move || {
            control.command(&id, &index, &key, action, request)
        })
        .await
        .map_err(|error| Failure::internal(error.to_string()))?
        .map_err(|error| {
            let status = match error.code {
                ErrorCode::NotFound => StatusCode::NOT_FOUND,
                ErrorCode::ControlCapacity => StatusCode::TOO_MANY_REQUESTS,
                ErrorCode::ShuttingDown => StatusCode::SERVICE_UNAVAILABLE,
                ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
                _ => StatusCode::CONFLICT,
            };
            Failure(status, error)
        })?;
        Ok(response(reply.run, reply.accepted))
    }
    .await;
    no_store(result.unwrap_or_else(IntoResponse::into_response))
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    if response.status() == StatusCode::TOO_MANY_REQUESTS {
        response.headers_mut().insert(
            header::RETRY_AFTER,
            axum::http::HeaderValue::from_static("60"),
        );
    }
    response
}
