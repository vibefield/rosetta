//! The store's price function (docs/ARCHITECTURE.md §4.1.3). Every connection
//! the store opens registers `rosetta_list_cost`, so the live bucket rebuild
//! and the cold set-based fold price each usage record by one price book. A
//! writer whose complete projection was priced by another book re-folds the
//! rollup from stored facts — never from the ledger.

use rosetta_core::{ServiceTier, TokenSnapshot, UsageCost, UsageScope};
use rosetta_pricing::{Book, Request, pico_to_micro, pricing_version, quote};
use rusqlite::functions::{Context, FunctionFlags};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension};

use crate::StoreError;
use crate::usage_sql::{PRICE_FN, VERSION_FN};

/// Argument order: model, ts, scope, in, out, cache_r, cache_w, cache_w1h,
/// think, web_searches, service_tier, route, requests. NULL means unpriced.
const ARITY: i32 = 13;

/// Binds the connection to the book in use now. It prices every row by that
/// book and stamps that book's version, also once another has come into use:
/// a rollup never mixes two.
pub(crate) fn register(conn: &Connection) -> rusqlite::Result<()> {
    let book = rosetta_pricing::current();
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    conn.create_scalar_function(PRICE_FN, ARITY, flags, move |ctx| Ok(price(book, ctx)))?;
    conn.create_scalar_function(VERSION_FN, 0, flags, move |_| Ok(book.version()))
}

fn text(value: ValueRef<'_>) -> Option<&str> {
    match value {
        ValueRef::Text(bytes) => std::str::from_utf8(bytes).ok(),
        _ => None,
    }
}

fn integer(value: ValueRef<'_>) -> Option<i64> {
    match value {
        ValueRef::Null => Some(0),
        ValueRef::Integer(value) => Some(value),
        _ => None,
    }
}

/// A usage record's pricing instant. Usage ops carry `ts = 0` when the agent
/// recorded no time, and an undated row can inherit that 0: it means
/// unknown, never 1970-01-01, so a dated model stays `ambiguous_time`.
fn instant(at_ms: Option<i64>) -> Option<i64> {
    at_ms.filter(|at_ms| *at_ms > 0)
}

fn price(book: &'static Book, ctx: &Context<'_>) -> Option<i64> {
    book.list_cost(&request(|index| ctx.get_raw(index))?).ok()
}

/// One usage record as the pricer takes it, from its values in the argument
/// order. `None`: a value no usage record has.
pub(crate) fn request<'a>(value: impl Fn(usize) -> ValueRef<'a>) -> Option<Request<'a>> {
    let model = text(value(0))?;
    let at_ms = instant(match value(1) {
        ValueRef::Integer(value) => Some(value),
        _ => None,
    });
    let scope = match text(value(2)) {
        Some(value) => UsageScope::parse(value)?,
        None => UsageScope::Request,
    };
    let service_tier = match text(value(10)) {
        Some(value) => Some(ServiceTier::parse(value)?),
        None => None,
    };
    Some(Request {
        model,
        at_ms,
        scope,
        input: integer(value(3))?,
        output: integer(value(4))?,
        cache_read: integer(value(5))?,
        cache_write: integer(value(6))?,
        cache_write_1h: integer(value(7))?,
        thinking: integer(value(8))?,
        web_searches: integer(value(9))?,
        service_tier,
        route: text(value(11)),
        requests: integer(value(12))?,
    })
}

/// The pricing version the projection's rollup costs were computed with.
pub fn stored_version(conn: &Connection) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT pricing_version FROM projection_state WHERE singleton = 1",
            [],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

/// The book the hour rows were priced by, so that what is worked out beside them
/// in the same read is not priced by another.
pub(crate) fn stored_book(conn: &Connection) -> Result<&'static Book, StoreError> {
    let version = stored_version(conn)?;
    let used = version.as_deref().and_then(rosetta_pricing::used);
    Ok(used.unwrap_or_else(rosetta_pricing::current))
}

/// Re-price a complete projection whose rollup was computed with another
/// book or calculator. One transaction re-folds `usage_bucket` from the stored
/// usage facts and stamps the version. Returns whether it re-priced.
pub(crate) fn ensure_current(conn: &mut Connection) -> Result<bool, StoreError> {
    if stored_version(conn)?.as_deref() == Some(pricing_version()) {
        return Ok(false);
    }
    register(conn)?;
    let tx = conn.transaction()?;
    crate::bulk::refold_usage_buckets(&tx)?;
    tx.commit()?;
    Ok(true)
}

/// The read-time list-price cost of one row's usage record; `None` when the
/// row carries no usage. Rows are priced from the same stored facts the
/// rollup folds, so a transcript and its totals always agree.
pub fn usage_cost(
    model: Option<&str>,
    at_ms: Option<i64>,
    usage: &TokenSnapshot,
) -> Option<UsageCost> {
    if usage.total_tokens().is_none() && usage.web_searches.is_none() {
        return None;
    }
    let Some(model) = model else {
        return Some(UsageCost::Unpriced {
            reason: rosetta_pricing::Unpriced::UnknownModel.as_str().to_owned(),
        });
    };
    Some(
        match quote(&Request::from_usage(model, instant(at_ms), usage)) {
            Ok(quote) => UsageCost::Priced {
                micro_usd: pico_to_micro(quote.pico_usd),
                long_context: quote.long_context,
            },
            Err(unpriced) => UsageCost::Unpriced {
                reason: unpriced.as_str().to_owned(),
            },
        },
    )
}
