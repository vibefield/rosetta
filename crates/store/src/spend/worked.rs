//! When sessions were in a turn.

use std::collections::BTreeMap;

use rosetta_core::rows::Ms;
use rusqlite::Connection;

use crate::StoreError;
use crate::turn_read::opener;

/// From one moment up to another.
pub(super) type Span = (Ms, Ms);

const TURN_ROWS: &str = concat!(
    "SELECT ",
    opener!(),
    ", COALESCE(activity_first_at, ts), COALESCE(activity_last_at, ts)
     FROM message WHERE session_id = ?1 ORDER BY ordinal"
);

/// When a session was in a turn inside the window. A turn lasts from the first
/// to the last moment of its rows, as the turns' outline says.
pub(super) fn turns(
    conn: &Connection,
    session: &str,
    since: Ms,
    until: Ms,
) -> Result<Vec<Span>, StoreError> {
    let mut stmt = conn.prepare_cached(TURN_ROWS)?;
    let mut rows = stmt.query([session])?;
    let mut turns: Vec<Span> = Vec::new();
    let mut turn: Option<Span> = None;
    while let Some(row) = rows.next()? {
        if row.get(0)? {
            turns.extend(turn.take());
        }
        let moments: (Option<Ms>, Option<Ms>) = (row.get(1)?, row.get(2)?);
        if let (Some(first), Some(last)) = moments {
            let (from, to) = turn.unwrap_or((first, last));
            turn = Some((from.min(first), to.max(last)));
        }
    }
    turns.extend(turn);
    let inside = |(from, to): Span| (from.max(since), to.min(until));
    Ok(together(turns.into_iter().map(inside)))
}

/// Spans laid over each other: oldest first, none overlapping.
pub(super) fn together(spans: impl Iterator<Item = Span>) -> Vec<Span> {
    let mut spans: Vec<Span> = spans.filter(|(from, to)| from < to).collect();
    spans.sort_unstable();
    let mut together: Vec<Span> = Vec::with_capacity(spans.len());
    for (from, to) in spans {
        match together.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => together.push((from, to)),
        }
    }
    together
}

pub(super) fn length(spans: &[Span]) -> Ms {
    spans.iter().map(|(from, to)| to - from).sum()
}

/// How much of the spans lies in each step, by where the step begins.
pub(super) fn by_step(spans: &[Span], step: Ms) -> BTreeMap<Ms, Ms> {
    let mut steps: BTreeMap<Ms, Ms> = BTreeMap::new();
    for (from, to) in spans {
        let mut at = from.div_euclid(step) * step;
        while at < *to {
            *steps.entry(at).or_default() += (*to).min(at + step) - (*from).max(at);
            at += step;
        }
    }
    steps
}
