//! A reload of the record when something goes wrong while it runs: a store
//! that cannot start, a stop signal in the middle, a retired folder named
//! again. The real binary over ground-truth fixture trees; its HTTP surface,
//! its exit and its store folders are the witness.

mod support;

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::json;
use support::stores::{BASIC_SESSION, Home, TOOL_SESSION, request};

/// An id no file under the root carries.
const NO_FILE: &str = "00000000-0000-4000-8000-00000000dead";

fn row(stores: &serde_json::Value, name: &str) -> serde_json::Value {
    stores["stores"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .cloned()
        .unwrap_or(serde_json::Value::Null)
}

fn live(stores: &serde_json::Value, names: &[&str]) -> bool {
    names
        .iter()
        .all(|name| row(stores, name)["state"] == "live")
}

fn natives(listed: &serde_json::Value) -> Vec<String> {
    let mut natives: Vec<String> = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["native_session_id"].as_str().unwrap().to_string())
        .collect();
    natives.sort();
    natives
}

fn taking(root: &Path, sessions: &[&str]) -> serde_json::Value {
    json!({ "kind": "claude-code", "root": root, "include": { "sessions": sessions } })
}

/// A reload that fails part way (a store it adds cannot start) leaves no
/// store it stopped without its engine: alpha, started again before the
/// error was answered, reads the session its new record names; the store that
/// could not start is listed `failed` with its error. The same record
/// reloaded again changes nothing and fails nothing.
#[test]
fn a_reload_that_fails_part_way_leaves_no_store_without_its_engine() {
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    let other = home.root("other", &["resume"]);
    home.write_record(
        json!([{ "name": "alpha", "sources": [{ "kind": "claude-code", "root": root }] }]),
    );
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "alpha live", |stores| {
        live(stores, &["alpha"])
    });

    // gamma's folder holds a file that is no projection: its engine cannot
    // start. alpha's sources change (a source over another root), so its
    // engine is stopped and started again by the same reload.
    let gamma = home.store("gamma");
    std::fs::create_dir_all(&gamma).unwrap();
    std::fs::write(gamma.join("store.db"), vec![b'x'; 8192]).unwrap();
    let narrowed = home.root("narrow", &["tool-use"]);
    home.write_record(json!([
        { "name": "gamma", "sources": [{ "kind": "claude-code", "root": other }] },
        { "name": "alpha", "sources": [
            { "kind": "claude-code", "root": root },
            { "kind": "claude-code", "root": narrowed },
        ] },
    ]));
    let (status, answer) = daemon.post("/api/enrollment/reload?wait_ms=2000", &json!({}));
    assert_eq!(status, 500, "{answer}");
    let stores = daemon.get("/api/stores");
    assert_eq!(row(&stores, "gamma")["state"], "failed", "{stores}");
    assert!(row(&stores, "gamma")["error"].is_string(), "{stores}");
    daemon.wait_for("/api/stores", "alpha live again", |stores| {
        live(stores, &["alpha"]) && row(stores, "alpha")["canonical_ready"] == true
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    while natives(&daemon.get("/api/stores/alpha/sessions")).len() < 3 {
        assert!(
            Instant::now() < deadline,
            "alpha never read the source its new record added: {}\nstderr:\n{}",
            daemon.get("/api/stores/alpha/sessions"),
            daemon.stderr()
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // The same record again: alpha is unchanged and runs; gamma failed by its
    // own error and is left as it is.
    let (status, answer) = daemon.post("/api/enrollment/reload?wait_ms=2000", &json!({}));
    assert_eq!(status, 200, "{answer}");
    let stores = daemon.get("/api/stores");
    assert!(live(&stores, &["alpha"]), "{stores}");
    assert_eq!(row(&stores, "gamma")["state"], "failed", "{stores}");
    let status = daemon.interrupt();
    assert!(status.success(), "{status:?}");
}

/// A stop signal while a reload waits for a session, with a move to purge
/// after the wait, ends the daemon at once: the wait ends at the stop, and
/// the start the move would ask after its purge is refused, not left waiting.
/// Its control has no move.
#[test]
fn a_stop_during_a_reload_ends_the_daemon_with_or_without_a_move() {
    for moving in [true, false] {
        let home = Home::new();
        let root = home.root("both", &["basic-chat", "tool-use"]);
        home.write_record(json!([
            { "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION, TOOL_SESSION])] },
        ]));
        let mut daemon = home.spawn(&[]);
        daemon.wait_for("/api/stores", "alpha live", |stores| {
            live(stores, &["alpha"])
        });
        // beta, first in order, takes an id no file has and, when moving,
        // the tool session out of alpha.
        let beta: &[&str] = if moving {
            &[TOOL_SESSION, NO_FILE]
        } else {
            &[NO_FILE]
        };
        let alpha: &[&str] = if moving {
            &[BASIC_SESSION]
        } else {
            &[BASIC_SESSION, TOOL_SESSION]
        };
        home.write_record(json!([
            { "name": "beta", "sources": [taking(&root, beta)] },
            { "name": "alpha", "sources": [taking(&root, alpha)] },
        ]));
        let origin = daemon.origin.clone();
        let reload = std::thread::spawn(move || {
            request(
                &origin,
                "POST",
                "/api/enrollment/reload?wait_ms=10000",
                Some(&json!({})),
            )
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let held = !moving
                || rusqlite::Connection::open_with_flags(
                    home.store("beta").join("store.db"),
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .is_ok_and(|conn| {
                    conn.query_row(
                        "SELECT 1 FROM session WHERE native_session_id = ?1 \
                         AND stream_state <> 'pending'",
                        [TOOL_SESSION],
                        |_| Ok(()),
                    )
                    .is_ok()
                });
            if held && row(&daemon.get("/api/stores"), "beta")["state"].is_string() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "beta never held the moved session"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let signalled = Instant::now();
        let sent = std::process::Command::new("kill")
            .args(["-INT", &daemon.pid().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
        let exited = daemon.exited_within(Duration::from_secs(20));
        eprintln!(
            "moving {moving}: the daemon ended {exited:?} {} ms after its stop signal",
            signalled.elapsed().as_millis()
        );
        assert!(
            exited.is_some(),
            "moving {moving}: the daemon did not end within 20 s of its stop signal\nstderr:\n{}",
            daemon.stderr()
        );
        let _ = reload.join();
    }
}

/// A reload that names a retired folder again (as the seed of a lost record
/// does) reads it under the new record: the store is not canonical until that
/// first inventory has finished, though its folder holds a published
/// projection.
#[test]
fn a_retired_store_named_again_is_not_canonical_before_its_inventory() {
    use rosetta_bench_corpus::{Agent, CorpusSpec, generate};
    let home = Home::new();
    let z = home.root("z", &["basic-chat"]);
    let corpus = home.path().join("roots/corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    generate(&CorpusSpec::new(Agent::ClaudeCode, 800, 8000, 11), &corpus).unwrap();
    let zeta = json!({ "name": "zeta", "sources": [{ "kind": "claude-code", "root": z }] });
    let alpha = json!({ "name": "alpha", "sources": [{ "kind": "claude-code", "root": corpus }] });
    home.write_record(json!([zeta.clone(), alpha.clone()]));
    let built = home.serve_once(&[]);
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );

    home.write_record(json!([zeta.clone()]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "zeta live, alpha retired", |stores| {
        live(stores, &["zeta"]) && row(stores, "alpha")["state"] == "retired"
    });

    home.write_record(json!([zeta, alpha]));
    let (status, answer) = daemon.post("/api/enrollment/reload?wait_ms=0", &json!({}));
    assert_eq!(status, 200, "{answer}");
    let (mut early, mut samples) = (0, 0);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let stores = daemon.get("/api/stores");
        let status = daemon.get("/api/status");
        samples += 1;
        let ready_at = status["daemon"]["stores"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["name"] == "alpha"))
            .map(|row| row["metadata_ready_at"].clone())
            .unwrap_or(serde_json::Value::Null);
        let alpha_row = row(&stores, "alpha");
        if alpha_row["canonical_ready"] == true && ready_at.is_null() {
            early += 1;
            eprintln!("alpha {alpha_row} while its metadata_ready_at is null");
        }
        if !ready_at.is_null() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "alpha's inventory never finished"
        );
    }
    assert_eq!(
        early, 0,
        "alpha read canonical in {early} of {samples} samples before its first inventory"
    );
    daemon.wait_for("/api/stores", "alpha live and canonical", |stores| {
        live(stores, &["alpha"]) && row(stores, "alpha")["canonical_ready"] == true
    });
    drop(daemon);
}

/// Store `name`'s projection set to another schema version than the build's,
/// as an upgrade leaves a folder no engine has rebuilt yet.
fn another_schema(home: &Home, name: &str) {
    let conn = rusqlite::Connection::open(home.store(name).join("store.db")).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    conn.execute_batch(&format!("PRAGMA user_version = {}", version - 1))
        .unwrap();
}

fn live_and_canonical(stores: &serde_json::Value, name: &str) -> bool {
    let row = row(stores, name);
    row["state"] == "live" && row["canonical_ready"] == true
}

/// A record lost and seeded again: the daemon starts on a record of no store
/// (its folders retired), then a reload names a folder whose projection is on
/// another schema. The store is rebuilt from its ledger while the daemon
/// serves, as a start rebuilds it before it serves, and the daemon never ends
/// for it.
#[test]
fn a_reload_naming_a_folder_on_another_schema_rebuilds_it_and_the_daemon_serves_on() {
    let home = Home::new();
    let a = home.root("a", &["basic-chat"]);
    let beta = json!({ "name": "beta", "sources": [{ "kind": "claude-code", "root": a }] });
    home.write_record(json!([beta.clone()]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "beta live and canonical", |stores| {
        live_and_canonical(stores, "beta")
    });
    assert!(daemon.interrupt().success());
    another_schema(&home, "beta");
    home.write_record(json!([]));
    let mut daemon = home.spawn(&[]);
    assert_eq!(row(&daemon.get("/api/stores"), "beta")["state"], "retired");

    home.write_record(json!([beta]));
    let (status, answer) = daemon.post("/api/enrollment/reload?wait_ms=2000", &json!({}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(
        daemon.exited_within(Duration::from_secs(3)),
        None,
        "the daemon ended in the reload\nstderr:\n{}",
        daemon.stderr()
    );
    let stores = daemon.wait_for(
        "/api/stores",
        "beta rebuilt, live and canonical",
        |stores| live_and_canonical(stores, "beta"),
    );
    assert_eq!(row(&stores, "beta")["sessions"], 1, "{stores}");
    assert!(daemon.interrupt().success());
}

/// The same with another store's engine running: the store named again over a
/// folder on another schema is listed `rebuilding`, never failed with a wrong
/// cause, and reads live once rebuilt.
#[test]
fn a_reload_naming_a_folder_on_another_schema_rebuilds_it_beside_a_running_store() {
    let home = Home::new();
    let a = home.root("a", &["basic-chat"]);
    let b = home.root("b", &["tool-use"]);
    let alpha = json!({ "name": "alpha", "sources": [{ "kind": "claude-code", "root": a }] });
    let beta = json!({ "name": "beta", "sources": [{ "kind": "claude-code", "root": b }] });
    home.write_record(json!([alpha.clone(), beta.clone()]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "both live and canonical", |stores| {
        live_and_canonical(stores, "alpha") && live_and_canonical(stores, "beta")
    });
    assert!(daemon.interrupt().success());
    another_schema(&home, "beta");
    home.write_record(json!([alpha.clone()]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "alpha live", |stores| {
        live(stores, &["alpha"])
    });

    home.write_record(json!([alpha, beta]));
    let (status, answer) = daemon.post("/api/enrollment/reload?wait_ms=2000", &json!({}));
    assert_eq!(status, 200, "{answer}");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let stores = daemon.get("/api/stores");
        let state = row(&stores, "beta")["state"].clone();
        assert_ne!(state, "failed", "{stores}\nstderr:\n{}", daemon.stderr());
        if live_and_canonical(&stores, "beta") {
            break;
        }
        assert!(Instant::now() < deadline, "beta never read live: {stores}");
        std::thread::sleep(Duration::from_millis(100));
    }
    let listed = daemon.get("/api/stores/beta/sessions");
    assert_eq!(natives(&listed), [TOOL_SESSION], "{listed}");
    drop(daemon);
}

/// While a store a reload names again is rebuilt beside a running store, the
/// set does not serve it, yet the status still judges it: every status read
/// while its row says `starting` or `rebuilding` is not canonical and lists
/// it in `daemon.stores`, never the running store's answer alone.
#[test]
fn a_store_rebuilt_beside_a_running_store_holds_the_status_back_while_it_rebuilds() {
    let home = Home::new();
    let a = home.root("a", &["basic-chat"]);
    let b = home.root("b", &["tool-use"]);
    let alpha = json!({ "name": "alpha", "sources": [{ "kind": "claude-code", "root": a }] });
    let beta = json!({ "name": "beta", "sources": [{ "kind": "claude-code", "root": b }] });
    home.write_record(json!([alpha.clone(), beta.clone()]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "both live and canonical", |stores| {
        live_and_canonical(stores, "alpha") && live_and_canonical(stores, "beta")
    });
    assert!(daemon.interrupt().success());
    another_schema(&home, "beta");
    home.write_record(json!([alpha.clone()]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "alpha live and canonical", |stores| {
        live_and_canonical(stores, "alpha")
    });

    home.write_record(json!([alpha, beta]));
    let (status, answer) = daemon.post("/api/enrollment/reload?wait_ms=0", &json!({}));
    assert_eq!(status, 200, "{answer}");
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut seen = 0;
    loop {
        // The status first: a row read after it that still says the store is
        // not served says it was not served when the status was read.
        let answer = daemon.get("/api/status");
        let stores = daemon.get("/api/stores");
        let state = row(&stores, "beta")["state"].clone();
        if state == "starting" || state == "rebuilding" {
            seen += 1;
            let names: Vec<&str> = answer["daemon"]["stores"]
                .as_array()
                .map(|rows| rows.iter().filter_map(|row| row["name"].as_str()).collect())
                .unwrap_or_default();
            assert_eq!(answer["canonical_ready"], false, "beta {state}: {answer}");
            assert!(names.contains(&"beta"), "beta {state}: {answer}");
        }
        if live_and_canonical(&stores, "beta") {
            break;
        }
        assert!(Instant::now() < deadline, "beta never read live: {stores}");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(seen > 0, "no status was read while beta was rebuilt");
    drop(daemon);
}

/// The top-level transcripts' native ids of a generated Claude Code root.
fn generated_ids(root: &Path) -> Vec<String> {
    let mut ids = Vec::new();
    for project in std::fs::read_dir(root.join("projects")).unwrap() {
        let project = project.unwrap();
        if !project.file_type().unwrap().is_dir() {
            continue;
        }
        for file in std::fs::read_dir(project.path()).unwrap() {
            let file = file.unwrap();
            let name = file.file_name().into_string().unwrap();
            if file.file_type().unwrap().is_file()
                && let Some(stem) = name.strip_suffix(".jsonl")
            {
                ids.push(stem.to_string());
            }
        }
    }
    ids.sort();
    ids
}

/// A reload answers by its own wait, whatever its engine has still to read: a
/// store that takes one session of a large root by id, whose engine runs live,
/// is handed a record naming every session of that root with `wait_ms=0`. The
/// answer comes at once (each id listed or pending, none absent); the engine
/// goes on reading, and the store then lists every session and reads canonical.
#[test]
fn a_reload_with_no_wait_answers_at_once_while_its_store_reads_what_it_names() {
    use rosetta_bench_corpus::{Agent, CorpusSpec, generate};
    let home = Home::new();
    let big = home.path().join("roots/big");
    std::fs::create_dir_all(&big).unwrap();
    generate(&CorpusSpec::new(Agent::ClaudeCode, 800, 40_000, 11), &big).unwrap();
    let ids = generated_ids(&big);
    let take = |ids: &[String]| {
        json!([{ "name": "alpha", "sources": [
            { "kind": "claude-code", "root": big, "include": { "sessions": ids } },
        ] }])
    };
    home.write_record(take(&ids[..1]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "alpha live and canonical", |stores| {
        live_and_canonical(stores, "alpha")
    });
    daemon.wait_for("/api/status", "the engine reads live", |status| {
        status["daemon"]["ingest"]["phase"] == "live"
            && !status["daemon"]["ingest"]["metadata_ready_at"].is_null()
    });

    home.write_record(take(&ids));
    let asked = Instant::now();
    let (status, answer) = daemon.post("/api/enrollment/reload?wait_ms=0", &json!({}));
    let took = asked.elapsed();
    assert_eq!(status, 200, "{answer}");
    eprintln!("the reload answered in {} ms", took.as_millis());
    assert!(
        took < Duration::from_secs(2),
        "a reload with wait_ms=0 answered after {} ms",
        took.as_millis()
    );
    let selected = answer["selected"].as_array().unwrap();
    assert_eq!(selected.len(), ids.len() - 1, "{answer}");
    assert!(
        selected
            .iter()
            .all(|row| row["state"] == "listed" || row["state"] == "pending"),
        "{answer}"
    );
    let stores = daemon.wait_for("/api/stores", "alpha lists every session", |stores| {
        live_and_canonical(stores, "alpha") && row(stores, "alpha")["sessions"] == ids.len()
    });
    assert_eq!(
        row(&stores, "alpha")["error"],
        serde_json::Value::Null,
        "{stores}"
    );
    drop(daemon);
}
