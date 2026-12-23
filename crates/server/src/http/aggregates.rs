//! The aggregates: a project's heatmap, its usage by model and by hour, one
//! day's usage, its contribution rows, and the price book's coverage.
//!
//! Each is a fold over a store's derived rollups. A daemon of one store
//! answers from it exactly as before. Over several stores each store is read
//! on its own and the figures are summed by their key (a day, a model, an
//! hour); a contribution row is a session's, so it is kept only from the
//! store that owns the session, as search keeps a hit. Every store must be
//! published first: while any is not, the aggregate answers `not_ready`, as
//! one unpublished store always did.
//!
//! A session two stores both hold (a move between its copy and the purge of
//! the old one) is counted by each in the day, model and hour figures: the
//! store reads take no session to leave out. Its contribution row is the
//! owner's alone.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path as UrlPath, Query, State};
use axum::response::Json;
use rosetta_protocol::{
    ContributionResponse, DayUsageResponse, HeatmapResponse, PriceBook, PricingResponse,
    PricingSource, UnpricedModel, UsageResponse,
};
use rosetta_store::queries::{self, HeatmapDay, HourTotal, ModelDay, ModelHour, Spend};

use super::{AppState, Failure, ProjectionReader, store_err, with_read};

/// Reserved transport id for the client-only bucket of sessions whose source
/// format exposes no workspace. It is a query scope, never a canonical row.
const UNASSIGNED_PROJECT_ID: &str = "__rosetta_unassigned__";

/// Global aggregates are deliberately outside the progressive RAM surface.
/// A project/session/timeline read is bounded and useful while cold ingest
/// advances; a heatmap or contribution fold scans cross-session derived data
/// and can starve the sole shared-cache writer. Canonical publication is the
/// exact seam where these reads become both stable and safe.
fn require_canonical_aggregates(projection: &ProjectionReader) -> Result<(), Failure> {
    if projection.is_published() {
        Ok(())
    } else {
        Err(Failure::not_ready(
            "global aggregates are available after canonical publication",
        ))
    }
}

/// The stores an aggregate reads, by name, in record order: the state's own
/// projection when it serves one store (or none), else every store. Refused
/// with `not_ready` while any of them is unpublished.
fn published(state: &AppState) -> Result<Vec<(String, Arc<ProjectionReader>)>, Failure> {
    let stores = state.stores.all();
    // A daemon left with no store sums nothing.
    if state.serves_no_store() {
        return Ok(Vec::new());
    }
    if stores.len() <= 1 {
        // The one store as the set holds it now (`AppState::current`).
        let state = &state.current();
        require_canonical_aggregates(&state.projection)?;
        let name = stores
            .first()
            .map(|store| store.name.clone())
            .unwrap_or_default();
        return Ok(vec![(name, state.projection.clone())]);
    }
    for store in &stores {
        require_canonical_aggregates(&store.projection)?;
    }
    Ok(stores
        .iter()
        .map(|store| (store.name.clone(), store.projection.clone()))
        .collect())
}

/// One read per store, in order: each store's answer beside its name.
async fn read_each<T, F>(
    stores: Vec<(String, Arc<ProjectionReader>)>,
    read: F,
) -> Result<Vec<(String, T)>, Failure>
where
    T: Send + 'static,
    F: Fn(&rusqlite::Connection) -> Result<T, Failure> + Clone + Send + 'static,
{
    let mut answers = Vec::with_capacity(stores.len());
    for (name, projection) in stores {
        let read = read.clone();
        answers.push((name, with_read(projection, move |conn| read(conn)).await?));
    }
    Ok(answers)
}

/// Two cost figures added: unknown only when neither is known.
fn add_cost(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    match (left, right) {
        (None, None) => None,
        (left, right) => Some(left.unwrap_or(0).saturating_add(right.unwrap_or(0))),
    }
}

/// `spend` with `more` added to it.
fn add_spend(spend: &mut Spend, more: &Spend) {
    spend.cost_micro_usd = add_cost(spend.cost_micro_usd, more.cost_micro_usd);
    spend.billed_micro_usd = add_cost(spend.billed_micro_usd, more.billed_micro_usd);
    spend.unpriced_tokens = spend.unpriced_tokens.saturating_add(more.unpriced_tokens);
    spend.unrecorded_output = spend
        .unrecorded_output
        .saturating_add(more.unrecorded_output);
    spend.reported_cost_adjustment_micro_usd = spend
        .reported_cost_adjustment_micro_usd
        .saturating_add(more.reported_cost_adjustment_micro_usd);
}

/// Every store's rows summed by `key`, in key order: the order each store's
/// own read answers in.
fn sum_by<K: Ord, R>(
    stores: Vec<Vec<R>>,
    key: impl Fn(&R) -> K,
    add: impl Fn(&mut R, &R),
) -> Vec<R> {
    let mut summed: BTreeMap<K, R> = BTreeMap::new();
    for row in stores.into_iter().flatten() {
        match summed.entry(key(&row)) {
            std::collections::btree_map::Entry::Occupied(mut held) => add(held.get_mut(), &row),
            std::collections::btree_map::Entry::Vacant(free) => {
                free.insert(row);
            }
        }
    }
    summed.into_values().collect()
}

fn add_day(day: &mut HeatmapDay, more: &HeatmapDay) {
    day.tokens = day.tokens.saturating_add(more.tokens);
    add_spend(&mut day.spend, &more.spend);
}

fn add_model_day(day: &mut ModelDay, more: &ModelDay) {
    day.tokens = day.tokens.saturating_add(more.tokens);
    add_spend(&mut day.spend, &more.spend);
}

fn add_hour(hour: &mut HourTotal, more: &HourTotal) {
    hour.tokens = hour.tokens.saturating_add(more.tokens);
    add_spend(&mut hour.spend, &more.spend);
}

fn add_model_hour(hour: &mut ModelHour, more: &ModelHour) {
    hour.tokens = hour.tokens.saturating_add(more.tokens);
}

fn project_scope(id: &str) -> Option<&str> {
    (id != UNASSIGNED_PROJECT_ID).then_some(id)
}

#[derive(serde::Deserialize)]
pub(super) struct HeatmapQuery {
    since_ms: Option<i64>,
    offset_minutes: Option<i32>,
}

pub(super) async fn heatmap(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Query(query): Query<HeatmapQuery>,
) -> Result<Json<HeatmapResponse>, Failure> {
    let stores = published(&state)?;
    let since_ms = query.since_ms.unwrap_or(0);
    let offset_minutes = query.offset_minutes.unwrap_or(0);
    let answers = read_each(stores, move |conn| {
        queries::heatmap_days_in_timezone_for_scope(
            conn,
            project_scope(&id),
            since_ms,
            offset_minutes,
        )
        .map_err(store_err)
    })
    .await?;
    let days = sum_by(
        answers.into_iter().map(|(_, days)| days).collect(),
        |day| day.day.clone(),
        add_day,
    );
    Ok(Json(HeatmapResponse { days }))
}

/// The heatmap figure's decomposition: per-model days plus an hour-of-day
/// profile, both over the same `since_ms` window in the same offset — so
/// every number here sums back to a `/heatmap` figure exactly.
pub(super) async fn usage(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Query(query): Query<HeatmapQuery>,
) -> Result<Json<UsageResponse>, Failure> {
    let stores = published(&state)?;
    let since_ms = query.since_ms.unwrap_or(0);
    let offset_minutes = query.offset_minutes.unwrap_or(0);
    let answers = read_each(stores, move |conn| {
        let project_id = project_scope(&id);
        let models =
            queries::model_days_in_timezone_for_scope(conn, project_id, since_ms, offset_minutes)
                .map_err(store_err)?;
        let hours =
            queries::hour_profile_in_timezone_for_scope(conn, project_id, since_ms, offset_minutes)
                .map_err(store_err)?;
        Ok((models, hours))
    })
    .await?;
    let (models, hours): (Vec<_>, Vec<_>) = answers.into_iter().map(|(_, both)| both).unzip();
    Ok(Json(UsageResponse {
        models: sum_by(
            models,
            |day| (day.day.clone(), day.model.clone()),
            add_model_day,
        ),
        hours: sum_by(hours, |hour| hour.hour, add_hour),
    }))
}

#[derive(serde::Deserialize)]
pub(super) struct DayUsageQuery {
    day: String,
    offset_minutes: Option<i32>,
}

pub(super) async fn day_usage(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Query(query): Query<DayUsageQuery>,
) -> Result<Json<DayUsageResponse>, Failure> {
    let stores = published(&state)?;
    let offset = query.offset_minutes.unwrap_or(0);
    let day = query.day;
    let read_day = day.clone();
    let answers = read_each(stores, move |conn| {
        let normalized: Option<String> = conn
            .query_row("SELECT date(?1, '+0 days')", [&read_day], |row| row.get(0))
            .map_err(|error| store_err(error.into()))?;
        if read_day.len() != 10
            || normalized.as_deref() != Some(read_day.as_str())
            || !(-840..=840).contains(&offset)
        {
            return Err(Failure::bad_request(
                "Expected a YYYY-MM-DD date and an offset between -840 and 840 minutes",
            ));
        }
        queries::model_hours_for_day_in_timezone_for_scope(
            conn,
            project_scope(&id),
            &read_day,
            offset,
        )
        .map_err(store_err)
    })
    .await?;
    Ok(Json(DayUsageResponse {
        day,
        models: sum_by(
            answers.into_iter().map(|(_, models)| models).collect(),
            |hour| (hour.hour, hour.model.clone()),
            add_model_hour,
        ),
    }))
}

/// The price book behind every cost figure, and the pricing version the open
/// projection's rollup was priced with. Its coverage report reads the
/// same `usage_bucket` rollup the other aggregates do, which an unpublished
/// RAM build has not folded yet, so it shares their gate.
///
/// Over several stores the coverage is summed by model (its first hour the
/// earliest, its last the latest), and the projection's version is the first
/// store's in record order that differs from the catalog's, else the one they
/// share: a store not yet re-priced is said.
pub(super) async fn pricing(
    State(state): State<AppState>,
) -> Result<Json<PricingResponse>, Failure> {
    let stores = published(&state)?;
    let answers = read_each(stores, |conn| {
        let version = rosetta_store::pricing::stored_version(conn).map_err(store_err)?;
        // The coverage report: a model the catalog cannot price shows up here
        // the day it is first used.
        let unpriced = queries::unpriced_models(conn).map_err(store_err)?;
        Ok((version, unpriced))
    })
    .await?;
    let book = rosetta_pricing::current();
    let catalog_version = book.version().to_owned();
    let versions: Vec<Option<String>> = answers
        .iter()
        .map(|(_, (version, _))| version.clone())
        .collect();
    let projection_version = versions
        .iter()
        .find(|version| version.as_deref() != Some(catalog_version.as_str()))
        .or(versions.first())
        .cloned()
        .flatten();
    let mut by_model: BTreeMap<String, (i64, i64, i64)> = BTreeMap::new();
    for (model, tokens, first_hour_ms, last_hour_ms) in
        answers.into_iter().flat_map(|(_, (_, unpriced))| unpriced)
    {
        let held = by_model
            .entry(model)
            .or_insert((0, first_hour_ms, last_hour_ms));
        held.0 = held.0.saturating_add(tokens);
        held.1 = held.1.min(first_hour_ms);
        held.2 = held.2.max(last_hour_ms);
    }
    let mut unpriced: Vec<UnpricedModel> = by_model
        .into_iter()
        .map(
            |(model, (tokens, first_hour_ms, last_hour_ms))| UnpricedModel {
                reason: if book.resolve(&model).is_none() {
                    "unknown_model".to_owned()
                } else {
                    "unpriced".to_owned()
                },
                model,
                tokens,
                first_hour_ms,
                last_hour_ms,
            },
        )
        .collect();
    // Largest first, then by model: the order one store's read answers in.
    unpriced.sort_by(|a, b| b.tokens.cmp(&a.tokens).then_with(|| a.model.cmp(&b.model)));
    Ok(Json(PricingResponse {
        basis: "list_price_equivalent".to_owned(),
        catalog_version,
        projection_version,
        book: Some(said(book)),
        models: u32::try_from(book.models.len()).unwrap_or(u32::MAX),
        unpriced,
        sources: book
            .sources
            .iter()
            .map(|source| PricingSource {
                name: source.name.to_string(),
                url: source.url.to_string(),
                revision: source.revision.to_string(),
                sha256: source.sha256.to_string(),
                license: source.license.to_string(),
            })
            .collect(),
    }))
}

fn said(book: &rosetta_pricing::Book) -> PriceBook {
    PriceBook {
        version: book.version().to_owned(),
        date: book.date.to_string(),
        built_in: book.is_built_in(),
    }
}

/// `POST /api/pricing`, its body a price file. Once taken, it prices every
/// answer, and the stored rows as soon as their writers have priced them
/// again. A refused file changes nothing, and the answer says why.
pub(super) async fn adopt_prices(
    State(state): State<AppState>,
    body: Bytes,
) -> Result<Json<PriceBook>, Failure> {
    let Some(daemon) = state.control.clone() else {
        return Err(Failure::bad_request("no daemon runs here to keep prices"));
    };
    super::stores::control(daemon, move |control| {
        control.adopt_prices(&String::from_utf8_lossy(&body))
    })
    .await?;
    Ok(Json(said(rosetta_pricing::current())))
}

/// One row per top-level session of the project. Over several stores a row
/// is kept only from the store that owns its session (a session the hub does
/// not know is kept), largest first as one store answers.
pub(super) async fn contribution(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<Json<ContributionResponse>, Failure> {
    let stores = published(&state)?;
    let several = stores.len() > 1;
    let answers = read_each(stores, move |conn| {
        queries::contribution_for_scope(conn, project_scope(&id)).map_err(store_err)
    })
    .await?;
    if !several {
        let rows = answers
            .into_iter()
            .flat_map(|(_, rows)| rows)
            .collect::<Vec<_>>();
        return Ok(Json(ContributionResponse { rows }));
    }
    let mut rows: Vec<_> = answers
        .into_iter()
        .flat_map(|(store, rows)| {
            let hub = state.hub.clone();
            rows.into_iter().filter(move |row| {
                hub.owner(&row.session_id)
                    .is_none_or(|owner| owner == store)
            })
        })
        .collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.tokens));
    Ok(Json(ContributionResponse { rows }))
}
