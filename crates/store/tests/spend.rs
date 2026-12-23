//! The one spend read (docs/ARCHITECTURE.md §4.1.3): its parts add up to the
//! whole exactly, however it is asked, and the whole is what the session's
//! usage records cost.

use std::collections::{BTreeMap, BTreeSet};

use rosetta_core::rows::{
    MessageKind, MessageRow, RuntimeRow, SessionRole, SessionRow, SessionUsageRow, StreamState,
    TokenSnapshot, UsageScope,
};
use rosetta_core::{GroupDerivation, IngestOp, ModelUsageTotal, ResponseGroup, SessionUsageTotals};
use rosetta_pricing::{Request, list_cost, pico_to_micro};
use rosetta_store::spend::{
    MAX_SUBAGENTS, SpendAsk, SpendFigure, SpendKinds, SpendSession, SpendStep, SpendTokens,
    roots_with_usage, session_spend,
};
use rosetta_store::{Batch, Store, queries, turn_read};

const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;
/// A whole hour, 2026-09-01 08:00 UTC.
const AT: i64 = 1_788_249_600_000;
const HAIKU: &str = "claude-haiku-4-5";
/// Its price changes inside the days the made-up sessions run.
const DATED: &str = "gpt-5.6-sol";
const DATED_CHANGE: i64 = 1_787_270_400_000;
const NO_PRICE: &str = "nobody-prices-this-1";
/// Where a made-up session's thirty hours can begin.
const STARTS: [i64; 2] = [DATED_CHANGE - 6 * HOUR, AT];

fn runtime() -> IngestOp {
    IngestOp::Runtime(RuntimeRow {
        id: "rt".into(),
        kind: "claude-code".into(),
        data_root: "/fixture".into(),
        enabled: true,
        account: None,
        config: None,
        skills: None,
        versions_seen: None,
        discovered_at: AT,
        label: None,
        provenance: Default::default(),
    })
}

fn session(id: &str, parent: Option<&str>) -> IngestOp {
    IngestOp::SessionMeta(SessionRow {
        id: id.into(),
        native_session_id: id.into(),
        runtime_id: "rt".into(),
        project_id: None,
        cwd: None,
        parent_session_id: parent.map(str::to_owned),
        delegation: None,
        root_session_id: "root".into(),
        role: match parent {
            Some(_) => SessionRole::Subagent,
            None => SessionRole::Main,
        },
        title: parent.map(|_| format!("kind of {id}")),
        summary: None,
        started_at: AT,
        updated_at: AT,
        activity: None,
        stream_state: StreamState::Indexed,
    })
}

fn row(id: &str, ordinal: i64, kind: MessageKind, at: Option<i64>) -> MessageRow {
    MessageRow {
        timeline_id: format!("{id}:{ordinal}"),
        session_id: id.into(),
        ordinal,
        kind,
        subtype: None,
        uuid: None,
        parent_uuid: None,
        ts: at,
        model: None,
        effort: None,
        content: Some("words".into()),
        tool: None,
        attachments: Vec::new(),
        citations: Vec::new(),
        group: None,
        response: None,
        block_index: None,
        branch_tool_id: None,
        usage: None,
        agent_version: None,
        src_cursor: None,
        src_offset: None,
    }
}

fn prompt(id: &str, ordinal: i64, at: i64) -> Vec<IngestOp> {
    IngestOp::project_message(row(id, ordinal, MessageKind::User, Some(at)))
}

fn reply(
    id: &str,
    ordinal: i64,
    at: Option<i64>,
    model: Option<&str>,
    usage: TokenSnapshot,
) -> Vec<IngestOp> {
    IngestOp::project_message(MessageRow {
        model: model.map(str::to_owned),
        usage: Some(usage),
        ..row(id, ordinal, MessageKind::Agent, at)
    })
}

fn io(input: i64, output: i64) -> TokenSnapshot {
    TokenSnapshot {
        input: Some(input),
        output: Some(output),
        ..TokenSnapshot::default()
    }
}

fn store(ops: Vec<IngestOp>) -> Store {
    let mut store = Store::open_in_memory().unwrap();
    apply(&mut store, ops);
    store
}

fn apply(store: &mut Store, ops: Vec<IngestOp>) {
    store
        .apply(&Batch {
            ops,
            ..Batch::default()
        })
        .unwrap();
}

/// Everything, in every part, without steps.
fn all() -> SpendAsk {
    SpendAsk {
        since: 0,
        until: i64::MAX,
        step: None,
        kinds: true,
        members: true,
        worked: true,
    }
}

fn ask(store: &Store, ask: &SpendAsk) -> SpendSession {
    let root = queries::session(store.conn(), "root").unwrap().unwrap();
    session_spend(store.conn(), &root, "claude-code", ask).unwrap()
}

/// One thing that was used, as the test knows it.
#[derive(Debug, Clone)]
struct Fact {
    member: String,
    at: i64,
    model: String,
    tokens: SpendTokens,
    /// Exact pico-USD.
    cost: Option<i64>,
    unrecorded: i64,
}

impl Fact {
    fn record(member: &str, at: Option<i64>, model: Option<&str>, usage: &TokenSnapshot) -> Self {
        let count = |tokens: Option<i64>| tokens.unwrap_or(0);
        let prompt = [
            usage.input,
            usage.cache_read,
            usage.cache_write,
            usage.cache_write_1h,
        ];
        Self {
            member: member.into(),
            at: at.unwrap_or(0),
            model: model.unwrap_or("unknown").into(),
            tokens: SpendTokens {
                input: count(usage.input),
                cache_write: count(usage.cache_write),
                cache_write_1h: count(usage.cache_write_1h),
                cache_read: count(usage.cache_read),
                output: count(usage.output),
                thinking: count(usage.thinking),
            },
            cost: model.and_then(|model| list_cost(&Request::from_usage(model, at, usage)).ok()),
            unrecorded: i64::from(prompt.iter().any(Option::is_some) && usage.output.is_none()),
        }
    }

    fn holds_something(&self) -> bool {
        total(&self.tokens) > 0 || self.cost.unwrap_or(0) != 0 || self.unrecorded > 0
    }
}

/// What the saved totals added, as the hour rows hold it. The rule behind it
/// has its own tests (`usage_totals.rs`).
fn added(store: &Store) -> Vec<Fact> {
    let mut rows = store
        .conn()
        .prepare(
            "SELECT session_id, hour_ts, model, COALESCE(in_tokens, 0),
                    COALESCE(cache_w_tokens, 0), COALESCE(cache_r_tokens, 0),
                    COALESCE(out_tokens, 0), COALESCE(think_tokens, 0), cost_pusd
             FROM usage_bucket WHERE source = 'reported'",
        )
        .unwrap();
    rows.query_map([], |row| {
        Ok(Fact {
            member: row.get(0)?,
            at: row.get(1)?,
            model: row.get(2)?,
            tokens: SpendTokens {
                input: row.get(3)?,
                cache_write: row.get(4)?,
                cache_write_1h: 0,
                cache_read: row.get(5)?,
                output: row.get(6)?,
                thinking: row.get(7)?,
            },
            cost: row.get(8)?,
            unrecorded: 0,
        })
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

fn total(tokens: &SpendTokens) -> i64 {
    tokens.input
        + tokens.cache_write
        + tokens.cache_write_1h
        + tokens.cache_read
        + tokens.output
        + tokens.thinking
}

fn plus(sum: &mut SpendTokens, more: &SpendTokens) {
    sum.input += more.input;
    sum.cache_write += more.cache_write;
    sum.cache_write_1h += more.cache_write_1h;
    sum.cache_read += more.cache_read;
    sum.output += more.output;
    sum.thinking += more.thinking;
}

/// Parts added up: tokens, dollars, tokens without a price, outputs that were
/// never recorded.
#[derive(Debug, Default, PartialEq)]
struct Added {
    tokens: SpendTokens,
    cost: i64,
    unpriced: i64,
    unrecorded: i64,
}

fn figures<'a>(figures: impl Iterator<Item = &'a SpendFigure>) -> Added {
    let mut sum = Added::default();
    for figure in figures {
        plus(&mut sum.tokens, &figure.tokens);
        sum.cost += figure.cost_micro_usd.unwrap_or(0);
        sum.unpriced += figure.unpriced_tokens;
        sum.unrecorded += figure.unrecorded_output;
    }
    sum
}

/// The figure these facts make: tokens and marks exactly, and the exact
/// dollars rounded once.
fn expected<'a>(facts: impl Iterator<Item = &'a Fact>) -> SpendFigure {
    let mut figure = SpendFigure::default();
    let mut cost = None;
    for fact in facts {
        plus(&mut figure.tokens, &fact.tokens);
        figure.unrecorded_output += fact.unrecorded;
        match fact.cost {
            Some(pico) => cost = Some(cost.unwrap_or(0) + pico),
            None => figure.unpriced_tokens += total(&fact.tokens),
        }
    }
    if cost.is_none() && total(&figure.tokens) == 0 {
        cost = Some(0);
    }
    figure.cost_micro_usd = cost.map(pico_to_micro);
    figure
}

/// A figure without its kinds.
fn bare(figure: &SpendFigure) -> SpendFigure {
    SpendFigure {
        by_kind: None,
        ..figure.clone()
    }
}

/// A part's dollars can be some micro-dollars off the exact amount, because
/// all parts add up. The rest is exact.
fn assert_part(part: &SpendFigure, facts: &SpendFigure, why: &str) {
    assert_eq!(part.tokens, facts.tokens, "{why}");
    assert_eq!(part.unpriced_tokens, facts.unpriced_tokens, "{why}");
    assert_eq!(part.unrecorded_output, facts.unrecorded_output, "{why}");
    assert_eq!(
        part.cost_micro_usd.is_some(),
        facts.cost_micro_usd.is_some(),
        "{why}"
    );
    let off = part.cost_micro_usd.unwrap_or(0) - facts.cost_micro_usd.unwrap_or(0);
    assert!(off.abs() < 1_000, "{why}: {off} micro-dollars off");
}

fn assert_kinds(kinds: &SpendKinds, tokens: i64, cost: Option<i64>, why: &str) {
    let kinds = [
        kinds.input,
        kinds.cache_write,
        kinds.cache_read,
        kinds.output,
        kinds.other,
    ];
    let sum: i64 = kinds.iter().map(|kind| kind.tokens).sum();
    assert_eq!(sum, tokens, "{why}: tokens by kind");
    let sum: i64 = kinds.iter().filter_map(|kind| kind.cost_micro_usd).sum();
    assert_eq!(sum, cost.unwrap_or(0), "{why}: dollars by kind");
}

fn assert_figure_kinds(figure: &SpendFigure, asked: bool, why: &str) {
    assert_eq!(figure.by_kind.is_some(), asked, "{why}");
    if let Some(kinds) = &figure.by_kind {
        assert_kinds(kinds, total(&figure.tokens), figure.cost_micro_usd, why);
        assert_eq!(kinds.input.tokens, figure.tokens.input, "{why}");
        assert_eq!(kinds.cache_read.tokens, figure.tokens.cache_read, "{why}");
        assert_eq!(kinds.other.tokens, 0, "{why}");
    }
}

/// The steps add up to the figure they are the steps of.
fn assert_steps(steps: &[SpendStep], figure: &SpendFigure, ask: &SpendAsk, why: &str) {
    let tokens: i64 = steps.iter().map(|step| step.tokens).sum();
    assert_eq!(tokens, total(&figure.tokens), "{why}: tokens by step");
    let cost: i64 = steps.iter().filter_map(|step| step.cost_micro_usd).sum();
    assert_eq!(
        cost,
        figure.cost_micro_usd.unwrap_or(0),
        "{why}: dollars by step"
    );
    let each = ask.step.unwrap();
    assert!(
        steps.windows(2).all(|two| two[0].at_ms < two[1].at_ms),
        "{why}"
    );
    for step in steps {
        assert_eq!(step.at_ms.rem_euclid(each), 0, "{why}");
        assert_eq!(step.by_kind.is_some(), ask.kinds, "{why}");
        assert_eq!(step.worked_ms.is_some(), ask.worked, "{why}");
        if let Some(kinds) = &step.by_kind {
            assert_kinds(kinds, step.tokens, step.cost_micro_usd, why);
        }
        assert!(
            step.tokens > 0
                || step.cost_micro_usd != Some(0)
                || step.worked_ms.unwrap_or(0) > 0
                || figure.unrecorded_output > 0,
            "{why}: an empty step"
        );
    }
}

type Span = (i64, i64);

/// The time any span covers, cut wherever a span begins or ends.
fn cover(spans: &[Span]) -> Vec<Span> {
    let moments: BTreeSet<i64> = spans
        .iter()
        .flat_map(|(first, last)| [*first, *last])
        .collect();
    let moments: Vec<i64> = moments.into_iter().collect();
    moments
        .windows(2)
        .map(|two| (two[0], two[1]))
        .filter(|(from, to)| {
            spans
                .iter()
                .any(|(first, last)| first <= from && to <= last)
        })
        .collect()
}

fn covered(cover: &[Span], from: i64, to: i64) -> i64 {
    cover
        .iter()
        .map(|(first, last)| (*last.min(&to) - *first.max(&from)).max(0))
        .sum()
}

/// A session tree made up from a seed, and everything it used.
struct World {
    store: Store,
    members: Vec<String>,
    facts: Vec<Fact>,
    /// When each member was in a turn, as its outline says.
    turns: BTreeMap<String, Vec<Span>>,
}

/// splitmix64: a seeded source with no dependency.
struct Mix(u64);

impl Mix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, end: i64) -> i64 {
        (self.next() % end as u64) as i64
    }

    fn one_in(&mut self, times: i64) -> bool {
        self.below(times) == 0
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len() as i64) as usize]
    }

    /// Often the edge of an hour, where a wrong comparison shows.
    fn moment(&mut self, start: i64) -> i64 {
        let hour = start + self.below(30) * HOUR;
        match self.below(6) {
            0 => hour,
            1 => hour - 1,
            _ => hour + self.below(HOUR),
        }
    }

    fn usage(&mut self) -> TokenSnapshot {
        let mut some = |most: i64| (!self.one_in(4)).then(|| self.below(most));
        TokenSnapshot {
            input: some(3_000),
            cache_read: some(400_000),
            cache_write: some(20_000),
            cache_write_1h: some(9_000),
            output: some(4_000),
            thinking: some(2_000),
            web_searches: some(3).filter(|searches| *searches > 0),
            ..TokenSnapshot::default()
        }
    }
}

impl World {
    fn new(seed: u64) -> Self {
        let mut mix = Mix(seed);
        let subagents = mix.pick(&[0, 1, 3, 12, MAX_SUBAGENTS as i64, 57]);
        let members: Vec<String> = std::iter::once("root".to_owned())
            .chain((0..subagents).map(|at| format!("agent-{at:03}")))
            .collect();
        let mut ops = vec![runtime(), session("root", None)];
        for (at, id) in members.iter().enumerate().skip(1) {
            // Any member before it can be the parent: subagents start others.
            let parent = &members[mix.below(at as i64) as usize];
            ops.push(session(id, Some(parent)));
        }
        let mut facts = Vec::new();
        for id in &members {
            let start = mix.pick(&STARTS);
            for ordinal in 0..mix.pick(&[0, 1, 4, 14]) {
                let at = mix.moment(start);
                if mix.one_in(4) {
                    ops.extend(prompt(id, ordinal, at));
                    continue;
                }
                let at = (!mix.one_in(12)).then_some(at);
                let model = mix.pick(&[
                    Some(HAIKU),
                    Some("claude-opus-5-6"),
                    Some(DATED),
                    Some(NO_PRICE),
                    None,
                ]);
                let usage = mix.usage();
                if mix.one_in(3) {
                    let usage = TokenSnapshot {
                        scope: mix.pick(&[UsageScope::Request, UsageScope::Aggregate]),
                        ..usage
                    };
                    facts.push(Fact::record(id, at, model, &usage));
                    ops.push(IngestOp::SessionUsage(SessionUsageRow {
                        session_id: id.clone(),
                        key: format!("sample-{ordinal}"),
                        ts: at.unwrap_or(0),
                        model: model.map(str::to_owned),
                        tokens: usage,
                        identity: None,
                    }));
                } else {
                    facts.push(Fact::record(id, at, model, &usage));
                    ops.extend(reply(id, ordinal, at, model, usage));
                }
            }
            if mix.one_in(4) {
                let (one, other) = (mix.moment(start), mix.moment(start));
                ops.push(IngestOp::SessionUsageTotals(SessionUsageTotals {
                    session_id: id.clone(),
                    since: one.min(other),
                    ts: one.max(other),
                    models: vec![ModelUsageTotal {
                        model: mix.pick(&[HAIKU, NO_PRICE]).into(),
                        input: mix.below(900_000),
                        output: mix.below(90_000),
                        thinking: None,
                        cache_read: mix.below(9_000_000),
                        cache_write: mix.below(900_000),
                        web_searches: 0,
                        estimated_pico_usd: mix.one_in(2).then(|| mix.below(9_000_000_000_000)),
                        billed_pico_usd: None,
                        own_requests: None,
                    }],
                }));
            }
        }
        let store = store(ops);
        facts.extend(added(&store));
        facts.retain(Fact::holds_something);
        let turns = members
            .iter()
            .map(|id| {
                let outline = turn_read::turn_outline(store.conn(), id).unwrap();
                let spans = outline
                    .iter()
                    .filter_map(|turn| Some((turn.first_at?, turn.last_at?)));
                (id.clone(), spans.collect())
            })
            .collect();
        Self {
            store,
            members,
            facts,
            turns,
        }
    }

    /// Windows that begin or end at, or just beside, something that was used.
    fn ask(&self, mix: &mut Mix) -> SpendAsk {
        let mut edge = |far: i64| match (mix.below(5), self.facts.len()) {
            (0, _) | (_, 0) => far,
            (1, _) => {
                let start = mix.pick(&STARTS);
                mix.moment(start)
            }
            (2, facts) => self.facts[mix.below(facts as i64) as usize].at + 1,
            (_, facts) => self.facts[mix.below(facts as i64) as usize].at,
        };
        let (from, to) = (edge(0), edge(AT + 400 * DAY));
        let worked = mix.one_in(2);
        // Every step of a turn holds working time, and a turn here can last
        // thirty hours.
        let finest = if worked { 300_000 } else { 7_000 };
        SpendAsk {
            since: from.min(to),
            until: from.max(to) + 1,
            step: mix.pick(&[
                None,
                Some(finest),
                Some(300_000),
                Some(HOUR),
                Some(HOUR * 3 / 2),
                Some(DAY),
            ]),
            kinds: mix.one_in(2),
            members: mix.one_in(2),
            worked,
        }
    }

    /// When any of `members` was in a turn.
    fn at_work<'a>(&self, members: impl Iterator<Item = &'a String>) -> Vec<Span> {
        let turns: Vec<Span> = members.flat_map(|id| self.turns[id].clone()).collect();
        cover(&turns)
    }

    fn check(&self, ask: &SpendAsk, got: &SpendSession, why: &str) {
        let inside: Vec<&Fact> = self
            .facts
            .iter()
            .filter(|fact| (ask.since..ask.until).contains(&fact.at))
            .collect();
        let part = |keep: &dyn Fn(&Fact) -> bool| {
            expected(inside.iter().copied().filter(|fact| keep(fact)))
        };

        // The whole is what the records cost, to the micro-dollar.
        assert_eq!(bare(&got.total), expected(self.facts.iter()), "{why}");
        assert_eq!(bare(&got.window), part(&|_| true), "{why}");
        assert_figure_kinds(&got.total, ask.kinds, why);
        assert_figure_kinds(&got.window, ask.kinds, why);
        let window = figures([&got.window].into_iter());

        // By model.
        assert_eq!(
            figures(got.models.iter().map(|model| &model.figure)),
            window,
            "{why}: the models"
        );
        let named: BTreeSet<&str> = got.models.iter().map(|m| m.model.as_str()).collect();
        assert_eq!(named.len(), got.models.len(), "{why}");
        let used: BTreeSet<&str> = inside.iter().map(|fact| fact.model.as_str()).collect();
        assert_eq!(named, used, "{why}");
        for model in &got.models {
            assert_part(
                &model.figure,
                &part(&|fact| fact.model == model.model),
                &format!("{why}, {}", model.model),
            );
            assert_figure_kinds(&model.figure, ask.kinds, why);
        }

        // By step.
        assert_eq!(got.steps.is_some(), ask.step.is_some(), "{why}");
        for step in got.steps.iter().flatten() {
            let end = step.at_ms + ask.step.unwrap();
            let facts = part(&|fact| (step.at_ms..end).contains(&fact.at));
            assert_eq!(step.tokens, total(&facts.tokens), "{why}");
        }
        if let Some(steps) = &got.steps {
            assert_steps(steps, &got.window, ask, why);
        }

        // Working time: the outlines' turns, laid over each other.
        let at_work = self.at_work(self.members.iter());
        let worked = |at_work: &[Span]| ask.worked.then(|| covered(at_work, ask.since, ask.until));
        assert_eq!(got.worked_ms, worked(&at_work), "{why}");
        if let (true, Some(steps)) = (ask.worked, &got.steps) {
            for step in steps {
                let (from, to) = (step.at_ms, step.at_ms + ask.step.unwrap());
                let inside = covered(&at_work, from.max(ask.since), to.min(ask.until));
                assert_eq!(step.worked_ms, Some(inside), "{why}");
            }
            let sum: i64 = steps.iter().filter_map(|step| step.worked_ms).sum();
            assert_eq!(Some(sum), got.worked_ms, "{why}");
        }

        // By member.
        assert_eq!(got.members.is_some(), ask.members, "{why}");
        let Some(members) = &got.members else {
            return;
        };
        assert_eq!(
            figures(members.iter().map(|member| &member.figure)),
            window,
            "{why}: the members"
        );
        let holds: BTreeSet<&String> = self
            .members
            .iter()
            .filter(|id| {
                inside.iter().any(|fact| fact.member == **id)
                    || worked(&self.at_work([*id].into_iter())).unwrap_or(0) > 0
            })
            .collect();
        let named: BTreeSet<&String> = members.iter().filter_map(|m| m.id.as_ref()).collect();
        let subagents = holds.iter().filter(|id| **id != "root").count();
        let others: Vec<&String> = holds.difference(&named).copied().collect();
        assert_eq!(members[0].id.as_deref(), Some("root"), "{why}");
        assert_eq!(named.len(), subagents.min(MAX_SUBAGENTS) + 1, "{why}");
        assert_eq!(
            members
                .iter()
                .filter_map(|member| member.others)
                .collect::<Vec<_>>(),
            if others.is_empty() {
                vec![]
            } else {
                vec![others.len() as u32]
            },
            "{why}"
        );
        for (at, member) in members.iter().enumerate() {
            let mine: Vec<&String> = match &member.id {
                Some(id) => vec![id],
                None => others.clone(),
            };
            assert_eq!(member.root, at == 0, "{why}");
            assert_eq!(member.others.is_some(), member.id.is_none(), "{why}");
            assert_eq!(
                member.kind,
                (at > 0)
                    .then(|| member.id.as_ref().map(|id| format!("kind of {id}")))
                    .flatten(),
                "{why}"
            );
            assert_part(
                &member.figure,
                &part(&|fact| mine.contains(&&fact.member)),
                &format!("{why}, {:?}", member.id),
            );
            assert_figure_kinds(&member.figure, ask.kinds, why);
            let at_work = self.at_work(mine.iter().copied());
            assert_eq!(member.worked_ms, worked(&at_work), "{why}");
            assert_eq!(member.steps.is_some(), ask.step.is_some(), "{why}");
            if let Some(steps) = &member.steps {
                assert_steps(steps, &member.figure, ask, why);
            }
        }
        let rank = |member: &rosetta_store::spend::SpendMember| {
            (member.figure.cost_micro_usd, total(&member.figure.tokens))
        };
        let listed: Vec<_> = members[1..].iter().filter(|m| m.id.is_some()).collect();
        assert!(
            listed.windows(2).all(|two| rank(two[0]) >= rank(two[1])),
            "{why}: the costliest first"
        );

        // A step is the members' steps at that moment.
        if let Some(steps) = &got.steps {
            let mut sums: BTreeMap<i64, (i64, i64)> = BTreeMap::new();
            for step in members
                .iter()
                .flat_map(|member| member.steps.iter().flatten())
            {
                let sum = sums.entry(step.at_ms).or_default();
                sum.0 += step.tokens;
                sum.1 += step.cost_micro_usd.unwrap_or(0);
            }
            let steps: BTreeMap<i64, (i64, i64)> = steps
                .iter()
                .map(|step| (step.at_ms, (step.tokens, step.cost_micro_usd.unwrap_or(0))))
                .collect();
            assert_eq!(sums, steps, "{why}: the members' steps");
        }
    }
}

#[test]
fn the_parts_add_up_to_the_whole_however_it_is_asked() {
    for seed in 0..40 {
        let world = World::new(seed);
        let mut mix = Mix(seed ^ 0xA5C);
        let mut asks = vec![all()];
        asks.extend((0..12).map(|_| world.ask(&mut mix)));
        for ask in asks {
            let got = self::ask(&world.store, &ask);
            world.check(&ask, &got, &format!("seed {seed}, {ask:?}"));
        }
        // From the beginning, the window is the whole life.
        let whole = self::ask(&world.store, &all());
        assert_eq!(bare(&whole.window), bare(&whole.total), "seed {seed}");
    }
}

/// The window and the total are one figure in every shape of ask.
#[test]
fn splitting_an_answer_changes_no_figure_of_it() {
    for seed in 200..210 {
        let world = World::new(seed);
        let mut mix = Mix(seed);
        for _ in 0..4 {
            let plain = SpendAsk {
                step: None,
                kinds: false,
                members: false,
                worked: false,
                ..world.ask(&mut mix)
            };
            let answer = ask(&world.store, &plain);
            for step in [None, Some(60_000), Some(HOUR), Some(DAY)] {
                for kinds in [false, true] {
                    let split = ask(
                        &world.store,
                        &SpendAsk {
                            step,
                            kinds,
                            members: true,
                            ..plain
                        },
                    );
                    let why = format!("seed {seed}, {plain:?}, {step:?}, {kinds}");
                    assert_eq!(bare(&split.window), answer.window, "{why}");
                    assert_eq!(bare(&split.total), answer.total, "{why}");
                }
            }
        }
    }
}

#[test]
fn a_request_is_split_by_kind_at_the_price_of_each() {
    let usage = TokenSnapshot {
        input: Some(1_000),
        cache_read: Some(200_000),
        cache_write: Some(8_000),
        cache_write_1h: Some(2_000),
        output: Some(400),
        thinking: Some(600),
        web_searches: Some(3),
        ..TokenSnapshot::default()
    };
    let mut ops = vec![runtime(), session("root", None)];
    ops.extend(reply("root", 0, Some(AT), Some(HAIKU), usage));
    let got = ask(&store(ops), &all());

    // Haiku 4.5, a million tokens: $1 input, $5 output, $1.25 and $2 cache
    // write, $0.10 cache read. A web search is one cent.
    let kinds = got.window.by_kind.unwrap();
    let cost = |kind: rosetta_store::spend::SpendKind| (kind.tokens, kind.cost_micro_usd);
    assert_eq!(cost(kinds.input), (1_000, Some(1_000)));
    assert_eq!(cost(kinds.cache_write), (10_000, Some(10_000 + 4_000)));
    assert_eq!(cost(kinds.cache_read), (200_000, Some(20_000)));
    assert_eq!(cost(kinds.output), (1_000, Some(5_000)));
    assert_eq!(cost(kinds.other), (0, Some(30_000)));
    assert_eq!(got.window.cost_micro_usd, Some(70_000));
}

#[test]
fn the_window_holds_its_first_moment_and_not_its_last() {
    let mut ops = vec![runtime(), session("root", None)];
    for (ordinal, at) in [AT - 1, AT, AT + 299_999, AT + 300_000]
        .into_iter()
        .enumerate()
    {
        let tokens = 10_i64.pow(ordinal as u32);
        ops.extend(reply(
            "root",
            ordinal as i64,
            Some(at),
            Some(HAIKU),
            io(tokens, 0),
        ));
    }
    let store = store(ops);
    for kinds in [false, true] {
        let input = |since, until| {
            let window = SpendAsk {
                since,
                until,
                kinds,
                ..all()
            };
            ask(&store, &window).window.tokens.input
        };
        assert_eq!(input(AT, AT + 300_000), 110);
        assert_eq!(input(AT - 1, AT + 300_000), 111);
        assert_eq!(input(AT, AT + 300_001), 1_110);
        assert_eq!(input(AT + 1, AT + 299_999), 0);

        let steps = ask(
            &store,
            &SpendAsk {
                step: Some(300_000),
                kinds,
                ..all()
            },
        )
        .steps
        .unwrap();
        let steps: Vec<_> = steps.iter().map(|step| (step.at_ms, step.tokens)).collect();
        assert_eq!(steps, [(AT - 300_000, 1), (AT, 110), (AT + 300_000, 1_000)]);
    }
}

/// What Claude Code's `cost-state` adds is no reply: it stands where it was
/// read, on its model's line, and belongs to no token kind's price.
#[test]
fn a_saved_total_stands_at_its_reading_and_in_its_model() {
    let mut ops = vec![runtime(), session("root", None)];
    ops.extend(reply("root", 0, Some(AT), Some(HAIKU), io(1_000, 0)));
    ops.push(IngestOp::SessionUsageTotals(SessionUsageTotals {
        session_id: "root".into(),
        since: AT,
        ts: AT + 5 * HOUR + 1_234_567,
        models: vec![ModelUsageTotal {
            model: HAIKU.into(),
            input: 3_000,
            output: 0,
            thinking: None,
            cache_read: 0,
            cache_write: 0,
            web_searches: 0,
            estimated_pico_usd: Some(4_000_000_000),
            billed_pico_usd: None,
            own_requests: None,
        }],
    }));
    let got = ask(
        &store(ops),
        &SpendAsk {
            step: Some(300_000),
            ..all()
        },
    );
    let steps: Vec<_> = got
        .steps
        .iter()
        .flatten()
        .map(|step| (step.at_ms, step.tokens, step.cost_micro_usd))
        .collect();
    assert_eq!(
        steps,
        [
            (AT, 1_000, Some(1_000)),
            (AT + 5 * HOUR + 1_200_000, 2_000, Some(3_000))
        ]
    );
    assert_eq!(got.models.len(), 1);
    assert_eq!(got.models[0].figure.cost_micro_usd, Some(4_000));
    let kinds = got.window.by_kind.unwrap();
    assert_eq!(kinds.input.cost_micro_usd, Some(1_000));
    assert_eq!(kinds.other.cost_micro_usd, Some(3_000));
}

#[test]
fn without_a_price_the_cost_is_absent_and_with_nothing_used_it_is_zero() {
    let mut ops = vec![runtime(), session("root", None), session("a", Some("root"))];
    ops.extend(reply("root", 0, Some(AT), Some(NO_PRICE), io(70, 30)));
    let mut store = store(ops);
    let got = ask(&store, &all());
    assert_eq!(got.window.cost_micro_usd, None);
    assert_eq!(got.window.unpriced_tokens, 100);

    let later = SpendAsk {
        since: AT + 1,
        ..all()
    };
    let empty = ask(&store, &later);
    assert_eq!(empty.window.cost_micro_usd, Some(0));
    assert_eq!(empty.total.cost_micro_usd, None);
    assert!(empty.models.is_empty());

    // A reply that used nothing gives the others no price, whatever its own.
    apply(&mut store, reply("a", 1, Some(AT), Some(HAIKU), io(0, 0)));
    for kinds in [false, true] {
        let got = ask(&store, &SpendAsk { kinds, ..all() });
        assert_eq!(got.window.cost_micro_usd, None);
        assert_eq!(got.total.cost_micro_usd, None);
    }

    // One priced reply beside it: at least that much, and it says so.
    apply(
        &mut store,
        reply("a", 0, Some(AT), Some(HAIKU), io(1_000, 0)),
    );
    let got = ask(&store, &all());
    assert_eq!(got.window.cost_micro_usd, Some(1_000));
    assert_eq!(got.window.unpriced_tokens, 100);
}

/// Two subagents work side by side: the session was at work once, not twice.
#[test]
fn turns_that_overlap_are_one_working_time() {
    let mut ops = vec![
        runtime(),
        session("root", None),
        session("a", Some("root")),
        session("b", Some("root")),
    ];
    let minute = 60_000;
    for (id, from, to) in [("root", 0, 2), ("a", 1, 11), ("b", 6, 14), ("root", 40, 41)] {
        let ordinal = from;
        ops.extend(prompt(id, ordinal, AT + from * minute));
        let ended = Some(AT + to * minute);
        ops.extend(reply(id, ordinal + 1, ended, Some(HAIKU), io(1, 1)));
    }
    let store = store(ops);
    let got = ask(
        &store,
        &SpendAsk {
            since: AT,
            until: AT + 45 * minute,
            step: Some(10 * minute),
            ..all()
        },
    );
    assert_eq!(got.worked_ms, Some(15 * minute));
    let steps: Vec<_> = got.steps.iter().flatten().map(|s| s.worked_ms).collect();
    assert_eq!(steps, [Some(10 * minute), Some(4 * minute), Some(minute)]);
    let members: BTreeMap<_, _> = got
        .members
        .iter()
        .flatten()
        .map(|member| {
            (
                member.id.clone().unwrap(),
                member.worked_ms.unwrap() / minute,
            )
        })
        .collect();
    let minutes = [("a", 10), ("b", 8), ("root", 3)].map(|(id, long)| (id.to_owned(), long));
    assert_eq!(members, BTreeMap::from(minutes));
}

/// A fork's file opens with its origin's turns, their times and all, and the
/// fork can go on inside the last of them.
#[test]
fn a_copied_turn_is_no_working_time() {
    use GroupDerivation::{Copied, Native};
    let minute = 60_000;
    let reply = |ordinal, at: i64, derivation| {
        let mut reply = row("root", ordinal, MessageKind::Agent, Some(AT + at * minute));
        reply.response = Some(ResponseGroup {
            id: format!("reply-{ordinal}"),
            derivation,
        });
        reply.block_index = Some(0);
        IngestOp::project_message(reply)
    };
    let copied = [
        prompt("root", 0, AT),
        reply(1, 5, Copied),
        prompt("root", 2, AT + 10 * minute),
        reply(3, 15, Copied),
    ];
    let neither = row("root", 4, MessageKind::Summary, Some(AT + 20 * minute));
    let ops = || {
        let mut ops = vec![runtime(), session("root", None)];
        ops.extend(copied.concat());
        ops.extend(IngestOp::project_message(neither.clone()));
        ops
    };
    let worked = |own: Vec<Vec<IngestOp>>| {
        let store = store([ops(), own.concat()].concat());
        ask(&store, &all()).worked_ms.unwrap() / minute
    };
    let prompted = vec![prompt("root", 5, AT + 60 * minute), reply(6, 67, Native)];
    assert_eq!(worked(prompted), 7);
    let went_on = vec![reply(5, 21, Native), reply(6, 24, Native)];
    assert_eq!(worked(went_on), 3);
}

/// The most subagents one session here was seen with.
#[test]
fn thousands_of_subagents_are_forty_members_and_the_rest_together() {
    const MANY: i64 = 3_443;
    let mut ops = vec![runtime(), session("root", None)];
    ops.extend(reply("root", 0, Some(AT), Some(HAIKU), io(5, 0)));
    for at in 1..=MANY {
        let id = format!("agent-{at:04}");
        ops.push(session(&id, Some("root")));
        let usage = io(at * 1_000, 0);
        ops.extend(reply(&id, 0, Some(AT + at * 1_000), Some(HAIKU), usage));
    }
    let store = store(ops);
    let got = ask(
        &store,
        &SpendAsk {
            step: Some(300_000),
            kinds: false,
            ..all()
        },
    );
    let members = got.members.unwrap();
    assert_eq!(members.len(), 1 + MAX_SUBAGENTS + 1);
    assert_eq!(members[1].id.as_deref(), Some("agent-3443"));
    assert_eq!(members[40].id.as_deref(), Some("agent-3404"));
    let others = members.last().unwrap();
    assert_eq!(others.others, Some(3_403));
    assert_eq!(others.figure.tokens.input, 3_403 * 3_404 / 2 * 1_000);
    assert_eq!(
        figures(members.iter().map(|member| &member.figure)),
        figures([&got.window].into_iter())
    );
    let of_members: i64 = members
        .iter()
        .flat_map(|member| member.steps.iter().flatten())
        .map(|step| step.tokens)
        .sum();
    assert_eq!(of_members, got.window.tokens.input);
}

#[test]
fn roots_are_found_by_what_their_subagents_used() {
    let mut ops = vec![runtime(), session("root", None), session("a", Some("root"))];
    ops.extend(reply("a", 0, Some(AT + 10), Some(HAIKU), io(1, 1)));
    let store = store(ops);
    let roots = |since, until| roots_with_usage(store.conn(), since, until).unwrap();
    assert_eq!(roots(AT, AT + HOUR), ["root"]);
    assert_eq!(roots(AT + HOUR, AT + 2 * HOUR), [""; 0]);
    assert_eq!(roots(AT - HOUR, AT), [""; 0]);
}
