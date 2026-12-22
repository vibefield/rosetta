use serde_json::{Value, json};

use super::*;
use price_file::{BUILT_IN as FILE, model, price_file};

#[path = "../../tests/price_file/mod.rs"]
mod price_file;

/// Years after any built-in table.
const NOW_MS: i64 = 4_070_908_800_000;

fn file(change: impl FnOnce(&mut Value)) -> String {
    price_file(1, change)
}

fn offer(text: &str) -> Result<bool, String> {
    Book::parse(text)?.replaces(&BUILT_IN, NOW_MS)
}

#[test]
fn the_built_in_table_and_its_file_are_one_book() {
    let file = Book::parse(FILE).unwrap();
    assert_eq!(file.date, BUILT_IN.date);
    assert_eq!(file.hash, BUILT_IN.hash);
    assert_eq!(file.sources, BUILT_IN.sources);
    assert_eq!(file.models, BUILT_IN.models);
    assert_eq!(file.tier_rules, BUILT_IN.tier_rules);
    assert_eq!(file.route_rules, BUILT_IN.route_rules);
    assert_eq!(file.version(), BUILT_IN.version());
    assert_eq!(offer(FILE), Ok(false));
}

#[test]
fn a_newer_book_is_taken_with_what_prices_really_do() {
    let taken = |change: fn(&mut Value)| assert_eq!(offer(&file(change)), Ok(true));
    taken(|_| {});
    // The largest cut a vendor has made: GPT-5.6 Luna, to a fifth, from a day on.
    taken(|book| {
        let periods = model(book, "gpt-5.5")["periods"].as_array_mut().unwrap();
        let mut cut = periods[0].clone();
        cut["from"] = "2098-12-31".into();
        cut["input"] = json!({"base": 1_000_000, "above": [[272_000, 2_000_000]]});
        periods.push(cut);
    });
    taken(|book| {
        let new = json!({"provider": "openai", "id": "gpt-9", "name": "GPT-9", "names": ["gpt-9"],
            "periods": [{"input": 5_000_000, "output": 30_000_000}]});
        book["models"].as_array_mut().unwrap().push(new);
    });
    // Cache reads were charged as input until their own price, a tenth of it, became known.
    taken(|book| {
        let period = &mut model(book, "claude-2")["periods"][0];
        period["cache_read"] = 800_000.into();
    });
}

#[test]
fn a_refused_book_says_why() {
    let refused = |text: &str, why: &str| {
        let reason = offer(text).unwrap_err();
        assert!(reason.contains(why), "{reason:?} should say {why:?}");
    };
    refused(&FILE[..FILE.len() / 2], "does not parse");
    refused(&file(|book| book["format"] = 2.into()), "its format is 2");
    refused(
        &file(|_| {}).replacen("8000000", "8000001", 1),
        "its hash is not",
    );
    refused(
        &file(|book| book["date"] = "2026-01-01T00:00:00Z".into()),
        "it is from 2026-01-01T00:00:00Z, the one in use from",
    );
    refused(
        &file(|book| book["date"] = "2099-01-02T00:00:01Z".into()),
        "still to come",
    );
    refused(&file(|book| book["date"] = "soon".into()), "is not a date");
    refused(
        &file(|book| model(book, "claude-opus-5")["names"] = json!(["claude-opus-5"])),
        "it has lost claude-5-opus",
    );

    let price = |id: &'static str, unit: &'static str, price: Value| {
        file(move |book| {
            for period in model(book, id)["periods"].as_array_mut().unwrap() {
                period[unit] = price.clone();
            }
        })
    };
    refused(
        &price("claude-opus-5", "output", 0.into()),
        "a price of 0 pico-USD",
    );
    refused(
        &price("claude-opus-5", "output", 25_000_000_000_000_i64.into()),
        "a price of 25000000000000 pico-USD",
    );
    refused(
        &price("claude-opus-5", "output", 250_000_000.into()),
        "goes from 25000000 to 250000000 pico-USD for (\"output\", 0)",
    );
    refused(
        &price("claude-opus-5", "output", 2_500_000.into()),
        "goes from 25000000 to 2500000 pico-USD for (\"output\", 0)",
    );
    refused(
        &price("claude-opus-5", "cache_read", Value::Null),
        "has lost its price for (\"cache_read\", 0)",
    );
    // Only above a long-context step, and only since one of the days.
    refused(
        &file(|book| {
            let luna = model(book, "gpt-5.6-luna")["periods"]
                .as_array_mut()
                .unwrap();
            luna.last_mut().unwrap()["output"]["above"][0][1] = 90_000_000.into();
        }),
        "pico-USD for (\"output\", 27",
    );
    refused(
        &file(|book| book["tiers"][0]["denominator"] = 0.into()),
        "a multiplier of",
    );
    refused(
        &file(|book| {
            let tiers = book["tiers"].as_array_mut().unwrap();
            tiers.retain(|rule| rule["model"] != "gpt-5.6-luna");
        }),
        "has lost its price for (\"fast\", 0)",
    );
}
