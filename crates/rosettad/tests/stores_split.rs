//! Today's index becomes stores: a single-store index (format 1) at the
//! first start of a record of stores is split into the stores from its own
//! ledger. The real binary over ground-truth fixture trees; the store
//! folders, the remnant and the HTTP surface are the witness.

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::json;
use support::stores::{
    BASIC_SESSION, CEILING, Home, TOOL_SESSION, copy_tree, fixture, projection_native_sessions,
    succeeded, transcript,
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

/// A runtime ledger of the old index the split cannot name is passed over,
/// with a line that says so, and the stores are built from every other one:
/// one directory never holds the others back. What it holds stays in the
/// remnant, which is counted and kept.
#[test]
fn a_runtime_ledger_the_split_cannot_name_is_left_in_the_remnant_and_the_others_are_built() {
    let home = Home::new();
    let (one, two) = legacy_index(&home);
    let unassigned = sessions_of_root(&home.db, &two);
    // A runtime ledger with no stamp and no name the registry knows: the
    // split refuses to guess whose it is.
    std::fs::create_dir_all(
        home.db
            .with_extension("ledger")
            .join("claude-code~000000000000"),
    )
    .unwrap();
    write_stores(&home, &one);

    let mut daemon = home.spawn(&[]);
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
    assert_eq!(stores["legacy"]["state"], "kept", "{stores}");
    assert!(
        daemon
            .stdout()
            .iter()
            .any(|line| line.starts_with("split: ") && line.contains("claude-code~000000000000")),
        "{:?}",
        daemon.stdout()
    );
    drop(daemon);
    assert_eq!(
        projection_native_sessions(&home.store("beta").join("store.db")),
        [TOOL_SESSION]
    );
}

/// The old set put back at today's paths and `split.json` set aside: what a
/// start stopped after its last store was built (every `split-done`
/// written) and before the end leaves on disk.
fn undo_the_end(home: &Home) {
    let legacy = home.stores_root().join(".legacy");
    let parent = home.db.parent().unwrap().to_path_buf();
    for entry in std::fs::read_dir(&legacy).unwrap() {
        let entry = entry.unwrap();
        std::fs::rename(entry.path(), parent.join(entry.file_name())).unwrap();
    }
    std::fs::remove_dir(&legacy).unwrap();
    std::fs::rename(
        home.stores_root().join("split.json"),
        home.path().join("split.json.aside"),
    )
    .unwrap();
    assert!(home.db.is_file());
}

fn split_end(home: &Home) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(home.stores_root().join("split.json")).unwrap()).unwrap()
}

/// The native ids of the old index's top-level sessions read from `root`.
fn natives_of_root(db: &Path, root: &Path) -> Vec<String> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT s.native_session_id FROM session s JOIN agent_runtime r ON r.id = s.runtime_id
             WHERE s.id = s.root_session_id AND r.data_root = ?1",
        )
        .unwrap();
    statement
        .query_map([root.to_str().unwrap()], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Every store built and the end not written: the start that writes it
/// counts what no store took from the disk, as the first start would have.
/// Without that it wrote 0, and a host that clears a remnant of nothing
/// would clear the only copy of those sessions.
#[test]
fn a_split_ended_by_a_later_start_counts_what_no_store_took() {
    let home = Home::new();
    let (one, two) = legacy_index(&home);
    let unassigned = sessions_of_root(&home.db, &two);
    assert!(unassigned > 0);
    write_stores(&home, &one);
    succeeded(&home.serve_once(&[]));
    assert_eq!(split_end(&home)["unassigned_sessions"], unassigned);
    for name in ["alpha", "beta", "gamma"] {
        assert!(home.store(name).join("split-done").is_file(), "{name}");
    }
    undo_the_end(&home);

    let daemon = home.spawn(&[]);
    let stores = daemon.wait_for("/api/stores", "the split done", |stores| {
        stores["split"]["state"] == "done"
    });
    drop(daemon);
    assert_eq!(
        stores["split"]["unassigned_sessions"], unassigned,
        "{stores}"
    );
    assert_eq!(split_end(&home)["unassigned_sessions"], unassigned);
}

/// A start stopped inside the end, after the projection moved and before the
/// rest of the old set did: the next start finishes the move and records the
/// end, so nothing of the old set is left at today's paths.
#[test]
fn an_end_stopped_after_its_first_move_is_finished_by_the_next_start() {
    let home = Home::new();
    let (one, two) = legacy_index(&home);
    let unassigned = sessions_of_root(&home.db, &two);
    write_stores(&home, &one);
    succeeded(&home.serve_once(&[]));
    undo_the_end(&home);
    let legacy = home.stores_root().join(".legacy");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::rename(&home.db, legacy.join("rosetta.db")).unwrap();

    succeeded(&home.serve_once(&[]));
    let mut left: Vec<String> = std::fs::read_dir(home.db.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left, ["rosetta.db.lock", "rosetta.db.stores"], "{left:?}");
    assert!(legacy.join("rosetta.ledger").is_dir());
    assert_eq!(split_end(&home)["unassigned_sessions"], unassigned);
}

/// A split stopped with alpha built and beta begun, then a record changed
/// before the next start: a session beta was to get now goes first to
/// alpha, which is built and does not hold it, and its agent file is gone.
/// It is held by no store, so it is counted.
#[test]
fn a_changed_record_never_leaves_a_session_no_store_holds_uncounted() {
    let home = Home::new();
    let (one, two) = legacy_index(&home);
    let natives_two = natives_of_root(&home.db, &two);
    assert!(!natives_two.is_empty());
    let three = home.root("three", &["basic-chat"]);
    // Beta takes roots one and two; alpha the home's root.
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code" }] },
        { "name": "beta", "sources": [
            { "kind": "claude-code", "root": one },
            { "kind": "claude-code", "root": two },
        ] },
        { "name": "gamma", "sources": [{ "kind": "claude-code", "root": three }] },
    ]));
    succeeded(&home.serve_once(&[]));
    assert_eq!(split_end(&home)["unassigned_sessions"], 0);
    undo_the_end(&home);
    // Beta was not finished: its folder is as the copy began it.
    std::fs::rename(
        home.store("beta").join("split-done"),
        home.path().join("beta-split-done.aside"),
    )
    .unwrap();
    assert!(home.store("beta").join("split-started").is_file());
    // Root two moves to alpha, and the agent's files of root two are gone.
    home.write_record(json!([
        { "name": "alpha", "sources": [
            { "kind": "claude-code" },
            { "kind": "claude-code", "root": two },
        ] },
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": one }] },
        { "name": "gamma", "sources": [{ "kind": "claude-code", "root": three }] },
    ]));
    std::fs::rename(&two, home.path().join("two-gone")).unwrap();

    let daemon = home.spawn(&[]);
    let stores = daemon.wait_for("/api/stores", "the split done", |stores| {
        stores["split"]["state"] == "done"
            && stores["stores"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["state"] == "live")
    });
    let listed = daemon.get("/api/sessions");
    drop(daemon);
    let natives: Vec<&str> = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["native_session_id"].as_str().unwrap())
        .collect();
    let missing = natives_two
        .iter()
        .filter(|native| !natives.contains(&native.as_str()))
        .count();
    assert!(missing > 0, "{listed}");
    assert_eq!(stores["split"]["unassigned_sessions"], missing, "{stores}");
}

/// An old ledger whose projection is gone (a first projection that was
/// never published, or an interrupted recovery's left half) is split all the
/// same: each store is built from it, nothing is served as `_legacy`
/// meanwhile, and the end moves it aside and counts what no store took.
#[test]
fn an_old_ledger_without_its_projection_is_split_from_and_counted() {
    let home = Home::new();
    let (one, two) = legacy_index(&home);
    let unassigned = sessions_of_root(&home.db, &two);
    let aside = home.path().join("projection-aside");
    std::fs::create_dir_all(&aside).unwrap();
    for entry in std::fs::read_dir(home.db.parent().unwrap()).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("rosetta.db") && name != "rosetta.db.lock" {
            std::fs::rename(entry.path(), aside.join(&name)).unwrap();
        }
    }
    write_stores(&home, &one);
    // Only the ledger has the tool-use session now.
    std::fs::rename(
        transcript(&one, TOOL_SESSION),
        home.path().join("moved-away.jsonl"),
    )
    .unwrap();

    succeeded(&home.serve_once(&[]));
    assert_eq!(
        projection_native_sessions(&home.store("beta").join("store.db")),
        [TOOL_SESSION]
    );
    assert!(!home.db.with_extension("ledger").exists());
    assert!(home.stores_root().join(".legacy/rosetta.ledger").is_dir());
    assert_eq!(split_end(&home)["unassigned_sessions"], unassigned);
}

/// `<db>.restart.json`: the marker of a recovery of an incomplete first
/// projection that a start interrupted. It is finished before the split
/// decides anything: the set it names is retired whole, and the split is
/// decided on what is left (here nothing, so no split runs).
#[test]
fn an_interrupted_recovery_of_the_old_index_is_finished_before_the_split() {
    let home = Home::new();
    let (one, _two) = legacy_index(&home);
    let data = home.db.parent().unwrap().to_path_buf();
    let recovery = data.join("recovery/interrupted");
    std::fs::create_dir_all(&recovery).unwrap();
    std::fs::write(
        data.join("rosetta.db.restart.json"),
        serde_json::to_vec(&json!({
            "format": 1,
            "projection": "rosetta.db",
            "reason": "canonical_ready=false",
            "recovery": "interrupted",
            "artifacts": ["rosetta.db", "rosetta.ledger"],
            "enabled_agents": [],
            "enrolled_runtimes": [],
        }))
        .unwrap(),
    )
    .unwrap();
    // The recovery moved the projection, then stopped before the ledger.
    std::fs::rename(&home.db, recovery.join("rosetta.db")).unwrap();
    write_stores(&home, &one);

    let output = home.serve_once(&[]);
    succeeded(&output);
    assert!(!data.join("rosetta.db.restart.json").exists());
    assert!(recovery.join("rosetta.ledger").is_dir());
    assert!(!home.db.with_extension("ledger").exists());
    assert!(!home.stores_root().join("split.json").exists());
    assert!(!home.stores_root().join(".legacy").exists());
    assert_eq!(
        projection_native_sessions(&home.store("beta").join("store.db")),
        [TOOL_SESSION]
    );
}

/// A store whose folder the split cannot write is failed alone: every other
/// store is built from the old ledger and goes live, the split keeps
/// running with the old projection served, and the remnant's delete is
/// refused while it runs.
#[cfg(unix)]
#[test]
fn a_store_the_split_cannot_write_fails_alone_and_the_split_keeps_running() {
    let home = Home::new();
    let (one, _two) = legacy_index(&home);
    write_stores(&home, &one);
    // Beta's folder is a link to nowhere: it can be neither read nor made.
    std::fs::create_dir_all(home.stores_root()).unwrap();
    std::os::unix::fs::symlink(home.path().join("nowhere"), home.store("beta")).unwrap();

    let daemon = home.spawn(&[]);
    let stores = daemon.wait_for("/api/stores", "alpha and gamma live", |stores| {
        ["alpha", "gamma"].iter().all(|name| {
            stores["stores"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["name"] == *name && row["state"] == "live")
        })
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
    assert_eq!(
        projection_native_sessions(&home.store("alpha").join("store.db")),
        [BASIC_SESSION]
    );
}

/// A reload while the split runs is accepted: it answers the split's
/// progress, and a session it names in a store still splitting reads
/// `pending`. The copy is held for the length of the reload by a segment of
/// the old ledger that is a pipe, and let go after it; the split then ends.
#[cfg(unix)]
#[test]
fn a_reload_during_the_split_is_accepted_and_answers_the_split() {
    let home = Home::new();
    let (one, two) = legacy_index(&home);
    let unassigned = sessions_of_root(&home.db, &two);
    let three = write_stores(&home, &one);
    let ledger = home.db.with_extension("ledger");
    let runtime = std::fs::read_dir(&ledger)
        .unwrap()
        .filter_map(Result::ok)
        .find(|entry| entry.path().is_dir())
        .unwrap()
        .path();
    let pipe = runtime.join("999999.rledger");
    let made = std::process::Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .unwrap();
    assert!(made.success());
    // Held open for reading and writing, the pipe opens at once for the
    // copy, whose read then waits until it is closed.
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&pipe)
        .unwrap();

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

    // Let the copy go on: the pipe leaves the segments, then its last
    // writer closes it.
    std::fs::rename(&pipe, runtime.join("pipe.aside")).unwrap();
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

/// A segment of the old ledger that is a pipe, held open for reading and
/// writing: it opens at once for a reader, whose read then waits until it
/// is let go (`let_go`). Answers the pipe, its runtime directory and the
/// held end.
#[cfg(unix)]
fn hold_the_old_ledger(home: &Home) -> (PathBuf, PathBuf, std::fs::File) {
    let runtime = std::fs::read_dir(home.db.with_extension("ledger"))
        .unwrap()
        .filter_map(Result::ok)
        .find(|entry| entry.path().is_dir())
        .unwrap()
        .path();
    let pipe = runtime.join("999999.rledger");
    let made = std::process::Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .unwrap();
    assert!(made.success());
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&pipe)
        .unwrap();
    (pipe, runtime, held)
}

/// The pipe leaves the segments, then its last writer closes it.
#[cfg(unix)]
fn let_go(pipe: &Path, runtime: &Path, held: std::fs::File) {
    std::fs::rename(pipe, runtime.join("pipe.aside")).unwrap();
    drop(held);
}

/// A reload that leaves a store the split is building out of the record
/// (retired), or names it in `delete`, while the copy runs: the split waits
/// for it no more and ends in that start, counted over the stores still in
/// it. Without that the split stayed `running` for the daemon's life:
/// `_legacy` served, its delete refused, every clear of a host refused.
#[cfg(unix)]
fn a_reload_that_drops_a_store_the_split_builds(delete: bool) {
    let home = Home::new();
    let (one, two) = legacy_index(&home);
    let unassigned = sessions_of_root(&home.db, &two);
    let of_one = sessions_of_root(&home.db, &one);
    let three = write_stores(&home, &one);
    let (pipe, runtime, held) = hold_the_old_ledger(&home);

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
    // would wait on the held read).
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

    let_go(&pipe, &runtime, held);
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

#[cfg(unix)]
#[test]
fn a_reload_that_retires_a_store_the_split_builds_lets_the_split_end() {
    a_reload_that_drops_a_store_the_split_builds(false);
}

#[cfg(unix)]
#[test]
fn a_reload_that_deletes_a_store_the_split_builds_lets_the_split_end() {
    a_reload_that_drops_a_store_the_split_builds(true);
}

/// A start that only ends the split (every store built, the end not
/// written) says ready while the old ledger is still being read for the
/// end's count: the read is held by a segment that is a pipe. Before, the
/// ready line waited for the whole read, and a supervisor that gives the
/// daemon a few seconds to say ready gave up on it at every start. Once
/// the read is let go, the split ends with its count.
#[cfg(unix)]
#[test]
fn a_start_that_only_ends_the_split_says_ready_before_it_reads_the_old_ledger() {
    let home = Home::new();
    let (one, two) = legacy_index(&home);
    let unassigned = sessions_of_root(&home.db, &two);
    write_stores(&home, &one);
    succeeded(&home.serve_once(&[]));
    undo_the_end(&home);
    let (pipe, runtime, held) = hold_the_old_ledger(&home);
    let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (tell, told) = std::sync::mpsc::channel::<()>();
    let releaser = {
        let released = released.clone();
        std::thread::spawn(move || {
            // Let go at the latest after this bound, so a ready line that
            // waits for the read still comes, late, and the case fails.
            let _ = told.recv_timeout(std::time::Duration::from_secs(30));
            released.store(true, std::sync::atomic::Ordering::SeqCst);
            let_go(&pipe, &runtime, held);
        })
    };

    let daemon = home.spawn(&[]);
    let ready_while_held = !released.load(std::sync::atomic::Ordering::SeqCst);
    let stores = daemon.get("/api/stores");
    let _ = tell.send(());
    releaser.join().unwrap();
    assert!(
        ready_while_held,
        "the ready line waited for the old ledger's read"
    );
    assert_eq!(stores["split"]["state"], "running", "{stores}");
    assert_eq!(stores["legacy"]["state"], "serving", "{stores}");
    assert_eq!(
        (
            &stores["split"]["stores_done"],
            &stores["split"]["stores_total"]
        ),
        (&json!(3), &json!(3)),
        "{stores}"
    );
    let stores = daemon.wait_for("/api/stores", "the split done", |stores| {
        stores["split"]["state"] == "done"
    });
    assert_eq!(
        stores["split"]["unassigned_sessions"], unassigned,
        "{stores}"
    );
    drop(daemon);
    assert_eq!(split_end(&home)["unassigned_sessions"], unassigned);
}

/// An end that cannot be written (a directory where `split.json`'s temporary
/// file goes stands for a full disk) at a start that only ends the split:
/// the daemon serves, says the error, keeps the split `running` and serves
/// the old index again, so a session no store holds still answers. Before,
/// every such start exited before its ready line. Once the way is clear, the
/// next start ends the split.
#[test]
fn an_end_that_cannot_be_written_is_said_and_the_daemon_serves_on() {
    let home = Home::new();
    let (one, two) = legacy_index(&home);
    let unassigned = sessions_of_root(&home.db, &two);
    let natives_two = natives_of_root(&home.db, &two);
    assert!(!natives_two.is_empty());
    write_stores(&home, &one);
    succeeded(&home.serve_once(&[]));
    undo_the_end(&home);
    let in_the_way = home.stores_root().join(".split.json.tmp");
    std::fs::create_dir_all(in_the_way.join("a file's place")).unwrap();

    for start in ["first", "second"] {
        let daemon = home.spawn(&[]);
        let deadline = std::time::Instant::now() + CEILING;
        while !daemon.stderr().contains("the split did not end") {
            assert!(
                std::time::Instant::now() < deadline,
                "{start} start: no line names the end's error; stderr:\n{}",
                daemon.stderr()
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            daemon.stderr().contains("split.json"),
            "{}",
            daemon.stderr()
        );
        let stores = daemon.get("/api/stores");
        assert_eq!(stores["split"]["state"], "running", "{start}: {stores}");
        assert_eq!(stores["legacy"]["state"], "serving", "{start}: {stores}");
        let listed = daemon.wait_for("/api/sessions", "the old index served again", |listed| {
            listed["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["native_session_id"] == natives_two[0].as_str())
        });
        assert!(listed["sessions"].is_array());
        let (status, body) = daemon.post("/api/stores/_legacy/delete", &json!({}));
        assert_eq!(status, 409, "{start}: {body}");
        drop(daemon);
        assert!(!home.stores_root().join("split.json").exists());
    }

    std::fs::remove_dir_all(&in_the_way).unwrap();
    succeeded(&home.serve_once(&[]));
    assert_eq!(split_end(&home)["unassigned_sessions"], unassigned);
}

/// A frame of the old ledger damaged in the middle (one byte of a segment a
/// later pass wrote, flipped): its segment's walk ends there without an
/// error, so the session's later turns reach no store while the store holds
/// the session by its id. The split says so, and its end never records 0:
/// a host that clears a remnant of nothing would clear the only copy of
/// those turns once their agent file is gone.
#[test]
fn a_damaged_old_ledger_is_said_and_its_end_never_records_nothing_unassigned() {
    fn messages_of(db: &Path, native: &str) -> i64 {
        let conn =
            rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM message m JOIN session s ON s.id = m.session_id
             WHERE s.native_session_id = ?1",
            [native],
            |row| row.get(0),
        )
        .unwrap()
    }
    fn segment_sizes(ledger: &Path) -> BTreeMap<PathBuf, u64> {
        let mut sizes = BTreeMap::new();
        for dir in std::fs::read_dir(ledger).unwrap().filter_map(Result::ok) {
            if !dir.path().is_dir() {
                continue;
            }
            for file in std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(Result::ok)
            {
                let path = file.path();
                if path.extension().is_some_and(|ext| ext == "rledger") {
                    sizes.insert(path.clone(), file.metadata().unwrap().len());
                }
            }
        }
        sizes
    }

    let home = Home::new();
    let (one, two) = legacy_index(&home);
    let ledger = home.db.with_extension("ledger");
    let before = segment_sizes(&ledger);
    // A turn appended to the tool-use transcript, taken in by a second pass
    // of the old index into a segment of its own.
    let file = transcript(&one, TOOL_SESSION);
    let mut lines = std::fs::read_to_string(&file).unwrap();
    lines.push_str(
        &json!({
            "type": "user",
            "parentUuid": "85acd8c4-dd52-415f-b562-fc3de3418ed7",
            "isSidechain": false,
            "message": { "role": "user", "content": "a turn of the second pass" },
            "uuid": "44444444-4444-4444-4444-444444444444",
            "timestamp": "2026-08-25T02:35:20.000Z",
            "sessionId": TOOL_SESSION,
            "version": "2.1.241",
            "cwd": "/private/tmp/rosetta-farm/tool-use/project",
            "gitBranch": "HEAD",
            "userType": "external",
        })
        .to_string(),
    );
    lines.push('\n');
    std::fs::write(&file, lines).unwrap();
    succeeded(&home.serve_once(&[]));
    let old_messages = messages_of(&home.db, TOOL_SESSION);
    let (segment, start) = segment_sizes(&ledger)
        .into_iter()
        .map(|(path, len)| {
            let old = before.get(&path).copied();
            let grew = len - old.unwrap_or(0);
            (path, old.unwrap_or(4), grew)
        })
        .max_by_key(|(_, _, grew)| *grew)
        .map(|(path, start, _)| (path, start))
        .unwrap();
    let mut bytes = std::fs::read(&segment).unwrap();
    let at = usize::try_from(start + 6).unwrap();
    bytes[at] ^= 0xff;
    std::fs::write(&segment, bytes).unwrap();
    // The agent no longer has the transcript: only the old index does.
    std::fs::rename(&file, home.path().join("moved-away.jsonl")).unwrap();
    let three = home.root("three", &["basic-chat"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code" }] },
        { "name": "beta", "sources": [
            { "kind": "claude-code", "root": one },
            { "kind": "claude-code", "root": two },
        ] },
        { "name": "gamma", "sources": [{ "kind": "claude-code", "root": three }] },
    ]));

    let out = home.serve_once(&[]);
    succeeded(&out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("ends in damage"), "{stdout}");
    let in_store = messages_of(&home.store("beta").join("store.db"), TOOL_SESSION);
    let kept = messages_of(&home.stores_root().join(".legacy/rosetta.db"), TOOL_SESSION);
    assert_eq!(kept, old_messages);
    assert!(
        in_store < kept,
        "the damage cost the store no turn: {in_store} of {kept}"
    );
    assert_eq!(split_end(&home)["unassigned_sessions"], 1);
}
