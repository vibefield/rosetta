//! What a session's cumulative readings know beyond its recorded requests.
//!
//! A reading says what one counter had counted from its start (`since`) to
//! the moment it was read (`ts`), over a session and everything beneath it.
//! It adds, at that moment, what the counter says beyond the requests
//! recorded in its span and beyond what its earlier readings added. Nothing
//! recorded is ever replaced, and work outside the span takes nothing back.
//! The additions are derived rows, rebuilt whenever something in a span moves.

use std::collections::{BTreeMap, BTreeSet};

use rosetta_core::fold::hour_bucket;
use rosetta_core::{Ms, SessionUsageTotals};
use rosetta_pricing::{resolve, strip_context_tag};
use rusqlite::{Connection, OptionalExtension, params};

use crate::StoreError;
use crate::usage_sql::{PRICE_FN, SPAN_HOURS, SPAN_RECORDS};

/// Store one reading in place of what the same counter said at that moment.
pub(crate) fn replace(
    conn: &Connection,
    totals: &SessionUsageTotals,
    src_cursor: Option<i64>,
) -> Result<(), StoreError> {
    conn.prepare_cached(
        "DELETE FROM session_usage_total WHERE session_id = ?1 AND since = ?2 AND ts = ?3",
    )?
    .execute(params![totals.session_id, totals.since, totals.ts])?;
    let mut insert = conn.prepare_cached(
        "INSERT INTO session_usage_total (session_id, since, ts, model, in_tokens, output_total,
         think_tokens, cache_r_tokens, cache_write_total, web_searches, estimated_pusd,
         billed_pusd, own_requests, src_cursor)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
    )?;
    for model in &totals.models {
        insert.execute(params![
            totals.session_id,
            totals.since,
            totals.ts,
            model.model,
            model.input,
            model.output,
            model.thinking,
            model.cache_read,
            model.cache_write,
            model.web_searches,
            model.estimated_pico_usd,
            model.billed_pico_usd,
            model.own_requests,
            src_cursor
        ])?;
    }
    Ok(())
}

pub(crate) fn reconcile_all(conn: &Connection) -> Result<(), StoreError> {
    let roots = conn
        .prepare(
            "SELECT DISTINCT s.root_session_id FROM session_usage_total t
             JOIN session s ON s.id = t.session_id",
        )?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for root in roots {
        reconcile_tree(conn, &root, Ms::MIN)?;
    }
    Ok(())
}

/// Rebuild the additions of every tree a batch touched: each session with the
/// earliest time at which something of it moved. Returns the roots whose
/// readings now add something else than they did.
pub(crate) fn reconcile_touched(
    conn: &Connection,
    touched: &BTreeMap<String, Ms>,
) -> Result<BTreeSet<String>, StoreError> {
    let mut roots = BTreeMap::<String, Ms>::new();
    let mut root = conn.prepare_cached("SELECT root_session_id FROM session WHERE id = ?1")?;
    for (session, at) in touched {
        if let Some(root) = root.query_row([session], |r| r.get(0)).optional()? {
            let from = roots.entry(root).or_insert(*at);
            *from = (*from).min(*at);
        }
    }
    let mut moved = BTreeSet::new();
    for (root, from) in roots {
        if reconcile_tree(conn, &root, from)? {
            moved.insert(root);
        }
    }
    Ok(moved)
}

/// A row of what readings added: its session, hour, model and values.
type Added = (String, Ms, String, [Option<i64>; 9]);

const ADDED: &str = "session_id, hour_ts, model, in_tokens, out_tokens, cache_r_tokens,
    cache_w_tokens, think_tokens, web_searches, cost_pusd, billed_pusd, unpriced_tokens";

fn added_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Added> {
    let mut values = [None; 9];
    for (at, value) in values.iter_mut().enumerate() {
        *value = row.get(at + 3)?;
    }
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, values))
}

#[derive(Clone, Copy, Default)]
struct Usage {
    /// Input, output with its thinking, cache reads, cache writes of either
    /// lifetime, thinking, web searches.
    counts: [i64; 6],
    /// `None` until someone says.
    cost: Option<i64>,
    billed: Option<i64>,
    unpriced: i64,
}

impl Usage {
    fn add(&mut self, other: &Self) {
        for (sum, value) in self.counts.iter_mut().zip(other.counts) {
            *sum = sum.saturating_add(value);
        }
        self.cost = plus(self.cost, other.cost);
        self.billed = plus(self.billed, other.billed);
        self.unpriced = self.unpriced.saturating_add(other.unpriced);
    }

    fn tokens(&self) -> i64 {
        self.counts[..4]
            .iter()
            .fold(0, |sum, value| sum.saturating_add(*value))
    }

    /// What a counter that says `self` knows beyond `known`.
    fn beyond(&self, known: &Self) -> Self {
        let mut counts = self.counts;
        for (value, known) in counts.iter_mut().zip(known.counts) {
            *value = (*value - known).max(0);
        }
        // Thinking is a part of output: a better split of output that is
        // already known adds no tokens.
        counts[4] = counts[4].min(counts[1]);
        let mut beyond = Self {
            counts,
            cost: less(self.cost, known.cost),
            billed: less(self.billed, known.billed),
            unpriced: 0,
        };
        beyond.unpriced = beyond.tokens().min(self.unpriced);
        beyond
    }

    fn is_nothing(&self) -> bool {
        self.counts == [0; 6] && self.cost.unwrap_or(0) == 0 && self.billed.unwrap_or(0) == 0
    }
}

fn plus(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (a, b) => a.or(b),
    }
}

fn less(said: Option<i64>, known: Option<i64>) -> Option<i64> {
    said.map(|said| (said - known.unwrap_or(0)).max(0))
}

/// Usage at one moment: a recorded request, a recorded hour, or what a
/// reading added.
struct Spent {
    session: String,
    at: Ms,
    model: String,
    usage: Usage,
}

/// One model's line of one reading.
struct Reading {
    session: String,
    since: Ms,
    ts: Ms,
    model: String,
    usage: Usage,
    own_requests: i64,
}

/// One model under each of its names: dated, aliased, or with its context
/// window behind it.
fn model_key(model: &str) -> &str {
    resolve(model).map_or_else(|| strip_context_tag(model), |model| model.id)
}

/// Whether the tree's readings now add something else than they did.
fn reconcile_tree(conn: &Connection, root: &str, from: Ms) -> Result<bool, StoreError> {
    let readings = readings(conn, root)?;
    let last = readings.iter().map(|reading| reading.ts).max();
    if last.is_some_and(|last| from > last) {
        return Ok(false);
    }
    let before = conn
        .prepare_cached(&format!(
            "DELETE FROM usage_bucket WHERE source = 'reported' AND session_id IN
             (SELECT id FROM session WHERE root_session_id = ?1) RETURNING {ADDED}"
        ))?
        .query_map([root], added_row)?
        .collect::<Result<BTreeSet<_>, _>>()?;
    if readings.is_empty() {
        return Ok(!before.is_empty());
    }

    let parents = conn
        .prepare_cached("SELECT id, parent_session_id FROM session WHERE root_session_id = ?1")?
        .query_map([root], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<BTreeMap<String, Option<String>>, _>>()?;
    let mut spent = recorded(conn, parents.keys(), &readings)?;
    // What a reading adds is filed under the name its model's requests are
    // recorded under, where there are any.
    let mut names = BTreeMap::<String, String>::new();
    let recorded = spent.iter().map(|spent| spent.model.as_str());
    let said = readings
        .iter()
        .map(|reading| strip_context_tag(&reading.model));
    for name in recorded.chain(said) {
        names
            .entry(model_key(name).to_owned())
            .or_insert_with(|| name.to_owned());
    }

    // A session's readings cover it and everything beneath it. One beneath
    // another goes first: what it adds is known to the one above.
    let mut scopes: Vec<_> = readings
        .chunk_by(|a, b| a.session == b.session)
        .map(|readings| {
            let session = &readings[0].session;
            let members: BTreeSet<_> = parents
                .keys()
                .filter(|member| session == root || is_beneath(member, session, &parents))
                .cloned()
                .collect();
            (members, readings)
        })
        .collect();
    scopes.sort_by_key(|(members, _)| members.len());
    let mut added = BTreeMap::<(String, Ms, String), Usage>::new();
    for (members, readings) in scopes {
        spent.sort_by_key(|spent| spent.at);
        let within: Vec<_> = spent
            .iter()
            .filter(|spent| members.contains(&spent.session))
            .collect();
        let mut more = Vec::new();
        for counter in readings.chunk_by(|a, b| a.since == b.since) {
            let start = within.partition_point(|spent| spent.at < counter[0].since);
            let mut ahead = within[start..].iter().peekable();
            let mut known = BTreeMap::<&str, Usage>::new();
            for reading in counter.chunk_by(|a, b| a.ts == b.ts) {
                let ts = reading[0].ts;
                while let Some(spent) = ahead.next_if(|spent| spent.at <= ts) {
                    let known = known.entry(model_key(&spent.model)).or_default();
                    known.add(&spent.usage);
                }
                let mut says = BTreeMap::<&str, (Usage, i64)>::new();
                for line in reading {
                    let (says, own) = says.entry(model_key(&line.model)).or_default();
                    says.add(&line.usage);
                    *own += line.own_requests;
                }
                for (model, (says, own)) in says {
                    let known = known.entry(model).or_default();
                    let mut beyond = says.beyond(known);
                    if says.cost.is_none() {
                        beyond.cost = list_price(conn, model, ts, &beyond.counts, own)?;
                        if beyond.cost.is_some() {
                            beyond.unpriced = 0;
                        }
                    }
                    if beyond.is_nothing() {
                        continue;
                    }
                    known.add(&beyond);
                    more.push(Spent {
                        session: reading[0].session.clone(),
                        at: ts,
                        model: names[model].clone(),
                        usage: beyond,
                    });
                }
            }
        }
        for spent in &more {
            added
                .entry((
                    spent.session.clone(),
                    hour_bucket(spent.at),
                    spent.model.clone(),
                ))
                .or_default()
                .add(&spent.usage);
        }
        spent.extend(more);
    }
    let now: BTreeSet<Added> = added
        .into_iter()
        .map(|((session, hour, model), usage)| {
            let [input, output, cache_read, cache_write, thinking, searches] = usage.counts;
            let values = [
                Some(input),
                Some(output - thinking),
                Some(cache_read),
                Some(cache_write),
                Some(thinking),
                Some(searches),
                usage.cost,
                usage.billed,
                Some(usage.unpriced),
            ];
            (session, hour, model, values)
        })
        .collect();
    let mut insert = conn.prepare_cached(&format!(
        "INSERT INTO usage_bucket ({ADDED}, source)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'reported')"
    ))?;
    for (session, hour, model, values) in &now {
        let [
            input,
            output,
            cache_read,
            cache_write,
            thinking,
            searches,
            cost,
            billed,
            unpriced,
        ] = values;
        insert.execute(params![
            session,
            hour,
            model,
            input,
            output,
            cache_read,
            cache_write,
            thinking,
            searches,
            cost,
            billed,
            unpriced
        ])?;
    }
    Ok(now != before)
}

/// The list price of tokens the agent gave no estimate for, from the function
/// that prices every request.
fn list_price(
    conn: &Connection,
    model: &str,
    at: Ms,
    counts: &[i64; 6],
    requests: i64,
) -> Result<Option<i64>, StoreError> {
    let [input, output, cache_read, cache_write, thinking, searches] = *counts;
    let price = conn
        .prepare_cached(&format!(
            "SELECT {PRICE_FN}(?1, ?2, 'aggregate', ?3, ?4, ?5, ?6, 0, ?7, ?8, NULL, NULL, ?9)"
        ))?
        .query_row(
            params![
                model,
                at,
                input,
                output - thinking,
                cache_read,
                cache_write,
                thinking,
                searches,
                requests
            ],
            |row| row.get(0),
        )?;
    Ok(price)
}

fn is_beneath(member: &str, above: &str, parents: &BTreeMap<String, Option<String>>) -> bool {
    let mut cursor = Some(member);
    // Bounded even if malformed metadata contains a parent cycle.
    for _ in 0..=parents.len() {
        let Some(id) = cursor else { break };
        if id == above {
            return true;
        }
        cursor = parents.get(id).and_then(|parent| parent.as_deref());
    }
    false
}

fn readings(conn: &Connection, root: &str) -> Result<Vec<Reading>, StoreError> {
    let readings = conn
        .prepare_cached(
            "SELECT t.session_id, t.since, t.ts, t.model, t.in_tokens, t.output_total,
             t.cache_r_tokens, t.cache_write_total, COALESCE(t.think_tokens, 0), t.web_searches,
             t.estimated_pusd, t.billed_pusd, COALESCE(t.own_requests, 0)
             FROM session s JOIN session_usage_total t ON t.session_id = s.id
             WHERE s.root_session_id = ?1 ORDER BY t.session_id, t.since, t.ts, t.model",
        )?
        .query_map([root], |r| {
            let mut usage = Usage {
                counts: [
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                ],
                cost: r.get(10)?,
                billed: r.get(11)?,
                unpriced: 0,
            };
            if usage.cost.is_none() {
                usage.unpriced = usage.tokens();
            }
            Ok(Reading {
                session: r.get(0)?,
                since: r.get(1)?,
                ts: r.get(2)?,
                model: r.get(3)?,
                usage,
                own_requests: r.get(12)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(readings)
}

/// What the tree's sessions recorded between the first counter's start and
/// the last reading.
fn recorded<'a>(
    conn: &Connection,
    sessions: impl Iterator<Item = &'a String>,
    readings: &[Reading],
) -> Result<Vec<Spent>, StoreError> {
    let first = readings.iter().map(|reading| reading.since).min();
    let last = readings.iter().map(|reading| reading.ts).max();
    // A start or a reading splits its hour, so a session that worked in such
    // an hour is read request by request; otherwise its hours say the same.
    let split: BTreeSet<_> = readings
        .iter()
        .flat_map(|reading| [hour_bucket(reading.since), hour_bucket(reading.ts)])
        .collect();
    let mut hours = conn.prepare_cached(&SPAN_HOURS)?;
    let mut requests = conn.prepare_cached(&SPAN_RECORDS)?;
    let mut spent = Vec::new();
    for session in sessions {
        let read = |statement: &mut rusqlite::CachedStatement<'_>| {
            statement
                .query_map(params![session, first.map(hour_bucket), last], |r| {
                    Ok(Spent {
                        session: session.clone(),
                        at: r.get(0)?,
                        model: r.get(1)?,
                        usage: Usage {
                            counts: [
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                                r.get(6)?,
                                r.get(7)?,
                            ],
                            cost: r.get(8)?,
                            billed: r.get(9)?,
                            unpriced: 0,
                        },
                    })
                })?
                .collect::<Result<Vec<_>, _>>()
        };
        let mut own = read(&mut hours)?;
        if own.iter().any(|spent| split.contains(&spent.at)) {
            own = read(&mut requests)?;
        }
        spent.append(&mut own);
    }
    Ok(spent)
}
