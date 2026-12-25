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

#[test]
fn managed_capture_keeps_agent_profiles_and_sparks_in_separate_stores() {
    let home = Home::new();
    let other = home.root("other", &["tool-use"]);
    home.write_record(json!([
        { "name": "profile-work", "sources": [{ "kind": "claude-code" }] },
        { "name": "sparks", "sources": [{ "kind": "claude-code", "root": other }] },
    ]));
    let scratch = home.path().join("work/history");
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::create_dir_all(home.db.parent().unwrap()).unwrap();
    let daemon = home.spawn(&["--scratch-root", scratch.to_str().unwrap()]);
    let stores = daemon.wait_for("/api/stores", "both stores live", every_store_live);
    for name in ["profile-work", "sparks"] {
        assert_eq!(row(&stores, name)["sessions"], 1, "{stores}");
        assert!(home.store(name).join("store.ledger").is_dir());
    }
    assert_eq!(daemon.session_ids().len(), 2);
    assert!(!home.db.exists());
    drop(daemon);

    let output = home.serve_once(&["--json", "--scratch-root", scratch.to_str().unwrap()]);
    succeeded(&output);
    let ready = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|event| event["event"] == "ready")
        .expect("one ready event");
    assert_eq!(ready["capture_scratch"], 1);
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
    // The daemon starts the store engines before publishing the roll call.
    // A store can already be live while the census is still running.
    let discoveries = daemon.wait_for("/api/discoveries", "the roll call", |body| {
        body["discoveries"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
    });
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

/// One stop request drains every engine and the process exits 0. While it ran, a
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
    let dir = home.path().join("announcements");
    let daemon = home.spawn(&["--announce", "--announce-dir", dir.to_str().unwrap()]);
    daemon.wait_for("/api/stores", "both stores live", every_store_live);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    let second = home.serve_once(&[]);
    assert!(!second.status.success(), "a second daemon must be refused");
    let refusal = String::from_utf8_lossy(&second.stderr);
    assert!(refusal.contains("already owned"), "{refusal}");

    let status = daemon.interrupt();
    assert!(status.success(), "{status:?}");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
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

#[cfg(unix)]
fn superuser() -> bool {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).trim() == "0")
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// A store whose source selects one session of two reads only that one: the
/// other's file is never opened (it is unreadable for the run). A pass under
/// a selection says once per runtime what it could not do.
#[cfg(unix)]
#[test]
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
    assert!(!stderr.contains("Permission denied"), "{stderr}");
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

/// The library revision a store's own projection holds.
fn library_revision(db: &Path) -> u64 {
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    rosetta_store::html_artifacts::revision(&conn).unwrap()
}

/// Read frames of one session's socket until a mutation holds `token`.
async fn delivered(origin: &str, session: &str, token: &str, append: impl FnOnce()) -> String {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    let address = origin.strip_prefix("http://").unwrap();
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{address}/ws/sessions/{session}"))
            .await
            .unwrap();
    let mut seen = Vec::new();
    let mut append = Some(append);
    let deadline = tokio::time::Instant::now() + support::stores::CEILING;
    loop {
        let message = tokio::time::timeout_at(deadline, socket.next())
            .await
            .unwrap_or_else(|_| panic!("no mutation holding {token}; frames: {seen:?}"));
        let Some(Ok(Message::Text(text))) = message else {
            panic!("the socket ended; frames: {seen:?}");
        };
        let frame: serde_json::Value = serde_json::from_str(text.as_str()).unwrap();
        if frame["frame"] == "mutation" && text.as_str().contains(token) {
            return text.as_str().to_string();
        }
        // The line is appended once the socket holds its snapshot, so the
        // row can only reach it as a live mutation.
        if frame["frame"] == "timeline_snapshot"
            && let Some(append) = append.take()
        {
            append();
        }
        seen.push(frame["frame"].clone());
    }
}

/// A live line in a session of the SECOND store reaches that session's
/// reader as a mutation (every absorb is made in its store's name), and the
/// library value counts each store once: the sum over the two stores of each
/// one's revision + 1, with no third partition beside them.
#[test]
fn a_live_line_of_the_second_store_reaches_its_reader_and_the_library_counts_each_store_once() {
    let home = Home::new();
    let root = home.root("other", &["tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code" }] },
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": root }] },
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "both stores live", every_store_live);
    let sessions = daemon.get("/api/sessions");
    let session = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["native_session_id"] == TOOL_SESSION)
        .unwrap_or_else(|| panic!("{sessions}"))["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        daemon.get("/api/stores/beta/sessions")["sessions"][0]["session_id"],
        session.as_str()
    );

    let token = "a-line-only-the-second-store-reads";
    let file = transcript(&root, TOOL_SESSION);
    let frame = tokio::runtime::Runtime::new().unwrap().block_on(delivered(
        &daemon.origin,
        &session,
        token,
        || {
            rosetta_bench_corpus::claude_code::append_assistant_line(&file, token).unwrap();
        },
    ));
    assert!(frame.contains(&session), "{frame}");

    let expected = ["alpha", "beta"]
        .iter()
        .map(|name| library_revision(&home.store(name).join("store.db")) + 1)
        .sum::<u64>();
    let status = daemon.get("/api/status");
    assert_eq!(status["artifacts_revision"], expected, "{status}");
}

/// A daemon of one store answers the store routes itself: one row, `_home`,
/// in format 1, whose sources are what its engine reads (the discovered root
/// and the file's enrolled root with its label); its sessions; and a reload
/// and a delete refused as a state with no control refuses them.
#[test]
fn a_daemon_of_one_store_lists_its_store_with_the_sources_it_reads() {
    let home = Home::new();
    let root = home.root("other", &["tool-use"]);
    std::fs::write(
        &home.record,
        serde_json::to_vec(&json!({
            "format": 1,
            "enabled_kinds": ["claude-code"],
            "runtimes": [{ "kind": "claude-code", "data_root": root, "label": "Other" }],
        }))
        .unwrap(),
    )
    .unwrap();
    let daemon = home.spawn(&[]);
    let stores = daemon.wait_for("/api/stores", "the store live", every_store_live);
    assert_eq!(stores["format"], 1, "{stores}");
    let names: Vec<&str> = store_rows(&stores)
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["_home"], "{stores}");
    let home_row = row(&stores, "_home");
    assert_eq!(home_row["sessions"], 2, "{stores}");
    let sources = home_row["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 2, "{stores}");
    let own = sources
        .iter()
        .find(|source| source["root"].is_null())
        .unwrap_or_else(|| panic!("no own root: {stores}"));
    assert_eq!(own["kind"], "claude-code", "{stores}");
    assert_eq!(own["state"], "active", "{stores}");
    let enrolled = sources
        .iter()
        .find(|source| source["label"] == "Other")
        .unwrap_or_else(|| panic!("no enrolled root: {stores}"));
    assert!(
        enrolled["root"]
            .as_str()
            .is_some_and(|spelled| Path::new(spelled).ends_with("roots/other")),
        "{stores}"
    );
    assert_eq!(enrolled["state"], "active", "{stores}");
    let runtimes = daemon.get("/api/runtimes");
    for source in sources {
        assert!(
            runtimes["runtimes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|runtime| runtime["id"] == source["runtime_id"]),
            "{source} not in {runtimes}"
        );
    }

    let listed = daemon.get("/api/stores/_home/sessions");
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 2, "{listed}");
    let (status, body) =
        support::stores::request(&daemon.origin, "GET", "/api/stores/beta/sessions", None);
    assert_eq!(status, 404, "{body}");
    let (status, body) = daemon.post("/api/enrollment/reload", &json!({}));
    assert_eq!(status, 400, "{body}");
    let (status, body) = daemon.post("/api/stores/_home/delete", &json!({}));
    assert_eq!(status, 400, "{body}");
    let (status, body) = daemon.post("/api/stores/beta/delete", &json!({}));
    assert_eq!(status, 404, "{body}");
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

/// A record that names no store runs no engine and still serves: the daemon
/// stays up until it is stopped, lists each folder the record no longer names
/// as retired, and serves what that folder holds, read-only.
#[test]
fn a_record_of_no_store_serves_its_retired_folders_until_it_is_stopped() {
    let home = Home::new();
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code" }] },
    ]));
    succeeded(&home.serve_once(&[]));
    home.write_record(json!([]));

    let daemon = home.spawn(&[]);
    let stores = daemon.get("/api/stores");
    assert_eq!(row(&stores, "alpha")["state"], "retired", "{stores}");
    assert_eq!(row(&stores, "alpha")["named"], false, "{stores}");
    assert_eq!(row(&stores, "alpha")["sessions"], 1, "{stores}");
    // It is still there well after its ready line: nothing ended it.
    std::thread::sleep(std::time::Duration::from_secs(4));
    let listed = daemon.get("/api/sessions");
    let natives: Vec<&str> = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["native_session_id"].as_str().unwrap())
        .collect();
    assert_eq!(natives, [BASIC_SESSION], "{listed}");
    let id = listed["sessions"][0]["id"].as_str().unwrap();
    let timeline = daemon.get(&format!("/api/sessions/{id}/timeline"));
    assert!(
        timeline["entries"]
            .as_array()
            .is_some_and(|entries| !entries.is_empty()),
        "{timeline}"
    );
    let status = daemon.interrupt();
    assert!(status.success(), "{status:?}");
}

/// A store folder holding a `store.db` that is not a database, as a crash or a
/// copy can leave one.
fn break_folder(home: &Home, name: &str) -> std::path::PathBuf {
    let folder = home.store(name);
    std::fs::create_dir_all(&folder).unwrap();
    let db = folder.join("store.db");
    std::fs::write(&db, vec![b'x'; 8192]).unwrap();
    db
}

/// A named store whose projection cannot be opened is failed alone, wherever
/// it stands in the record's order: it is listed `failed` with its own error,
/// its folder is left as it was, and the daemon says ready and serves every
/// other store.
#[test]
fn a_named_store_that_cannot_be_opened_is_failed_and_the_others_are_served() {
    let home = Home::new();
    let a = home.root("a", &["basic-chat"]);
    let b = home.root("b", &["tool-use"]);
    let broken = break_folder(&home, "gamma");
    // gamma after alpha: alpha's engine has started when gamma is reached.
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code", "root": a }] },
        { "name": "gamma", "sources": [{ "kind": "claude-code", "root": b }] },
    ]));
    let daemon = home.spawn(&[]);
    let stores = daemon.wait_for("/api/stores", "alpha live, gamma failed", |stores| {
        row(stores, "alpha")["state"] == "live" && row(stores, "gamma")["state"] == "failed"
    });
    assert_eq!(row(&stores, "alpha")["canonical_ready"], true, "{stores}");
    let error = row(&stores, "gamma")["error"].as_str().unwrap_or_default();
    assert!(error.contains("not a database"), "{stores}");
    let listed = daemon.get("/api/sessions");
    let natives: Vec<&str> = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["native_session_id"].as_str().unwrap())
        .collect();
    assert_eq!(natives, [BASIC_SESSION], "{listed}");
    assert_eq!(std::fs::read(&broken).unwrap(), vec![b'x'; 8192]);
    let status = daemon.interrupt();
    assert!(status.success(), "{status:?}");
}

/// A folder the record no longer names whose projection cannot be read is
/// listed `failed` and serves nothing; the daemon starts and serves the stores
/// its record names.
#[test]
fn a_retired_folder_that_cannot_be_read_is_failed_and_the_daemon_serves() {
    let home = Home::new();
    let a = home.root("a", &["basic-chat"]);
    break_folder(&home, "gamma");
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code", "root": a }] },
    ]));
    let daemon = home.spawn(&[]);
    let stores = daemon.wait_for("/api/stores", "alpha live", |stores| {
        row(stores, "alpha")["state"] == "live"
    });
    assert_eq!(row(&stores, "gamma")["state"], "failed", "{stores}");
    assert_eq!(row(&stores, "gamma")["named"], false, "{stores}");
    let error = row(&stores, "gamma")["error"].as_str().unwrap_or_default();
    assert!(error.contains("not a database"), "{stores}");
    assert_eq!(daemon.session_ids().len(), 1);
    // A folder the record does not name holds nothing back: the status is
    // alpha's alone, as a daemon of one store answers it.
    let answer = daemon.get("/api/status");
    assert_eq!(answer["canonical_ready"], true, "{answer}");
    assert!(answer["daemon"].get("stores").is_none(), "{answer}");
    let status = daemon.interrupt();
    assert!(status.success(), "{status:?}");
}

/// The names `daemon.stores` lists on a status, in order.
fn status_store_names(status: &serde_json::Value) -> Vec<String> {
    status["daemon"]["stores"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// The state `daemon.stores` says of store `name`.
fn status_store_state(status: &serde_json::Value, name: &str) -> serde_json::Value {
    status["daemon"]["stores"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["name"] == name))
        .map_or(serde_json::Value::Null, |row| row["state"].clone())
}

/// The status judges the stores the record names, not the ones served: a
/// named store that failed at the start, beside one live store, holds the
/// daemon's `canonical_ready` and phase back and is listed in
/// `daemon.stores`, so a reader never takes the answer for one store's.
#[test]
fn a_named_store_that_failed_holds_the_status_of_two_stores_back() {
    let home = Home::new();
    let a = home.root("a", &["basic-chat"]);
    let b = home.root("b", &["tool-use"]);
    break_folder(&home, "gamma");
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code", "root": a }] },
        { "name": "gamma", "sources": [{ "kind": "claude-code", "root": b }] },
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for(
        "/api/stores",
        "alpha live and canonical, gamma failed",
        |stores| {
            row(stores, "alpha")["state"] == "live"
                && row(stores, "alpha")["canonical_ready"] == true
                && row(stores, "gamma")["state"] == "failed"
        },
    );
    let answer = daemon.get("/api/status");
    assert_eq!(answer["canonical_ready"], false, "{answer}");
    assert_ne!(answer["daemon"]["ingest"]["phase"], "live", "{answer}");
    assert_eq!(status_store_names(&answer), ["alpha", "gamma"], "{answer}");
    assert_eq!(status_store_state(&answer, "gamma"), "failed", "{answer}");
    let status = daemon.interrupt();
    assert!(status.success(), "{status:?}");
}

/// The same over three named stores, the failed one last: it is listed, and
/// the daemon is not canonical.
#[test]
fn a_named_store_that_failed_is_listed_on_the_status_of_three_stores() {
    let home = Home::new();
    let a = home.root("a", &["basic-chat"]);
    let b = home.root("b", &["tool-use"]);
    let c = home.root("c", &["tool-use"]);
    break_folder(&home, "gamma");
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code", "root": a }] },
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": c }] },
        { "name": "gamma", "sources": [{ "kind": "claude-code", "root": b }] },
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for(
        "/api/stores",
        "alpha and beta live, gamma failed",
        |stores| {
            ["alpha", "beta"].iter().all(|name| {
                row(stores, name)["state"] == "live" && row(stores, name)["canonical_ready"] == true
            }) && row(stores, "gamma")["state"] == "failed"
        },
    );
    let answer = daemon.get("/api/status");
    assert_eq!(answer["canonical_ready"], false, "{answer}");
    assert_eq!(
        status_store_names(&answer),
        ["alpha", "beta", "gamma"],
        "{answer}"
    );
    assert_eq!(status_store_state(&answer, "gamma"), "failed", "{answer}");
    let status = daemon.interrupt();
    assert!(status.success(), "{status:?}");
}
