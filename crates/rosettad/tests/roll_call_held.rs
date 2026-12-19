//! The roll call's two counts for a host that is about to offer an import,
//! end to end on the real binary: how many conversations an agent's own root
//! holds, and how many of them this daemon already holds. A home the test
//! made; nothing here reads a live one.

mod support;

use serde_json::{Value, json};
use support::stores::Home;

fn claude(discoveries: &Value) -> Value {
    discoveries["discoveries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"] == "claude-code")
        .unwrap_or_else(|| panic!("{discoveries}"))
        .clone()
}

fn published(body: &Value) -> bool {
    body["discoveries"]
        .as_array()
        .is_some_and(|rows| !rows.is_empty())
}

#[test]
fn a_store_that_read_the_agents_own_root_holds_its_conversation() {
    let home = Home::new();
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code" }] },
    ]));
    let daemon = home.spawn(&[]);
    // The census is a walk made once; the held count follows the store as it
    // lists the session.
    let discoveries = daemon.wait_for("/api/discoveries", "the conversation held", |body| {
        published(body) && claude(body)["held"] == 1
    });
    let row = claude(&discoveries);
    assert_eq!(row["conversations"], 1, "{discoveries}");
    assert_eq!(row["sessions"], 1, "{discoveries}");
}

#[test]
fn a_daemon_that_never_read_the_agents_own_root_holds_none_of_it() {
    let home = Home::new();
    // The record's one store reads another root, of another session.
    let other = home.root("other", &["tool-use"]);
    home.write_record(json!([
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": other }] },
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "the store live", |stores| {
        stores["stores"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["state"] == "live" && row["canonical_ready"] == true)
    });
    let discoveries = daemon.wait_for("/api/discoveries", "the roll call", published);
    let row = claude(&discoveries);
    assert_eq!(row["conversations"], 1, "{discoveries}");
    assert_eq!(row["held"], 0, "a count, never null: {discoveries}");
    assert_eq!(daemon.session_ids().len(), 1, "the other root's session");
}
