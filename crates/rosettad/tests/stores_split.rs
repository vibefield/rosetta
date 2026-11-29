//! Today's index becomes stores: a single-store index (format 1) at the
//! first start of a record of stores is split into the stores from its own
//! ledger. The real binary over ground-truth fixture trees; the store
//! folders, the remnant and the HTTP surface are the witness.

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::json;
use support::stores::{
    BASIC_SESSION, Home, TOOL_SESSION, copy_tree, fixture, projection_native_sessions, succeeded,
    transcript,
};

/// Every file under `dir` with its bytes, by relative path.
fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
        {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, root, out);
            } else {
                let name = path.strip_prefix(root).unwrap().display().to_string();
                out.insert(name, std::fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// A home whose index is today's single store over its own Claude Code root
/// (`basic-chat`) and two more roots: `one` (`tool-use`) and `two`
/// (`resume`). Answers the two roots.
fn legacy_index(home: &Home) -> (PathBuf, PathBuf) {
    let one = home.root("one", &["tool-use"]);
    let two = home.root("two", &["resume"]);
    home.write_record_text(
        &json!({
            "format": 1,
            "enabled_kinds": ["claude-code"],
            "runtimes": [
                { "kind": "claude-code", "data_root": one },
                { "kind": "claude-code", "data_root": two },
            ],
        })
        .to_string(),
    );
    succeeded(&home.serve_once(&[]));
    assert!(home.db.is_file());
    (one, two)
}

/// The record of stores the split runs: `alpha` takes the home's own root,
/// `beta` root `one`, `gamma` a root the old index never read. Root `two`
/// is taken by no store.
fn write_stores(home: &Home, one: &Path) -> PathBuf {
    let three = home.root("three", &["basic-chat"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code" }] },
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": one }] },
        { "name": "gamma", "sources": [{ "kind": "claude-code", "root": three }] },
    ]));
    three
}

/// The top-level sessions of the old index read from root `two`.
fn sessions_of_root(db: &Path, root: &Path) -> i64 {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM session s JOIN agent_runtime r ON r.id = s.runtime_id
         WHERE s.id = s.root_session_id AND r.data_root = ?1",
        [root.to_str().unwrap()],
        |row| row.get(0),
    )
    .unwrap()
}

/// The split of an index of three roots into three stores: each session in
/// exactly one store, or counted unassigned and left in the remnant; a
/// session whose agent file was gone before the split is still readable in
/// its store; the old projection answers until the stores are built and is
/// then kept as `_legacy` until it is deleted by name; the start after the
/// split reads no source again.
#[test]
fn an_index_of_three_roots_becomes_three_stores_from_its_ledger() {
    let home = Home::new();
    let (one, two) = legacy_index(&home);
    let unassigned = sessions_of_root(&home.db, &two);
    assert!(unassigned > 0);
    write_stores(&home, &one);
    // The agent no longer has the tool-use transcript: only the ledger does.
    let gone = transcript(&one, TOOL_SESSION);
    std::fs::rename(&gone, home.path().join("moved-away.jsonl")).unwrap();

    let mut daemon = home.spawn(&[]);
    let mut seen = Vec::new();
    let stores = daemon.wait_for("/api/stores", "the split done", |stores| {
        seen.push(stores.clone());
        stores["split"]["state"] == "done"
            && stores["stores"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["state"] == "live")
    });
    for sample in &seen {
        for row in sample["stores"].as_array().unwrap() {
            assert_ne!(row["state"], "failed", "{sample}");
        }
        if sample["split"]["state"] == "running" {
            assert_eq!(sample["legacy"]["state"], "serving", "{sample}");
        }
    }
    assert_eq!(stores["split"]["stores_done"], 3, "{stores}");
    assert_eq!(stores["split"]["stores_total"], 3, "{stores}");
    assert_eq!(
        stores["split"]["unassigned_sessions"], unassigned,
        "{stores}"
    );
    assert_eq!(stores["legacy"]["state"], "kept", "{stores}");
    assert!(stores["legacy"]["bytes"].as_u64().unwrap() > 0, "{stores}");
    assert!(
        daemon
            .stdout()
            .iter()
            .any(|line| line.starts_with("milestone: split-done stores=3"))
    );

    // What no store took left every list with the remnant; the gone
    // transcript's session is read from beta.
    let listed = daemon.get("/api/sessions");
    let mut natives: Vec<&str> = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["native_session_id"].as_str().unwrap())
        .collect();
    natives.sort_unstable();
    assert_eq!(
        natives,
        [TOOL_SESSION, BASIC_SESSION, BASIC_SESSION],
        "{listed}"
    );

    // The remnant is deleted by name, and is then listed nowhere.
    let (status, body) = daemon.post("/api/stores/_legacy/delete", &json!({}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["deleted"], "_legacy");
    assert_eq!(daemon.get("/api/stores")["legacy"], serde_json::Value::Null);
    drop(daemon);

    let store_db = |name: &str| home.store(name).join("store.db");
    assert_eq!(
        projection_native_sessions(&store_db("alpha")),
        [BASIC_SESSION]
    );
    assert_eq!(
        projection_native_sessions(&store_db("beta")),
        [TOOL_SESSION]
    );
    assert_eq!(
        projection_native_sessions(&store_db("gamma")),
        [BASIC_SESSION]
    );
    assert!(!home.db.exists());
    assert!(!home.stores_root().join(".legacy").exists());
    let end: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.stores_root().join("split.json")).unwrap())
            .unwrap();
    assert_eq!(end["unassigned_sessions"], unassigned);

    // The start after the split reads no source again in a store built from
    // the old ledger. (gamma was built from its files, as a new store is.)
    let ledgers: Vec<_> = ["alpha", "beta"]
        .iter()
        .map(|name| files(&home.store(name).join("store.ledger")))
        .collect();
    let output = home.serve_once(&[]);
    succeeded(&output);
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("split:"),
        "the split ran again"
    );
    for (name, before) in ["alpha", "beta"].iter().zip(&ledgers) {
        let after = files(&home.store(name).join("store.ledger"));
        assert!(
            &after == before,
            "{name}: the start after the split wrote to its ledger: before {:?}, after {:?}",
            before.keys().collect::<Vec<_>>(),
            after.keys().collect::<Vec<_>>()
        );
    }
}

/// A split stopped part way is redone at the next start: a store folder it
/// began is built again whole, and the old set, only ever read, is moved
/// aside byte for byte as it was.
#[test]
fn a_split_left_half_done_is_redone_and_the_old_set_is_kept_as_it_was() {
    let home = Home::new();
    let (one, _two) = legacy_index(&home);
    let ledger = home.db.with_extension("ledger");
    let before = files(&ledger);
    let projection = std::fs::read(&home.db).unwrap();
    write_stores(&home, &one);
    // What a split stopped while it copied leaves: beta's folder begun, with
    // a ledger that holds part of it.
    let beta = home.store("beta");
    copy_tree(&fixture("basic-chat"), &beta.join("store.ledger"));
    std::fs::write(beta.join("split-started"), b"").unwrap();

    succeeded(&home.serve_once(&[]));
    assert_eq!(
        projection_native_sessions(&beta.join("store.db")),
        [TOOL_SESSION]
    );
    assert!(!beta.join("store.ledger").join("projects").exists());
    assert!(beta.join("split-done").is_file());
    let legacy = home.stores_root().join(".legacy");
    assert!(
        files(&legacy.join("rosetta.ledger")) == before,
        "the old ledger changed"
    );
    assert!(
        std::fs::read(legacy.join("rosetta.db")).unwrap() == projection,
        "the old projection changed"
    );
    assert!(home.stores_root().join("split.json").is_file());
}

/// `rosettad ledger verify --json` over a ledger root: each runtime's raw
/// record count and source-set digest, by its directory name.
fn ledger_runtimes(ledger: &Path) -> BTreeMap<String, (u64, String)> {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rosettad"))
        .args(["ledger", "verify", "--json", "--ledger"])
        .arg(ledger)
        .output()
        .unwrap();
    let stdout = succeeded(&output);
    let report: serde_json::Value = stdout
        .lines()
        .find_map(|line| serde_json::from_str(line).ok())
        .unwrap();
    report["runtimes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|runtime| {
            (
                runtime["runtime"].as_str().unwrap().to_string(),
                (
                    runtime["rawRecords"].as_u64().unwrap(),
                    runtime["sourceSetDigest"].as_str().unwrap().to_string(),
                ),
            )
        })
        .collect()
}

/// The start that splits reads no source again in a store built from the
/// old ledger: right after its rebuild, the store's warm start finds every
/// cursor at its file's tail, so each runtime's ledger holds exactly the raw
/// records the old one held for it. A further start writes nothing.
#[test]
fn the_start_that_splits_reads_no_source_again() {
    let home = Home::new();
    let (one, _two) = legacy_index(&home);
    let old = ledger_runtimes(&home.db.with_extension("ledger"));
    write_stores(&home, &one);
    succeeded(&home.serve_once(&[]));
    for name in ["alpha", "beta"] {
        let runtimes = ledger_runtimes(&home.store(name).join("store.ledger"));
        assert_eq!(runtimes.len(), 1, "{name}: {runtimes:?}");
        for (runtime, counted) in &runtimes {
            assert!(counted.0 > 0, "{name}: {runtimes:?}");
            assert_eq!(
                Some(counted),
                old.get(runtime),
                "{name}: the start that split read {runtime} again; old {old:?}"
            );
        }
    }
    let ledgers: Vec<_> = ["alpha", "beta"]
        .iter()
        .map(|name| files(&home.store(name).join("store.ledger")))
        .collect();
    succeeded(&home.serve_once(&[]));
    for (name, before) in ["alpha", "beta"].iter().zip(&ledgers) {
        assert!(
            &files(&home.store(name).join("store.ledger")) == before,
            "{name}: the start after the split wrote to its ledger"
        );
    }
}

/// A split that cannot copy (a runtime ledger of the old index it cannot
/// name) fails its stores alone and never ends: the old projection goes on
/// answering every session it holds, and its delete is refused while the
/// split runs.
#[test]
fn a_split_that_cannot_copy_keeps_the_old_index_served_and_its_delete_refused() {
    let home = Home::new();
    let (one, _two) = legacy_index(&home);
    // A runtime ledger with no stamp and no name the registry knows: the
    // split refuses to guess whose it is.
    std::fs::create_dir_all(
        home.db
            .with_extension("ledger")
            .join("claude-code~000000000000"),
    )
    .unwrap();
    write_stores(&home, &one);

    let daemon = home.spawn(&[]);
    let stores = daemon.wait_for("/api/stores", "every store of the split failed", |stores| {
        stores["stores"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["state"] == "failed")
    });
    assert_eq!(stores["split"]["state"], "running", "{stores}");
    assert_eq!(stores["legacy"]["state"], "serving", "{stores}");
    let listed = daemon.get("/api/sessions");
    let natives: Vec<&str> = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["native_session_id"].as_str().unwrap())
        .collect();
    assert!(natives.contains(&TOOL_SESSION), "{listed}");
    let (status, body) = daemon.post("/api/stores/_legacy/delete", &json!({}));
    assert_eq!(status, 409, "{body}");
    drop(daemon);
    assert!(home.db.is_file());
    assert!(!home.stores_root().join("split.json").exists());
}
