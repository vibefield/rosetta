//! The price catalog's shape, for the table in the binary and for a price file
//! alike: `generated.rs` instantiates these types with borrowed data, serde
//! reads them from `prices.json` with their own. Both are written by
//! `tools/pricing`, never by hand. Every rate is an exact integer, so pricing
//! never rounds until a service-tier multiplier.

use std::borrow::Cow;

use rosetta_core::ServiceTier;
use serde::de::Error;
use serde::{Deserialize, Deserializer};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// Pico-USD (10⁻¹² USD). Catalog rates are pico-USD per token, exact for any
/// price with at most six decimals per million tokens.
pub type PicoUsd = i64;

/// One model's dated price history under its creator's first-party API.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Model {
    /// genai-prices provider id (`anthropic`, `openai`, `x-ai`, …).
    pub provider: Cow<'static, str>,
    /// Canonical catalog id (genai-prices model id).
    pub id: Cow<'static, str>,
    pub name: Cow<'static, str>,
    /// Every exact name the model is found by, in lower case.
    pub names: Cow<'static, [Cow<'static, str>]>,
    /// genai-prices semantics: tried last to first, the first whose constraint
    /// holds wins, and the first period applies when none holds.
    pub periods: Cow<'static, [Period]>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(from = "FilePeriod")]
pub struct Period {
    pub constraint: Constraint,
    pub prices: Prices,
}

/// A period in the price file: `from` a day, `daily_s` a window of the day, or
/// neither when it always holds.
#[derive(Deserialize)]
struct FilePeriod {
    #[serde(default, deserialize_with = "day")]
    from: Option<i32>,
    daily_s: Option<(u32, u32)>,
    #[serde(flatten)]
    prices: Prices,
}

impl From<FilePeriod> for Period {
    fn from(period: FilePeriod) -> Self {
        let constraint = match (period.from, period.daily_s) {
            (Some(day), _) => Constraint::FromDay(day),
            (None, Some((start_s, end_s))) => Constraint::TimeOfDay { start_s, end_s },
            (None, None) => Constraint::Always,
        };
        Self {
            constraint,
            prices: period.prices,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Constraint {
    Always,
    /// Active from this UTC day (days since 1970-01-01) onward.
    FromDay(i32),
    /// Active during a daily UTC window `[start, end)`, in seconds of the
    /// day; `end < start` wraps past midnight (off-peak pricing).
    TimeOfDay {
        start_s: u32,
        end_s: u32,
    },
}

/// Rates for the units Rosetta records. A missing child rate falls back to its
/// nearest priced ancestor, exactly as genai-prices decomposes usage:
/// 1-hour writes → cache writes → input; cache reads → input; reasoning →
/// output.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Prices {
    pub input: Option<Rate>,
    pub output: Option<Rate>,
    pub cache_read: Option<Rate>,
    pub cache_write: Option<Rate>,
    pub cache_write_1h: Option<Rate>,
    pub output_reasoning: Option<Rate>,
    /// Per server-side web search call.
    pub web_search_call: Option<PicoUsd>,
    /// Per request.
    pub request: Option<PicoUsd>,
}

impl Prices {
    /// The token rates that are stated, by unit.
    pub(crate) fn rates(&self) -> impl Iterator<Item = (&'static str, &Rate)> {
        [
            ("input", &self.input),
            ("output", &self.output),
            ("cache_read", &self.cache_read),
            ("cache_write", &self.cache_write),
            ("cache_write_1h", &self.cache_write_1h),
            ("output_reasoning", &self.output_reasoning),
        ]
        .into_iter()
        .filter_map(|(unit, rate)| Some((unit, rate.as_ref()?)))
    }

    /// The flat fees that are stated, by unit.
    pub(crate) fn fees(&self) -> impl Iterator<Item = (&'static str, PicoUsd)> {
        [
            ("web_search_call", self.web_search_call),
            ("request", self.request),
        ]
        .into_iter()
        .filter_map(|(unit, fee)| Some((unit, fee?)))
    }

    /// Every number in it.
    pub(crate) fn all(&self) -> impl Iterator<Item = PicoUsd> {
        self.rates()
            .flat_map(|(_, rate)| {
                std::iter::once(rate.base).chain(rate.tiers.iter().map(|step| step.rate))
            })
            .chain(self.fees().map(|(_, fee)| fee))
    }
}

/// A per-token rate with long-context tiers. A tier applies to the whole
/// request when its prompt size is strictly greater than `start`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(from = "FileRate")]
pub struct Rate {
    pub base: PicoUsd,
    pub tiers: Cow<'static, [TierStep]>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TierStep {
    pub start: i64,
    pub rate: PicoUsd,
}

/// A rate in the price file: one number, or a base and the `[start, rate]`
/// steps above it.
#[derive(Deserialize)]
#[serde(untagged)]
enum FileRate {
    Flat(PicoUsd),
    Tiered {
        base: PicoUsd,
        above: Vec<(i64, PicoUsd)>,
    },
}

impl From<FileRate> for Rate {
    fn from(rate: FileRate) -> Self {
        let (base, above) = match rate {
            FileRate::Flat(base) => (base, Vec::new()),
            FileRate::Tiered { base, above } => (base, above),
        };
        let tiers = above
            .into_iter()
            .map(|(start, rate)| TierStep { start, rate })
            .collect();
        Self { base, tiers }
    }
}

/// A cited service-tier price rule: the tier's cost is the standard cost times
/// `numerator / denominator`. `model = None` applies to every model of the
/// provider that has no model-specific rule. A dated rule holds from
/// `from_day` (inclusive) until `until_day` (exclusive), UTC days since
/// 1970-01-01; `None` is open-ended.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TierRule {
    pub provider: Cow<'static, str>,
    pub model: Option<Cow<'static, str>>,
    pub tier: ServiceTier,
    pub numerator: u16,
    pub denominator: u16,
    #[serde(default, rename = "from", deserialize_with = "day")]
    pub from_day: Option<i32>,
    #[serde(default, rename = "until", deserialize_with = "day")]
    pub until_day: Option<i32>,
    pub source: Cow<'static, str>,
}

/// A cited residency/regional premium for a qualified route such as
/// `anthropic/us`, applied as a multiplier; dated like a [`TierRule`].
/// `models` empty means every model of the provider.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RouteRule {
    pub route: Cow<'static, str>,
    pub provider: Cow<'static, str>,
    pub models: Cow<'static, [Cow<'static, str>]>,
    pub numerator: u16,
    pub denominator: u16,
    #[serde(default, rename = "from", deserialize_with = "day")]
    pub from_day: Option<i32>,
    #[serde(default, rename = "until", deserialize_with = "day")]
    pub until_day: Option<i32>,
    pub source: Cow<'static, str>,
}

impl TierRule {
    pub fn active(&self, at_day: i64) -> bool {
        window_holds(self.from_day, self.until_day, at_day)
    }

    pub fn dated(&self) -> bool {
        self.from_day.is_some() || self.until_day.is_some()
    }
}

impl RouteRule {
    pub fn active(&self, at_day: i64) -> bool {
        window_holds(self.from_day, self.until_day, at_day)
    }

    pub fn dated(&self) -> bool {
        self.from_day.is_some() || self.until_day.is_some()
    }
}

fn window_holds(from_day: Option<i32>, until_day: Option<i32>, at_day: i64) -> bool {
    from_day.is_none_or(|from| at_day >= i64::from(from))
        && until_day.is_none_or(|until| at_day < i64::from(until))
}

/// Where the catalog's data came from, for `/api/pricing` and audits.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Source {
    pub name: Cow<'static, str>,
    pub url: Cow<'static, str>,
    pub revision: Cow<'static, str>,
    pub sha256: Cow<'static, str>,
    pub license: Cow<'static, str>,
}

/// Unix milliseconds of an RFC 3339 instant.
pub(crate) fn instant_ms(text: &str) -> Result<i64, String> {
    OffsetDateTime::parse(text, &Rfc3339)
        .map(|at| at.unix_timestamp() * 1_000)
        .map_err(|error| format!("{text:?} is not a date: {error}"))
}

/// A day of the price file, `2026-12-22`, as days since 1970-01-01.
fn day<'de, D: Deserializer<'de>>(value: D) -> Result<Option<i32>, D::Error> {
    let text = String::deserialize(value)?;
    let at_ms = instant_ms(&format!("{text}T00:00:00Z")).map_err(D::Error::custom)?;
    i32::try_from(at_ms.div_euclid(crate::DAY_MS))
        .map(Some)
        .map_err(D::Error::custom)
}
