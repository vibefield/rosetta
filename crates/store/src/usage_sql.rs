//! The one usage-record projection both rollup folds read — the live
//! per-bucket rebuild and the cold set-based fold — so they can never
//! disagree about what a record contributes (ARCHITECTURE §4.1.3). The spend
//! read takes the same records one by one ([`TREE_RECORDS`]).

use std::sync::LazyLock;

#[cfg(test)]
mod tests;

/// The deterministic SQLite scalar that prices one usage record in pico-USD
/// (NULL = the catalog cannot price it). Registered on every connection the
/// store opens; see [`crate::pricing`].
pub(crate) const PRICE_FN: &str = "rosetta_list_cost";

/// The version of the book the connection's [`PRICE_FN`] prices by.
pub(crate) const VERSION_FN: &str = "rosetta_pricing_version";

/// A record carries usage when any bucket or the web-search count was
/// reported. Rows without usage (most message rows) never reach the pricer
/// and never count as unpriced.
const HAS_USAGE: &str = "COALESCE(in_tokens, out_tokens, cache_r_tokens, cache_w_tokens, \
     cache_w1h_tokens, think_tokens, web_searches) IS NOT NULL";

/// A record whose prompt was recorded but whose output never was: its price
/// is a lower bound (ARCHITECTURE §4.1.3, `unrecorded_output`).
const OUTPUT_UNRECORDED: &str = "COALESCE(in_tokens, cache_r_tokens, cache_w_tokens, cache_w1h_tokens) IS NOT NULL \
     AND out_tokens IS NULL";

/// Per-record value columns shared by message and `session_usage` rows.
/// `cost_pusd` is evaluated once per record: SQLite never flattens a compound
/// (UNION ALL) subquery beneath an aggregate, so each row prices once.
fn record_columns(scope: &str) -> String {
    format!(
        "in_tokens, out_tokens, cache_r_tokens, cache_w_tokens, cache_w1h_tokens,
         think_tokens, web_searches, billed_pusd,
         CASE WHEN {HAS_USAGE} THEN {PRICE_FN}(model, ts, {scope}, in_tokens, out_tokens,
              cache_r_tokens, cache_w_tokens, cache_w1h_tokens, think_tokens, web_searches,
              service_tier, route, requests) END AS cost_pusd,
         CASE WHEN {HAS_USAGE} THEN COALESCE(in_tokens, 0) + COALESCE(out_tokens, 0)
              + COALESCE(cache_r_tokens, 0) + COALESCE(cache_w_tokens, 0)
              + COALESCE(cache_w1h_tokens, 0) + COALESCE(think_tokens, 0) END AS usage_tokens,
         CASE WHEN {OUTPUT_UNRECORDED} THEN 1 ELSE 0 END AS unrecorded_output"
    )
}

/// The bucket aggregate over [`record_columns`], in `usage_bucket` column
/// order after the key: SUM keeps never-reported components NULL.
const BUCKET_SUMS: &str = "SUM(in_tokens), SUM(out_tokens), SUM(cache_r_tokens),
    SUM(cache_w_tokens), SUM(think_tokens), SUM(cache_w1h_tokens), SUM(web_searches),
    SUM(cost_pusd), SUM(billed_pusd),
    COALESCE(SUM(CASE WHEN cost_pusd IS NULL THEN usage_tokens ELSE 0 END), 0),
    COALESCE(SUM(unrecorded_output), 0),
    SUM(message_count), SUM(tool_call_count)";

/// `usage_bucket` value columns, matching [`BUCKET_SUMS`].
pub(crate) const BUCKET_COLUMNS: &str = "in_tokens, out_tokens, cache_r_tokens, cache_w_tokens,
    think_tokens, cache_w1h_tokens, web_searches, cost_pusd, billed_pusd, unpriced_tokens,
    unrecorded_output, message_count, tool_call_count";

/// Hour floor matching Rust's `div_euclid` for pre-epoch values; SQLite
/// integer division otherwise truncates toward zero. `?1` is `HOUR_MS`.
fn hour_floor(ts: &str) -> String {
    format!("CASE WHEN {ts} >= 0 THEN ({ts} / ?1) * ?1 ELSE - ((-{ts} + ?1 - 1) / ?1) * ?1 END")
}

/// Recompute one bucket (`?1` hour length, `?2` session, `?3` hour start,
/// `?4` model key) from its source rows.
pub(crate) static REBUILD_ONE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {BUCKET_SUMS}, COUNT(*)
         FROM (
           SELECT {message}, 1 AS message_count,
                  CASE WHEN type = 'tool_use' THEN 1 ELSE 0 END AS tool_call_count
           FROM message
           WHERE session_id = ?2
             AND COALESCE(ts, 0) >= ?3 AND COALESCE(ts, 0) < ?3 + ?1
             AND COALESCE(model, 'unknown') = ?4
           UNION ALL
           SELECT {sample}, 0 AS message_count, 0 AS tool_call_count
           FROM session_usage
           WHERE session_id = ?2
             AND ts >= ?3 AND ts < ?3 + ?1
             AND COALESCE(model, 'unknown') = ?4
         )",
        message = record_columns("usage_scope"),
        sample = record_columns("scope"),
    )
});

/// Whether an ask reads the hour `b` record by record: its window or one of
/// its steps cuts through the hour, or it wants each kind's cost, which no
/// hour row holds. `?2` by kind, `?3` and `?4` the window, `?5` the step.
const CUT: &str = "b.source = 'recorded' AND (?2 OR (
     b.hour_ts + 3600000 > ?3 AND b.hour_ts < ?4 AND (
         b.hour_ts < ?3 OR b.hour_ts + 3600000 > ?4
         OR b.hour_ts / ?5 != (b.hour_ts + 3599999) / ?5)))";

/// Every hour row of a root session (`?1`) and those below it, and whether it
/// is [`CUT`]. `(SELECT ?1)` keeps the id from SQLite's planner, which plans a
/// statement again for each new value it can see: for a small session that
/// takes far longer than the read.
pub(crate) static TREE_HOURS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT b.session_id, b.hour_ts, b.model, COALESCE({CUT}, 0), b.in_tokens, b.out_tokens,
             b.cache_r_tokens, b.cache_w_tokens, b.cache_w1h_tokens, b.think_tokens, b.cost_pusd,
             b.unpriced_tokens, b.unrecorded_output
         FROM session s CROSS JOIN usage_bucket b ON b.session_id = s.id
         WHERE s.root_session_id = (SELECT ?1)"
    )
});

/// The records of the hours that are [`CUT`]: whose each is and when it was,
/// the price function's arguments in its order, and whether the output went
/// unrecorded. The `+` takes the type off the hour's columns: SQLite uses an
/// index on an expression for untyped values only.
pub(crate) static TREE_RECORDS: LazyLock<String> = LazyLock::new(|| {
    let records = |table: &str, scope: &str, moment: &str| {
        format!(
            "SELECT whose, {moment}, key, ts, {scope}, in_tokens, out_tokens, cache_r_tokens,
                 cache_w_tokens, cache_w1h_tokens, think_tokens, web_searches, service_tier, route,
                 requests, ({OUTPUT_UNRECORDED})
             FROM (SELECT b.session_id AS whose, +b.hour_ts AS hour, +b.model AS key
                   FROM session s CROSS JOIN usage_bucket b ON b.session_id = s.id
                   WHERE s.root_session_id = (SELECT ?1) AND {CUT})
             CROSS JOIN {table} ON session_id = whose AND COALESCE(model, 'unknown') = key
                 AND {moment} >= hour AND {moment} < hour + 3600000
             WHERE {HAS_USAGE}"
        )
    };
    format!(
        "{} UNION ALL {}",
        records("message", "usage_scope", "COALESCE(ts, 0)"),
        records("session_usage", "scope", "ts"),
    )
});

/// Add one newly inserted message (`?1` timeline id) to the recorded bucket.
/// Price it once, then sum the two sets of bucket values. In particular a
/// bucket with a known cost may also have unpriced tokens. SQL SUM preserves
/// never-reported NULLs and raises the same integer overflow as a full fold.
pub(crate) static APPEND_ONE: LazyLock<String> = LazyLock::new(|| {
    let sums = BUCKET_COLUMNS
        .split(',')
        .map(|name| format!("SUM({})", name.trim()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "WITH incoming AS MATERIALIZED (
           SELECT {message}, 1 AS message_count,
                  CASE WHEN type = 'tool_use' THEN 1 ELSE 0 END AS tool_call_count
           FROM message WHERE timeline_id = ?1
         ), contributions ({BUCKET_COLUMNS}) AS (
           SELECT {BUCKET_COLUMNS} FROM usage_bucket
           WHERE session_id = ?2 AND hour_ts = ?3 AND model = ?4 AND source = 'recorded'
           UNION ALL
           SELECT {BUCKET_SUMS} FROM incoming
         )
         SELECT {sums}, COUNT(*) FROM contributions",
        message = record_columns("usage_scope"),
    )
});

/// Replace every bucket in one set-based pass (`?1` hour length).
pub(crate) static FOLD_ALL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO usage_bucket (session_id, hour_ts, model, {BUCKET_COLUMNS})
         SELECT session_id, hour_ts, model_key, {BUCKET_SUMS}
         FROM (
           SELECT session_id, {message_hour} AS hour_ts,
                  COALESCE(model, 'unknown') AS model_key, {message}, 1 AS message_count,
                  CASE WHEN type = 'tool_use' THEN 1 ELSE 0 END AS tool_call_count
           FROM message
           UNION ALL
           SELECT session_id, {sample_hour} AS hour_ts,
                  COALESCE(model, 'unknown') AS model_key, {sample}, 0 AS message_count,
                  0 AS tool_call_count
           FROM session_usage
         )
         GROUP BY session_id, hour_ts, model_key",
        message_hour = hour_floor("COALESCE(ts, 0)"),
        sample_hour = hour_floor("ts"),
        message = record_columns("usage_scope"),
        sample = record_columns("scope"),
    )
});

/// What a cumulative reading can be held against, in its own terms: input,
/// output with its thinking, cache reads, cache writes of either lifetime,
/// thinking, web searches, list price, provider charge.
const COMPARED: &str =
    "COALESCE(in_tokens, 0), COALESCE(out_tokens, 0) + COALESCE(think_tokens, 0),
    COALESCE(cache_r_tokens, 0), COALESCE(cache_w_tokens, 0) + COALESCE(cache_w1h_tokens, 0),
    COALESCE(think_tokens, 0), COALESCE(web_searches, 0), cost_pusd, billed_pusd";

/// One session's recorded hours with usage (`?1` session, from `?2` to `?3`).
pub(crate) static SPAN_HOURS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT hour_ts, model, {COMPARED} FROM usage_bucket
         WHERE session_id = ?1 AND hour_ts >= ?2 AND hour_ts <= ?3
           AND source = 'recorded' AND {HAS_USAGE}"
    )
});

/// The same span, request by request.
pub(crate) static SPAN_RECORDS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT at, model_key, {COMPARED} FROM (
           SELECT COALESCE(ts, 0) AS at, COALESCE(model, 'unknown') AS model_key, {message}
           FROM message
           WHERE session_id = ?1 AND COALESCE(ts, 0) >= ?2 AND COALESCE(ts, 0) <= ?3
             AND {HAS_USAGE}
           UNION ALL
           SELECT ts AS at, COALESCE(model, 'unknown') AS model_key, {sample}
           FROM session_usage
           WHERE session_id = ?1 AND ts >= ?2 AND ts <= ?3 AND {HAS_USAGE}
         ) ORDER BY at, model_key",
        message = record_columns("usage_scope"),
        sample = record_columns("scope"),
    )
});
