//! The price book of a running daemon (docs/ARCHITECTURE.md §4.1.3), with the
//! real binary: a newer price file prices what is stored as well as what comes,
//! a refused one changes nothing, and a restart begins with the last one taken.

mod support;

use price_file::{model, price_file};
use serde_json::{Value, json};
use support::stores::{Daemon, Home, exchange, meta_frames_until};

#[path = "../../pricing/tests/price_file/mod.rs"]
mod price_file;

/// The fixture's one reply, 128 tokens in and 32 out of Claude Opus 5, at $5
/// and $25 per million tokens, in millionths of a dollar.
const COST: i64 = 128 * 5 + 32 * 25;

/// The built-in book with Claude Opus 5 at `times` its price.
fn opus_times(hours_newer: u8, times: i64) -> String {
    price_file(hours_newer, |book| {
        let period = &mut model(book, "claude-opus-5")["periods"][0];
        period["input"] = (5_000_000 * times).into();
        period["output"] = (25_000_000 * times).into();
    })
}

/// The pricing report once the stored rows are priced by the book in use.
fn priced(daemon: &Daemon) -> Value {
    daemon.wait_for("/api/stores", "live", |stores| {
        let store = &stores["stores"][0];
        store["state"] == "live" && store["canonical_ready"] == true
    });
    daemon.wait_for("/api/pricing", "the rows are priced again", |pricing| {
        pricing["projection_version"] == pricing["catalog_version"]
    })
}

/// Has the daemon take a price file, and returns the book in use once `/ws/meta`
/// has said that what any session cost may be another figure.
fn take(daemon: &Daemon, file: String) -> Value {
    let origin = daemon.origin.clone();
    let post = move || {
        let (status, book) = exchange(&origin, "POST", "/api/pricing", Some(&file));
        assert_eq!(status, 200, "{book}");
    };
    meta_frames_until(&daemon.origin, post, |seen| {
        seen.iter().any(|frame| {
            frame["mutation"]["type"] == "usage_moved"
                && frame["mutation"]["root_session_id"].is_null()
        })
    });
    daemon.get("/api/pricing")["book"].clone()
}

/// What a reader of that frame asks next, and the prices the answer names.
fn spent(daemon: &Daemon) -> (i64, Value) {
    let spend = daemon.get("/api/spend?since_ms=0");
    let sessions = spend["sessions"].as_array().unwrap().iter();
    let cost = sessions.map(|session| session["total"]["cost_micro_usd"].as_i64().unwrap());
    (cost.sum(), spend["prices"].clone())
}

/// A book as `/api/spend` names it.
fn named(book: &Value) -> Value {
    json!({ "name": book["version"], "date": book["date"].as_str().unwrap()[..10] })
}

fn stored_cost(daemon: &Daemon) -> i64 {
    let projects = daemon.get("/api/projects");
    let id = projects["projects"][0]["id"].as_str().unwrap();
    let days = daemon.get(&format!("/api/projects/{id}/heatmap"));
    let days = days["days"].as_array().unwrap().iter();
    days.filter_map(|day| day["cost_micro_usd"].as_i64()).sum()
}

#[test]
fn a_newer_price_file_prices_the_stored_rows_and_outlives_a_restart() {
    let home = Home::new();
    home.write_record(json!([{ "name": "alpha", "sources": [{ "kind": "claude-code" }] }]));
    let kept = home.db.with_file_name("prices.json");
    let daemon = home.spawn(&[]);
    let built_in = priced(&daemon)["book"].clone();
    assert_eq!(built_in["built_in"], true, "{built_in}");
    assert_eq!(stored_cost(&daemon), COST);
    assert_eq!(spent(&daemon), (COST, named(&built_in)));

    let twice = opus_times(1, 2);
    let book = take(&daemon, twice.clone());
    assert_eq!(book["built_in"], false);
    assert_ne!(book["date"], built_in["date"]);
    assert_eq!(stored_cost(&daemon), 2 * COST);
    assert_eq!(spent(&daemon), (2 * COST, named(&book)));
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), twice);

    // Ten times the price in use.
    let (status, refused) = daemon.post_text("/api/pricing", &opus_times(2, 20));
    assert_eq!(status, 400, "{refused}");
    let why = refused["error"]["message"].as_str().unwrap();
    assert!(why.contains("goes from 10000000 to 100000000"), "{why}");
    assert_eq!(priced(&daemon)["book"], book);
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), twice);
    assert!(daemon.interrupt().success());

    let daemon = home.spawn(&[]);
    assert_eq!(priced(&daemon)["book"], book);
    assert_eq!(stored_cost(&daemon), 2 * COST);
    assert!(daemon.interrupt().success());

    // A damaged file is said and left alone; the daemon's own prices hold.
    std::fs::write(&kept, &twice[..twice.len() / 2]).unwrap();
    let daemon = home.spawn(&[]);
    assert_eq!(priced(&daemon)["book"], built_in);
    assert_eq!(stored_cost(&daemon), COST);
    let said = daemon.stderr();
    assert!(
        said.contains("prices.json is not used: it does not parse"),
        "{said}"
    );
}

/// What an earlier start left half read is finished by the disk engine, whose
/// live loop is its own.
#[test]
fn a_store_whose_load_was_interrupted_is_priced_again_too() {
    let home = Home::new();
    home.write_record(json!([{ "name": "alpha", "sources": [{ "kind": "claude-code" }] }]));
    let half = home.spawn(&["--stop-after-meta"]);
    half.wait_for("/api/sessions", "the session is known", |listed| {
        !listed["sessions"].as_array().unwrap().is_empty()
    });
    assert!(half.interrupt().success());

    let mut daemon = home.spawn(&[]);
    priced(&daemon);
    assert_eq!(stored_cost(&daemon), COST);
    let said = daemon.stdout();
    let on_disk = |line: &String| line.starts_with("milestone: cold-drained");
    assert!(said.iter().any(on_disk), "{said:?}");

    let book = take(&daemon, opus_times(1, 2));
    assert_eq!(stored_cost(&daemon), 2 * COST);
    assert_eq!(spent(&daemon), (2 * COST, named(&book)));
    assert!(daemon.interrupt().success());
}
