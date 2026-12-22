//! The spend read over the canonical rows (docs/ARCHITECTURE.md §4.1.3).
//!
//! A session's whole life is its `usage_bucket` rows, one per hour and model.
//! They also answer the hours that lie whole inside the window and inside one
//! step. The window's edges, finer steps and a split by kind are read from the
//! usage records of just those hours, priced as the hour rows were. One
//! statement reads the hours of a session and all its subagents, and one the
//! records: a session can have thousands of subagents.
//!
//! What was read is one cell per member, step and model, and every figure is a
//! sum of cells. Dollars are rounded once, in the cells: a running total of
//! the exact amounts is written in whole micro-dollars, and a cell gets what
//! the total grew by. So all parts add up exactly, and the window is its exact
//! amount to half a micro-dollar, however it was split.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};

use rosetta_core::fold::HOUR_MS;
use rosetta_core::rows::{Ms, SessionRow};
use rosetta_pricing::{Book, pico_to_micro};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Row, params};

use super::worked::{self, Span};
use super::{
    MAX_SUBAGENTS, SpendFigure, SpendKind, SpendKinds, SpendMember, SpendModel, SpendSession,
    SpendStep, SpendTokens,
};
use crate::{StoreError, pricing, usage_sql};

/// What an ask reads of a session beside its whole life.
#[derive(Debug, Clone, Copy)]
pub struct SpendAsk {
    pub since: Ms,
    /// The window ends before this moment.
    pub until: Ms,
    pub step: Option<Ms>,
    pub kinds: bool,
    pub members: bool,
    pub worked: bool,
}

/// The root sessions with a usage row in the window's hours. A session can
/// spend after its last message: an agent saves its total when it ends.
pub fn roots_with_usage(
    conn: &Connection,
    since: Ms,
    until: Ms,
) -> Result<Vec<String>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT DISTINCT s.root_session_id
         FROM usage_bucket b JOIN session s ON s.id = b.session_id
         WHERE b.hour_ts > ?1 AND b.hour_ts < ?2",
    )?;
    let roots = stmt.query_map(params![since.saturating_sub(HOUR_MS), until], |row| {
        row.get(0)
    })?;
    Ok(roots.collect::<Result<_, _>>()?)
}

/// What one root session and its subagents used. `session` is the root's row,
/// `runtime` its agent's kind.
pub fn session_spend(
    conn: &Connection,
    session: &SessionRow,
    runtime: &str,
    ask: &SpendAsk,
) -> Result<SpendSession, StoreError> {
    let mut parts = members(conn, &session.id)?;
    let mut read = Read::new(ask, pricing::stored_book(conn)?, &parts);
    read.hours(conn, &session.id)?;
    read.records(conn, &session.id)?;
    if ask.worked {
        for part in &mut parts {
            part.worked = worked::turns(conn, &part.id, ask.since, ask.until)?;
        }
    }
    Rounding::default().write(&mut read.total);
    let mut rounding = Rounding::default();
    for ((at, step, model), mut cell) in read.cells {
        rounding.write(&mut cell);
        let part = &mut parts[at];
        part.sum.add(&cell);
        part.models.entry(model).or_default().add(&cell);
        part.steps.entry(step).or_default().add(&cell);
    }
    let whole = Part::together(&parts);

    let mut models: Vec<(usize, Sum)> = whole.models.iter().map(|(m, sum)| (*m, *sum)).collect();
    models.sort_by_key(|(_, sum)| sum.rank());
    Ok(SpendSession {
        id: session.id.clone(),
        runtime: runtime.to_owned(),
        first_ms: session.activity.map(|activity| activity.first_at),
        last_ms: session.activity.map(|activity| activity.last_at),
        total: read.total.figure(ask),
        window: whole.sum.figure(ask),
        models: models
            .into_iter()
            .map(|(model, sum)| SpendModel {
                model: read.models[model].clone(),
                figure: sum.figure(ask),
            })
            .collect(),
        members: ask.members.then(|| write_members(ask, parts, &read.models)),
        worked_ms: ask.worked.then(|| worked::length(&whole.worked)),
        steps: whole.steps(ask),
    })
}

/// The root, then every session below it, with nothing read yet.
fn members(conn: &Connection, root: &str) -> Result<Vec<Part>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, title FROM session WHERE root_session_id = (SELECT ?1) ORDER BY id != ?1, id",
    )?;
    let parts = stmt.query_map([root], |row| {
        Ok(Part {
            id: row.get(0)?,
            title: row.get(1)?,
            ..Part::default()
        })
    })?;
    Ok(parts.collect::<Result<_, _>>()?)
}

/// The root, the costliest subagents that hold anything, the rest as one.
fn write_members(ask: &SpendAsk, parts: Vec<Part>, models: &[String]) -> Vec<SpendMember> {
    let write = |part: Part, root: bool, others: Option<u32>| SpendMember {
        root,
        others,
        kind: part.title.clone().filter(|_| !root && others.is_none()),
        model: part
            .models
            .iter()
            .max_by_key(|(_, sum)| sum.tokens.total())
            .map(|(model, _)| models[*model].clone()),
        worked_ms: ask.worked.then(|| worked::length(&part.worked)),
        figure: part.sum.figure(ask),
        steps: part.steps(ask),
        id: others.is_none().then_some(part.id),
    };
    let mut parts = parts.into_iter();
    let root = parts.next();
    let mut subagents: Vec<Part> = parts
        .filter(|part| !part.models.is_empty() || !part.worked.is_empty())
        .collect();
    subagents.sort_by_key(|part| part.sum.rank());
    let rest = subagents.split_off(subagents.len().min(MAX_SUBAGENTS));
    let mut members: Vec<SpendMember> = root
        .into_iter()
        .map(|part| write(part, true, None))
        .chain(subagents.into_iter().map(|part| write(part, false, None)))
        .collect();
    if !rest.is_empty() {
        let others = u32::try_from(rest.len()).unwrap_or(u32::MAX);
        members.push(write(Part::together(&rest), false, Some(others)));
    }
    members
}

/// Reads a session's usage into cells.
struct Read<'a> {
    ask: &'a SpendAsk,
    /// The one the hour rows were priced by.
    book: &'static Book,
    /// A member's place among the parts, by its session id.
    members: HashMap<String, usize>,
    total: Sum,
    /// The models met so far; a cell names one by its place here.
    models: Vec<String>,
    /// By member, step and model. Without steps, everything stands in one.
    cells: BTreeMap<(usize, Ms, usize), Sum>,
}

impl<'a> Read<'a> {
    fn new(ask: &'a SpendAsk, book: &'static Book, parts: &[Part]) -> Self {
        let place = |(at, part): (usize, &Part)| (part.id.clone(), at);
        Self {
            ask,
            book,
            members: parts.iter().enumerate().map(place).collect(),
            total: Sum::default(),
            models: Vec::new(),
            cells: BTreeMap::new(),
        }
    }

    /// The whole life, and the hours the ask doesn't cut. What a saved total
    /// adds is no record, so it is never cut: one amount, at the moment the
    /// total was read.
    fn hours(&mut self, conn: &Connection, root: &str) -> Result<(), StoreError> {
        let ask = self.ask;
        let mut hours = conn.prepare_cached(&usage_sql::TREE_HOURS)?;
        let mut hours = hours.query(params![root, ask.kinds, ask.since, ask.until, ask.step])?;
        while let Some(row) = hours.next()? {
            let cut: bool = row.get(3)?;
            if cut && ask.kinds {
                continue;
            }
            let sum = Sum {
                tokens: tokens(row, 4)?,
                costs: [None, None, None, None, row.get(10)?],
                unpriced: row.get(11)?,
                unrecorded: row.get(12)?,
            };
            if sum.is_nothing() {
                continue;
            }
            self.total.add(&sum);
            if !cut {
                self.place(row, &sum)?;
            }
        }
        Ok(())
    }

    /// What the window holds of the hours the ask cuts; by kind, the whole
    /// life too.
    fn records(&mut self, conn: &Connection, root: &str) -> Result<(), StoreError> {
        let ask = self.ask;
        let mut records = conn.prepare_cached(&usage_sql::TREE_RECORDS)?;
        let mut records =
            records.query(params![root, ask.kinds, ask.since, ask.until, ask.step])?;
        while let Some(row) = records.next()? {
            let sum = Sum::of_record(self.book, row)?;
            if sum.is_nothing() {
                continue;
            }
            if ask.kinds {
                self.total.add(&sum);
            }
            self.place(row, &sum)?;
        }
        Ok(())
    }

    /// Add a row to its cell, if the window holds it. Both statements begin
    /// with whose it is, when it was and its model.
    fn place(&mut self, row: &Row<'_>, sum: &Sum) -> rusqlite::Result<()> {
        let moment: Ms = row.get(1)?;
        if !self.ask.holds(moment) {
            return Ok(());
        }
        let member = self.members[row.get_ref(0)?.as_str()?];
        let model = row.get_ref(2)?.as_str()?;
        let model = match self.models.iter().position(|name| name == model) {
            Some(known) => known,
            None => {
                self.models.push(model.to_owned());
                self.models.len() - 1
            }
        };
        let cell = (member, self.ask.step_of(moment), model);
        self.cells.entry(cell).or_default().add(sum);
        Ok(())
    }
}

impl SpendAsk {
    fn holds(&self, moment: Ms) -> bool {
        self.since <= moment && moment < self.until
    }

    /// Where the step that holds `moment` begins; without steps, 0.
    fn step_of(&self, moment: Ms) -> Ms {
        self.step.map_or(0, |step| moment.div_euclid(step) * step)
    }
}

/// A session of the tree, or several together, and what the window holds of it.
#[derive(Default)]
struct Part {
    id: String,
    title: Option<String>,
    sum: Sum,
    models: BTreeMap<usize, Sum>,
    steps: BTreeMap<Ms, Sum>,
    /// When it was in a turn: oldest first, none overlapping.
    worked: Vec<Span>,
}

impl Part {
    fn together(parts: &[Self]) -> Self {
        let mut all = Self {
            worked: worked::together(parts.iter().flat_map(|part| part.worked.iter().copied())),
            ..Self::default()
        };
        for part in parts {
            all.sum.add(&part.sum);
            for (model, sum) in &part.models {
                all.models.entry(*model).or_default().add(sum);
            }
            for (step, sum) in &part.steps {
                all.steps.entry(*step).or_default().add(sum);
            }
        }
        all
    }

    fn steps(&self, ask: &SpendAsk) -> Option<Vec<SpendStep>> {
        let worked = worked::by_step(&self.worked, ask.step?);
        let mut steps = self.steps.clone();
        for at in worked.keys() {
            steps.entry(*at).or_default();
        }
        let write = |(at, sum): (Ms, Sum)| SpendStep {
            at_ms: at,
            tokens: sum.tokens.total(),
            cost_micro_usd: sum.cost(),
            by_kind: ask.kinds.then(|| sum.by_kind()),
            worked_ms: ask
                .worked
                .then(|| worked.get(&at).copied().unwrap_or_default()),
        };
        Some(steps.into_iter().map(write).collect())
    }
}

/// Usage added up: tokens, and dollars in pico-USD until they are rounded.
#[derive(Debug, Clone, Copy, Default)]
struct Sum {
    tokens: SpendTokens,
    /// In the order of [`rosetta_pricing::Quote::by_kind`]. An amount whose
    /// kinds are not known stands in the last. None: no price.
    costs: [Option<i64>; 5],
    unpriced: i64,
    unrecorded: i64,
}

/// Six token columns from `at`, in the order every statement here names them.
fn tokens(row: &Row<'_>, at: usize) -> rusqlite::Result<SpendTokens> {
    let count = |index: usize| -> rusqlite::Result<i64> {
        Ok(row.get::<_, Option<i64>>(at + index)?.unwrap_or(0))
    };
    Ok(SpendTokens {
        input: count(0)?,
        output: count(1)?,
        cache_read: count(2)?,
        cache_write: count(3)?,
        cache_write_1h: count(4)?,
        thinking: count(5)?,
    })
}

/// A cost is unknown only where tokens were used and none has a price.
fn known(cost: Option<i64>, tokens: i64) -> Option<i64> {
    cost.or((tokens == 0).then_some(0))
}

impl Sum {
    /// A row of [`usage_sql::TREE_RECORDS`].
    fn of_record(book: &'static Book, row: &Row<'_>) -> rusqlite::Result<Self> {
        let tokens = tokens(row, 5)?;
        let request = pricing::request(|at| row.get_ref(at + 2).unwrap_or(ValueRef::Null));
        let quote = request.and_then(|request| book.quote(&request).ok());
        Ok(Self {
            tokens,
            costs: quote.map_or([None; 5], |quote| quote.by_kind.map(Some)),
            unpriced: if quote.is_some() { 0 } else { tokens.total() },
            unrecorded: row.get(15)?,
        })
    }

    fn is_nothing(&self) -> bool {
        self.tokens.total() == 0 && self.cost().is_none_or(|cost| cost == 0) && self.unrecorded == 0
    }

    fn add(&mut self, other: &Self) {
        self.tokens.add(&other.tokens);
        for (sum, cost) in self.costs.iter_mut().zip(other.costs) {
            *sum = match (*sum, cost) {
                (Some(sum), Some(cost)) => Some(sum + cost),
                (sum, cost) => sum.or(cost),
            };
        }
        self.unpriced += other.unpriced;
        self.unrecorded += other.unrecorded;
    }

    fn cost(&self) -> Option<i64> {
        let costs = self.costs.iter().flatten().copied();
        known(costs.reduce(|sum, cost| sum + cost), self.tokens.total())
    }

    /// Costliest first, then by tokens.
    fn rank(&self) -> Reverse<(Option<i64>, i64)> {
        Reverse((self.cost(), self.tokens.total()))
    }

    fn figure(&self, ask: &SpendAsk) -> SpendFigure {
        SpendFigure {
            tokens: self.tokens,
            cost_micro_usd: self.cost(),
            by_kind: ask.kinds.then(|| self.by_kind()),
            unpriced_tokens: self.unpriced,
            unrecorded_output: self.unrecorded,
        }
    }

    fn by_kind(&self) -> SpendKinds {
        let kind = |at: usize, tokens| SpendKind {
            tokens,
            cost_micro_usd: known(self.costs[at], tokens),
        };
        let tokens = &self.tokens;
        SpendKinds {
            input: kind(0, tokens.input),
            cache_write: kind(1, tokens.cache_write + tokens.cache_write_1h),
            cache_read: kind(2, tokens.cache_read),
            output: kind(3, tokens.output + tokens.thinking),
            other: kind(4, 0),
        }
    }
}

impl SpendTokens {
    fn total(&self) -> i64 {
        self.input
            + self.cache_write
            + self.cache_write_1h
            + self.cache_read
            + self.output
            + self.thinking
    }

    fn add(&mut self, other: &Self) {
        self.input += other.input;
        self.cache_write += other.cache_write;
        self.cache_write_1h += other.cache_write_1h;
        self.cache_read += other.cache_read;
        self.output += other.output;
        self.thinking += other.thinking;
    }
}

/// Turns exact pico-USD into whole micro-USD that add up to the exact total,
/// rounded.
#[derive(Default)]
struct Rounding {
    exact: i64,
    written: i64,
}

impl Rounding {
    fn write(&mut self, sum: &mut Sum) {
        for cost in sum.costs.iter_mut().flatten() {
            self.exact += *cost;
            let written = pico_to_micro(self.exact);
            *cost = written - self.written;
            self.written = written;
        }
    }
}
