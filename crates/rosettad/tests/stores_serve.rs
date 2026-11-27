//! A daemon of several stores end to end: a record of stores (format 2) over
//! ground-truth fixture trees, the real binary, and its HTTP surface and its
//! store folders as the witness. Each store is one engine with its own folder
//! (`<db>.stores/<name>/`), all behind one transport; each test names the
//! rule it holds.

mod support;

use std::path::Path;

use serde_json::json;
use support::stores::{
    BASIC_SESSION, Home, TOOL_SESSION, projection_native_sessions, projection_runtimes,
    projection_sessions, succeeded, transcript,
};

fn store_rows(stores: &serde_json::Value) -> Vec<&serde_json::Value> {
    stores["stores"].as_array().unwrap().iter().collect()
}

fn row<'a>(stores: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    store_rows(stores)
        .into_iter()
        .find(|row| row["name"] == name)
        .unwrap_or_else(|| panic!("no store {name}: {stores}"))
}

fn every_store_live(stores: &serde_json::Value) -> bool {
    store_rows(stores)
        .iter()
        .all(|row| row["state"] == "live" && row["canonical_ready"] == true)
}

/// Each store is its own folder with its own projection and ledger; one
/// transport lists the sessions of every store; a store's session ids are the
/// ids a daemon of one store gives the same roots.
#[test]
fn two_stores_over_two_roots_each_keep_a_folder_and_one_transport_lists_both() {
    let home = Home::new();
    let root = home.root("other", &["tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code" }] },
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": root }] },
    ]));
    let daemon = home.spawn(&[]);
    let stores = daemon.wait_for("/api/stores", "both stores live", every_store_live);
    let names: Vec<&str> = store_rows(&stores)
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["alpha", "beta"], "{stores}");
    assert_eq!(stores["format"], 2, "{stores}");
    for name in ["alpha", "beta"] {
        assert_eq!(row(&stores, name)["sessions"], 1, "{stores}");
        assert_eq!(row(&stores, name)["named"], true, "{stores}");
        let folder = home.store(name);
        assert!(folder.join("store.db").is_file(), "{}", folder.display());
        assert!(folder.join("store.ledger").is_dir(), "{}", folder.display());
    }
    assert!(
        !home.db.exists(),
        "a record of stores writes nothing at --db"
    );
    let listed = daemon.session_ids();
    assert_eq!(listed.len(), 2, "{listed:?}");
    drop(daemon);

    // The same two roots read by a daemon of one store (format 1).
    let one = home.path().join("one/rosetta.db");
    let enroll = home.path().join("enroll.json");
    std::fs::write(
        &enroll,
        serde_json::to_vec(&json!({
            "format": 1,
            "enabled_kinds": ["claude-code"],
            "runtimes": [{ "kind": "claude-code", "data_root": root }],
        }))
        .unwrap(),
    )
    .unwrap();
    succeeded(
        &std::process::Command::new(env!("CARGO_BIN_EXE_rosettad"))
            .arg("serve")
            .args(["--db", one.to_str().unwrap()])
            .args(["--home", home.home.to_str().unwrap()])
            .args(["--enroll", enroll.to_str().unwrap()])
            .args(["--addr", "127.0.0.1:0", "--ticks", "0"])
            .output()
            .unwrap(),
    );
    assert_eq!(listed, projection_sessions(&one));
    let mut stored = projection_sessions(&home.store("alpha").join("store.db"));
    stored.extend(projection_sessions(&home.store("beta").join("store.db")));
    stored.sort();
    assert_eq!(stored, listed);
    assert_eq!(
        projection_native_sessions(&home.store("alpha").join("store.db")),
        [BASIC_SESSION]
    );
    assert_eq!(
        projection_native_sessions(&home.store("beta").join("store.db")),
        [TOOL_SESSION]
    );
}

/// A store with no source serves empty; a source whose root is not there is
/// said once on stderr (a `warning: ` line) and listed `missing`.
#[test]
fn a_store_with_no_source_serves_empty_and_a_missing_root_warns_once() {
    let home = Home::new();
    let absent = home.path().join("absent-root");
    home.write_record(json!([
        { "name": "alpha", "sources": [] },
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": absent }] },
    ]));
    let output = home.serve_once(&[]);
    succeeded(&output);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let warnings = stderr
        .lines()
        .filter(|line| line.starts_with("warning: ") && line.contains("absent-root"))
        .count();
    assert_eq!(warnings, 1, "{stderr}");
    assert!(!absent.exists(), "a missing root is never made");

    let daemon = home.spawn(&[]);
    let stores = daemon.wait_for("/api/stores", "both stores live", every_store_live);
    let alpha = row(&stores, "alpha");
    assert_eq!(alpha["sessions"], 0, "{stores}");
    assert_eq!(alpha["sources"], json!([]), "{stores}");
    let beta = row(&stores, "beta");
    assert_eq!(beta["sources"][0]["state"], "missing", "{stores}");
    assert_eq!(beta["sessions"], 0, "{stores}");
    assert!(daemon.session_ids().is_empty());
}

/// A record of stores never waits for consent: the roll call answers the
/// counts of every kind's own root, the enable route refuses, and the phase
/// never reads `awaiting_consent`.
#[test]
fn a_record_of_stores_never_waits_for_consent() {
    let home = Home::new();
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code" }] },
    ]));
    let daemon = home.spawn(&[]);
    let mut phases = Vec::new();
    daemon.wait_for("/api/status", "the store live", |status| {
        let phase = status["daemon"]["ingest"]["phase"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let live = phase == "live";
        phases.push(phase);
        live
    });
    assert!(
        !phases.iter().any(|phase| phase == "awaiting_consent"),
        "{phases:?}"
    );
    let discoveries = daemon.get("/api/discoveries");
    let claude = discoveries["discoveries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"] == "claude-code")
        .unwrap_or_else(|| panic!("{discoveries}"));
    assert_eq!(claude["sessions"], 1, "{discoveries}");
    assert_eq!(claude["enabled"], true, "{discoveries}");
    let (status, body) = daemon.post("/api/runtimes/enable", &json!({ "kinds": ["claude-code"] }));
    assert_eq!(status, 400, "{body}");
    assert_ne!(
        daemon.get("/api/status")["daemon"]["ingest"]["phase"],
        "awaiting_consent"
    );
}

/// A runtime whose source takes in only chosen sessions is never persisted
/// as enabled: its row reads `enabled: false` after the fresh build, on the
/// route, and again after a restart. A source that reads its whole root keeps
/// `enabled: true`.
#[test]
fn a_source_with_an_include_leaves_its_runtime_disabled_across_restarts() {
    let home = Home::new();
    let root = home.root("chosen", &["tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code" }] },
        { "name": "beta", "sources": [{
            "kind": "claude-code", "root": root,
            "include": { "sessions": [TOOL_SESSION] },
        }] },
    ]));
    let built = home.serve_once(&[]);
    let said = format!(
        "stdout:\n{}\nstderr:\n{}",
        succeeded(&built),
        String::from_utf8_lossy(&built.stderr)
    );
    let alpha = projection_runtimes(&home.store("alpha").join("store.db"));
    let beta = projection_runtimes(&home.store("beta").join("store.db"));
    assert_eq!(alpha.len(), 1, "{alpha:?}\n{said}");
    assert_eq!(beta.len(), 1, "{beta:?}\n{said}");
    assert!(alpha[0].1, "a whole root stays enabled: {alpha:?}");
    assert!(!beta[0].1, "a chosen take-in is never enabled: {beta:?}");

    for start in 0..2 {
        let daemon = home.spawn(&[]);
        daemon.wait_for("/api/stores", "both stores live", every_store_live);
        let runtimes = daemon.get("/api/runtimes");
        let enabled = |id: &str| {
            runtimes["runtimes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == id)
                .unwrap_or_else(|| panic!("{runtimes}"))["enabled"]
                .clone()
        };
        assert_eq!(enabled(&alpha[0].0), true, "start {start}: {runtimes}");
        assert_eq!(enabled(&beta[0].0), false, "start {start}: {runtimes}");
        drop(daemon);
        assert!(!projection_runtimes(&home.store("beta").join("store.db"))[0].1);
    }
}

/// One SIGINT stops every engine and the process exits 0; while it ran, a
/// second daemon over the same data root was refused (the home lock), and
/// once it is gone a second daemon starts.
#[test]
fn one_interrupt_stops_every_engine_and_the_home_lock_holds_while_it_runs() {
    let home = Home::new();
    let root = home.root("other", &["tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code" }] },
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": root }] },
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "both stores live", every_store_live);
    let second = home.serve_once(&[]);
    assert!(!second.status.success(), "a second daemon must be refused");
    let refusal = String::from_utf8_lossy(&second.stderr);
    assert!(refusal.contains("already owned"), "{refusal}");

    let status = daemon.interrupt();
    assert!(status.success(), "{status:?}");
    succeeded(&home.serve_once(&[]));
}

/// Two stores that both need a fresh build never build at once: the daemon
/// gives one build its turn at a time, and every `milestone:` line names its
/// store.
#[test]
fn two_fresh_builds_never_overlap() {
    let home = Home::new();
    let root = home.root("other", &["tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code" }] },
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": root }] },
    ]));
    let stdout = succeeded(&home.serve_once(&[]));
    let builds: Vec<(&str, &str)> = stdout
        .lines()
        .filter_map(|line| {
            let event = if line.starts_with("milestone: build-started ") {
                "started"
            } else if line.starts_with("milestone: canonical-ready ") {
                "ready"
            } else {
                return None;
            };
            let store = line.rsplit_once(" store=").map(|(_, store)| store);
            Some((
                event,
                store.unwrap_or_else(|| panic!("no store in {line:?}")),
            ))
        })
        .collect();
    assert_eq!(builds.len(), 4, "{stdout}");
    let (first, second) = (builds[0].1, builds[2].1);
    assert_ne!(first, second, "{builds:?}");
    assert_eq!(
        builds,
        [
            ("started", first),
            ("ready", first),
            ("started", second),
            ("ready", second),
        ],
        "one build ends before the next starts"
    );
    // Every build line a store's engine prints names its store (the filter
    // above panics on one that does not).
}

/// `--ledger` names one ledger; a record of stores keeps each store's beside
/// its projection, so the flag is refused before anything is made.
#[test]
fn ledger_with_a_record_of_stores_is_refused_before_anything_is_made() {
    let home = Home::new();
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code" }] },
    ]));
    let ledger = home.path().join("elsewhere.ledger");
    let output = home.serve_once(&["--ledger", ledger.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--ledger"), "{stderr}");
    assert!(!stderr.starts_with("--enroll"), "{stderr}");
    assert!(!home.stores_root().exists());
    assert!(!ledger.exists());
    assert!(!home.db.exists());
}

fn superuser() -> bool {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).trim() == "0")
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// A store whose source selects one session of two reads only that one: the
/// other's file is never opened (it is unreadable for the run). A pass under
/// a selection says once per runtime what it could not do.
///
/// A pass opens only chosen sessions where the agent names a session's files
/// by its id; Claude Code's names are not given yet, so its pass picks
/// nothing and this waits for them.
#[test]
#[ignore = "needs Claude Code's sessions by name (`AgentAdapter::named_path`)"]
fn a_store_that_selects_one_session_of_two_reads_only_that_one() {
    if superuser() {
        eprintln!("skipped: a superuser reads a file of mode 000");
        return;
    }
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    // A stray named after the chosen session, holding the other's lines.
    let stray = root.join("projects/-elsewhere");
    std::fs::create_dir_all(&stray).unwrap();
    std::fs::copy(
        transcript(&root, TOOL_SESSION),
        stray.join(format!("{BASIC_SESSION}.jsonl")),
    )
    .unwrap();
    home.write_record(json!([
        { "name": "alpha", "sources": [{
            "kind": "claude-code", "root": root,
            "include": { "sessions": [BASIC_SESSION] },
        }] },
    ]));
    let unread = transcript(&root, TOOL_SESSION);
    set_mode(&unread, 0o000);
    let output = home.serve_once(&[]);
    set_mode(&unread, 0o644);
    let stdout = succeeded(&output);
    let stderr = format!(
        "{}\nstdout:\n{stdout}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mismatched = stderr
        .lines()
        .filter(|line| line.contains("did not match their content"))
        .count();
    assert_eq!(mismatched, 1, "{stderr}");
    let store = home.store("alpha").join("store.db");
    assert_eq!(
        projection_native_sessions(&store),
        [BASIC_SESSION],
        "{stderr}"
    );
}

/// A store says once for a runtime it holds that no source names any more,
/// reads it no further, and keeps what it holds.
#[test]
fn a_runtime_no_source_names_any_more_is_said_once_and_kept() {
    let home = Home::new();
    let first = home.root("first", &["basic-chat"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code", "root": first }] },
    ]));
    succeeded(&home.serve_once(&[]));
    let store = home.store("alpha").join("store.db");
    assert_eq!(projection_native_sessions(&store), [BASIC_SESSION]);

    let other = home.root("other", &["tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code", "root": other }] },
    ]));
    let output = home.serve_once(&[]);
    succeeded(&output);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let unnamed = stderr
        .lines()
        .filter(|line| line.ends_with("no selection for this runtime; nothing read"))
        .count();
    assert_eq!(unnamed, 1, "{stderr}");
    let mut both = vec![TOOL_SESSION, BASIC_SESSION];
    both.sort_unstable();
    assert_eq!(projection_native_sessions(&store), both);
}
