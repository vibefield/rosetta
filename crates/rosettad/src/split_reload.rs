//! Reload during a real split in a separate daemon process. The production
//! preflight rejects special files, so never put a FIFO into the measured
//! ledger. Only this test executable contains the copy barrier.
use std::fs::File;
use std::path::{Path, PathBuf};

use serde_json::json;

#[allow(dead_code)]
#[path = "../tests/support/stores.rs"]
mod harness;
use harness::{BASIC_SESSION, CEILING, Home, TOOL_SESSION, succeeded};

#[path = "../tests/support/split_setup.rs"]
mod split_setup;
use split_setup::{legacy_index, sessions_of_root, split_end, write_stores};

/// Invoked in a child of this test executable with the isolated Home args.
#[test]
fn child() {
    let Ok(args) = std::env::var("ROSETTA_TEST_SPLIT_ARGS") else {
        return;
    };
    let args: Vec<String> = serde_json::from_str(&args).unwrap();
    crate::serve::cmd_serve(&args).unwrap();
}

fn hold_copy(home: &Home) -> File {
    let gate = File::create(home.db.with_extension("test-gate")).unwrap();
    gate.lock().unwrap();
    gate
}

pub(super) fn wait_for_reload(db: &Path) {
    if let Ok(gate) = File::open(db.with_extension("test-gate")) {
        gate.lock().unwrap();
    }
}

/// A reload while the split runs is accepted: it answers the split's
/// progress, and a session it names in a store still splitting reads
/// pending. Hold the copy until the reload has answered.
#[test]
fn a_reload_during_the_split_is_accepted_and_answers_the_split() {
    let home = Home::new();
    let (one, two) = legacy_index(&home);
    let unassigned = sessions_of_root(&home.db, &two);
    let three = write_stores(&home, &one);
    let held = hold_copy(&home);
    let mut daemon = home.spawn(&[]);
    let deadline = std::time::Instant::now() + CEILING;
    let copier = loop {
        if let Some(line) = daemon
            .stdout()
            .into_iter()
            .find(|line| line.starts_with("split: copying the old ledger"))
        {
            break line;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no store began the copy: {:?}",
            daemon.stdout()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    // The session is named in a store that waits for the copy, not in the
    // one making it.
    let (named, sources, native) = if copier.contains("\"beta\"") {
        (
            "gamma",
            json!([{ "kind": "claude-code", "root": three, "include": { "sessions": [BASIC_SESSION] } }]),
            BASIC_SESSION,
        )
    } else {
        (
            "beta",
            json!([{ "kind": "claude-code", "root": one, "include": { "sessions": [TOOL_SESSION] } }]),
            TOOL_SESSION,
        )
    };
    let mut stores = json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code" }] },
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": one }] },
        { "name": "gamma", "sources": [{ "kind": "claude-code", "root": three }] },
    ]);
    for store in stores.as_array_mut().unwrap() {
        if store["name"] == named {
            store["sources"] = sources.clone();
        }
    }
    home.write_record(stores);
    let (status, answer) = daemon.post("/api/enrollment/reload?wait_ms=500", &json!({}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["split"]["state"], "running", "{answer}");
    assert_eq!(answer["split"]["stores_total"], 3, "{answer}");
    let selected: Vec<_> = answer["selected"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["store"] == named && row["native_session_id"] == native)
        .collect();
    assert_eq!(selected.len(), 1, "{answer}");
    assert_eq!(selected[0]["state"], "pending", "{answer}");
    let (status, body) = daemon.post("/api/stores/_legacy/delete", &json!({}));
    assert_eq!(status, 409, "{body}");

    drop(held);
    let stores = daemon.wait_for("/api/stores", "the split done", |stores| {
        stores["split"]["state"] == "done"
            && stores["stores"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["state"] == "live")
    });
    assert_eq!(
        stores["split"]["unassigned_sessions"], unassigned,
        "{stores}"
    );
    let held_by_named = daemon.get(&format!("/api/stores/{named}/sessions"));
    assert!(
        held_by_named["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["native_session_id"] == native),
        "{held_by_named}"
    );
}

/// A reload that leaves a store the split is building out of the record
/// (retired), or names it in `delete`, while the copy runs: the split waits
/// for it no more and ends in that start, counted over the stores still in
/// it. Without that the split stayed `running` for the daemon's life:
/// `_legacy` served, its delete refused, every clear of a host refused.
fn a_reload_that_drops_a_store_the_split_builds(delete: bool) {
    let home = Home::new();
    let (one, two) = legacy_index(&home);
    let unassigned = sessions_of_root(&home.db, &two);
    let of_one = sessions_of_root(&home.db, &one);
    let three = write_stores(&home, &one);
    let held = hold_copy(&home);

    let mut daemon = home.spawn(&[]);
    let deadline = std::time::Instant::now() + CEILING;
    let copier = loop {
        if let Some(line) = daemon
            .stdout()
            .into_iter()
            .find(|line| line.starts_with("split: copying the old ledger"))
        {
            break line;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no store began the copy: {:?}",
            daemon.stdout()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    // A store that waits for the copy, never the one making it (its stop
    // would wait on the held copy).
    let dropped = if copier.contains("\"gamma\"") {
        "beta"
    } else {
        "gamma"
    };
    let stores: Vec<_> = [
        json!({ "name": "alpha", "sources": [{ "kind": "claude-code" }] }),
        json!({ "name": "beta", "sources": [{ "kind": "claude-code", "root": one }] }),
        json!({ "name": "gamma", "sources": [{ "kind": "claude-code", "root": three }] }),
    ]
    .into_iter()
    .filter(|store| store["name"] != dropped)
    .collect();
    let mut record = json!({ "format": 2, "stores": stores });
    if delete {
        record["delete"] = json!([dropped]);
    }
    home.write_record_text(&record.to_string());
    let (status, answer) = daemon.post("/api/enrollment/reload?wait_ms=500", &json!({}));
    assert_eq!(status, 200, "{answer}");
    let change = answer["stores"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == dropped)
        .map(|row| row["change"].clone());
    assert_eq!(
        change,
        Some(json!(if delete { "deleted" } else { "retired" })),
        "{answer}"
    );
    assert_eq!(answer["split"]["state"], "running", "{answer}");
    assert_eq!(answer["split"]["stores_total"], 2, "{answer}");

    drop(held);
    let stores = daemon.wait_for("/api/stores", "the split done", |stores| {
        stores["split"]["state"] == "done"
    });
    // What the dropped store was to hold is held by no store: counted.
    let expected = if dropped == "beta" {
        unassigned + of_one
    } else {
        unassigned
    };
    assert_eq!(stores["split"]["unassigned_sessions"], expected, "{stores}");
    assert_eq!(
        (
            &stores["split"]["stores_done"],
            &stores["split"]["stores_total"]
        ),
        (&json!(2), &json!(2)),
        "{stores}"
    );
    assert_eq!(stores["legacy"]["state"], "kept", "{stores}");
    let (status, body) = daemon.post("/api/stores/_legacy/delete", &json!({}));
    assert_eq!(status, 200, "{body}");
    drop(daemon);
    let end = split_end(&home);
    let kept: Vec<&str> = ["alpha", "beta", "gamma"]
        .into_iter()
        .filter(|name| *name != dropped)
        .collect();
    assert_eq!(end["stores"], json!(kept), "{end}");
}

#[test]
fn a_reload_that_retires_a_store_the_split_builds_lets_the_split_end() {
    a_reload_that_drops_a_store_the_split_builds(false);
}

#[test]
fn a_reload_that_deletes_a_store_the_split_builds_lets_the_split_end() {
    a_reload_that_drops_a_store_the_split_builds(true);
}
