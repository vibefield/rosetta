//! The price book in use: the table built into this binary until a newer price
//! file takes its place (docs/ARCHITECTURE.md §4.1.3). A file comes from outside
//! the binary, so it is checked before any price of it is used, and a refused
//! one leaves the book in use as it was.
//!
//! @atlas layer kernels · domain usage

use std::borrow::Cow::{self, Borrowed};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{OnceLock, PoisonError, RwLock};

use rosetta_core::ServiceTier;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::catalog::instant_ms;
use crate::{
    CALCULATOR_REVISION, Constraint, DAY_MS, Model, PicoUsd, RouteRule, Source, TierRule,
    generated, select_period,
};

/// The price file's layout, as `tools/pricing/book.py` writes it.
const FORMAT: u32 = 1;

/// One dollar. No token, search or request costs as much.
const DOLLAR: PicoUsd = 1_000_000_000_000;

/// A dated set of prices.
#[derive(Debug, Deserialize)]
pub struct Book {
    format: u32,
    /// When it last changed, as an RFC 3339 instant.
    pub date: Cow<'static, str>,
    /// SHA-256 of the file's text with this value left empty.
    pub hash: Cow<'static, str>,
    pub sources: Cow<'static, [Source]>,
    pub models: Cow<'static, [Model]>,
    #[serde(rename = "tiers")]
    pub tier_rules: Cow<'static, [TierRule]>,
    #[serde(rename = "routes")]
    pub route_rules: Cow<'static, [RouteRule]>,
    #[serde(skip)]
    names: OnceLock<BTreeMap<&'static str, &'static Model>>,
    #[serde(skip)]
    version: OnceLock<String>,
}

static BUILT_IN: Book = Book {
    format: FORMAT,
    date: Borrowed(generated::DATE),
    hash: Borrowed(generated::HASH),
    sources: Borrowed(generated::SOURCES),
    models: Borrowed(generated::MODELS),
    tier_rules: Borrowed(generated::TIER_RULES),
    route_rules: Borrowed(generated::ROUTE_RULES),
    names: OnceLock::new(),
    version: OnceLock::new(),
};

/// The price files this process has taken, the one in use last.
static TAKEN: RwLock<Vec<&'static Book>> = RwLock::new(Vec::new());

/// The book prices come from now.
pub fn current() -> &'static Book {
    let taken = TAKEN.read().unwrap_or_else(PoisonError::into_inner);
    taken.last().copied().unwrap_or(&BUILT_IN)
}

/// The book of that [`Book::version`], if this process has used it: stored rows
/// keep the prices of an earlier one until they are priced again.
pub fn used(version: &str) -> Option<&'static Book> {
    let taken = TAKEN.read().unwrap_or_else(PoisonError::into_inner);
    let mut books = taken.iter().copied().chain([&BUILT_IN]);
    books.find(|book| book.version() == version)
}

/// Puts a price file in use and returns it, or says why the book in use stays.
/// An accepted book is kept for the life of the process: prices change a few
/// times a month, and every quote points into its book.
pub fn adopt(text: &str, now_ms: i64) -> Result<&'static Book, String> {
    let book = Book::parse(text)?;
    let mut taken = TAKEN.write().unwrap_or_else(PoisonError::into_inner);
    let in_use = taken.last().copied().unwrap_or(&BUILT_IN);
    if !book.replaces(in_use, now_ms)? {
        return Ok(in_use);
    }
    let book: &'static Book = Box::leak(Box::new(book));
    taken.push(book);
    Ok(book)
}

impl Book {
    /// Everything a stored cost depends on: the prices and the calculator. The
    /// projection stamps the version its rollup costs were computed with and
    /// re-prices when this changes.
    pub fn version(&self) -> &str {
        self.version.get_or_init(|| {
            let hash = &self.hash[..12];
            format!("prices@{}+{hash}+calc{CALCULATOR_REVISION}", self.date)
        })
    }

    pub fn is_built_in(&self) -> bool {
        self.hash == generated::HASH
    }

    pub(crate) fn lookup(&'static self, name: &str) -> Option<&'static Model> {
        let names = self.names.get_or_init(|| self.by_name());
        names.get(name).copied()
    }

    fn by_name(&self) -> BTreeMap<&str, &Model> {
        self.models
            .iter()
            .flat_map(|model| model.names.iter().map(move |name| (&**name, model)))
            .collect()
    }

    /// Reads a price file and checks what it says by itself.
    pub fn parse(text: &str) -> Result<Self, String> {
        let book: Self =
            serde_json::from_str(text).map_err(|error| format!("it does not parse: {error}"))?;
        if book.format != FORMAT {
            return Err(format!("its format is {}, not {FORMAT}", book.format));
        }
        let unsigned = text.replacen(&format!("\"hash\": \"{}\"", book.hash), "\"hash\": \"\"", 1);
        if format!("{:x}", Sha256::digest(unsigned)) != book.hash {
            return Err("its hash is not that of its text".into());
        }
        for model in book.models.iter() {
            for price in model.periods.iter().flat_map(|period| period.prices.all()) {
                if price <= 0 || price >= DOLLAR {
                    return Err(format!("{} has a price of {price} pico-USD", model.id));
                }
            }
        }
        let tiers = book
            .tier_rules
            .iter()
            .map(|r| (&r.provider, r.numerator, r.denominator));
        let routes = book
            .route_rules
            .iter()
            .map(|r| (&r.route, r.numerator, r.denominator));
        for (name, numerator, denominator) in tiers.chain(routes) {
            if numerator == 0 || denominator == 0 {
                return Err(format!(
                    "{name} has a multiplier of {numerator}/{denominator}"
                ));
            }
        }
        Ok(book)
    }

    /// Whether this book takes the place of `held`: not when it is the same
    /// one, and an error unless it is newer, knows every name `held` knows, and
    /// nothing `held` has a price for has lost it or moved tenfold, at any time
    /// either book names.
    pub fn replaces(&self, held: &Book, now_ms: i64) -> Result<bool, String> {
        if self.hash == held.hash {
            return Ok(false);
        }
        let date = instant_ms(&self.date)?;
        if date <= instant_ms(&held.date)? {
            return Err(format!(
                "it is from {}, the one in use from {}",
                self.date, held.date
            ));
        }
        // A date far ahead would make every later book the older one.
        if date > now_ms + DAY_MS {
            return Err(format!("it is from {}, which is still to come", self.date));
        }
        let names = self.by_name();
        for (name, before) in held.by_name() {
            let Some(after) = names.get(name).copied() else {
                return Err(format!("it has lost {name}"));
            };
            let prompts = prompts([before, after]);
            for at_ms in turning_points([(held, before), (self, after)]) {
                let new = self.charges(after, at_ms, &prompts);
                for (what, old) in held.charges(before, at_ms, &prompts) {
                    let Some(&new) = new.get(&what) else {
                        return Err(format!("{name} has lost its price for {what:?}"));
                    };
                    if new >= old * 10 || new * 10 <= old {
                        return Err(format!(
                            "{name} goes from {old} to {new} pico-USD for {what:?}"
                        ));
                    }
                }
            }
        }
        Ok(true)
    }

    /// All this book charges for a model at one moment: each price it states,
    /// token rates for a prompt of each size, and the multiplier of each
    /// service tier and route in millionths.
    fn charges(
        &self,
        model: &Model,
        at_ms: i64,
        prompts: &BTreeSet<i64>,
    ) -> BTreeMap<(&str, i64), i128> {
        let mut charges = BTreeMap::new();
        let Ok((_, period)) = select_period(model, Some(at_ms)) else {
            return charges;
        };
        for (unit, rate) in period.prices.rates() {
            for prompt in prompts {
                charges.insert((unit, *prompt), i128::from(rate.at(*prompt)));
            }
        }
        for (unit, fee) in period.prices.fees() {
            charges.insert((unit, 0), i128::from(fee));
        }
        let day = Some(at_ms.div_euclid(DAY_MS));
        let mut multiplier = |name, numerator: u16, denominator: u16| {
            let millionths = i128::from(numerator) * 1_000_000 / i128::from(denominator);
            charges.insert((name, 0), millionths);
        };
        for tier in [
            ServiceTier::Priority,
            ServiceTier::Flex,
            ServiceTier::Batch,
            ServiceTier::Fast,
        ] {
            if let Ok(Some(rule)) = self.tier_rule(model, tier, day) {
                multiplier(tier.as_str(), rule.numerator, rule.denominator);
            }
        }
        for route in self.route_rules.iter().map(|rule| &*rule.route) {
            if let Ok(Some(rule)) = self.route_rule(model, route, day) {
                multiplier(route, rule.numerator, rule.denominator);
            }
        }
        charges
    }
}

/// A prompt on each side of every long-context step of the two models.
fn prompts(models: [&Model; 2]) -> BTreeSet<i64> {
    let steps = models
        .into_iter()
        .flat_map(|model| model.periods.iter())
        .flat_map(|period| period.prices.rates())
        .flat_map(|(_, rate)| rate.tiers.iter().map(|step| step.start + 1));
    BTreeSet::from([0]).into_iter().chain(steps).collect()
}

/// Every moment from which one of two books may charge its model differently.
fn turning_points(books: [(&Book, &Model); 2]) -> Vec<i64> {
    let mut days = BTreeSet::from([0]);
    let mut seconds = BTreeSet::from([0]);
    for (book, model) in books {
        for period in model.periods.iter() {
            match period.constraint {
                Constraint::Always => {}
                Constraint::FromDay(day) => days.extend([day]),
                Constraint::TimeOfDay { start_s, end_s } => seconds.extend([start_s, end_s]),
            }
        }
        for rule in book.tier_rules.iter() {
            if rule.provider == model.provider {
                days.extend([rule.from_day, rule.until_day].into_iter().flatten());
            }
        }
        for rule in book.route_rules.iter() {
            if rule.provider == model.provider {
                days.extend([rule.from_day, rule.until_day].into_iter().flatten());
            }
        }
    }
    days.iter()
        .flat_map(|day| {
            let midnight = i64::from(*day) * DAY_MS;
            seconds
                .iter()
                .map(move |second| midnight + i64::from(*second) * 1_000)
        })
        .collect()
}

#[cfg(test)]
mod tests;
