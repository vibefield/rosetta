//! A source's filters through `serve`, end to end: a record of stores
//! (format 2) whose one store takes in one of the two Claude Code sessions of
//! the home's own folder, the real binary, and its HTTP surface, its socket
//! and its store folder as the witness.
//!
//! "Never opened" is held by file modes: the other session's transcript is
//! mode 000 for as long as a daemon runs, so any open of it fails.
#![cfg(unix)]

mod support;

use std::path::{Path, PathBuf};

use serde_json::json;
use support::stores::{
    BASIC_SESSION, CEILING, Home, TOOL_SESSION, copy_tree, fixture, projection_native_sessions,
    projection_runtimes, succeeded, transcript,
};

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

/// A file made unreadable for as long as this lives.
struct Locked(PathBuf);

impl Locked {
    fn new(path: PathBuf) -> Self {
        set_mode(&path, 0o000);
        Self(path)
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        set_mode(&self.0, 0o644);
    }
}

/// A home whose own Claude Code folder holds both fixture sessions, and a
/// record whose one store takes in the `basic-chat` session alone.
fn chosen_home() -> (Home, PathBuf) {
    let home = Home::new();
    let own = home.home.join(".claude");
    copy_tree(&fixture("tool-use"), &own);
    home.write_record(json!([
        { "name": "alpha", "sources": [{
            "kind": "claude-code",
            "include": { "sessions": [BASIC_SESSION] },
        }] },
    ]));
    let other = transcript(&own, TOOL_SESSION);
    (home, other)
}

fn every_store_live(stores: &serde_json::Value) -> bool {
    stores["stores"].as_array().is_some_and(|rows| {
        rows.iter()
            .all(|row| row["state"] == "live" && row["canonical_ready"] == true)
    })
}

/// The native ids `/api/sessions` lists, sorted.
fn listed_natives(daemon: &support::stores::Daemon) -> Vec<String> {
    let mut natives: Vec<String> = daemon.get("/api/sessions")["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["native_session_id"].as_str().unwrap().to_string())
        .collect();
    natives.sort();
    natives
}

/// The id `/api/sessions` gives the native session `native`.
fn session_id(daemon: &support::stores::Daemon, native: &str) -> String {
    let sessions = daemon.get("/api/sessions");
    sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["native_session_id"] == native)
        .unwrap_or_else(|| panic!("{native} is not listed: {sessions}"))["id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// What a store's ledger holds, split: every entry a source's read wrote (its
/// records, documents and generation ends), and the metadata batches.
fn ledger_of(dir: &Path) -> (Vec<String>, Vec<String>) {
    let mut read = Vec::new();
    let mut meta = Vec::new();
    for entry in rosetta_capture::scan_ledger(dir).unwrap().entries {
        match entry {
            rosetta_capture::LedgerEntry::Meta { payload, .. } => meta.push(payload),
            other => read.push(format!("{other:?}")),
        }
    }
    (read, meta)
}

/// Read frames of one session's socket until a mutation holds `token`. The
/// line is appended once the socket holds its snapshot, so the row can only
/// reach it as a live mutation.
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
    let deadline = tokio::time::Instant::now() + CEILING;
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
        if frame["frame"] == "timeline_snapshot"
            && let Some(append) = append.take()
        {
            append();
        }
        seen.push(frame["frame"].clone());
    }
}

fn deliver(daemon: &support::stores::Daemon, session: &str, file: &Path, token: &str) -> String {
    tokio::runtime::Runtime::new().unwrap().block_on(delivered(
        &daemon.origin,
        session,
        token,
        || {
            rosetta_bench_corpus::claude_code::append_assistant_line(file, token).unwrap();
        },
    ))
}

/// The store serves the chosen session alone and goes live with the other's
/// transcript unreadable; the roll call says the runtime is not enabled (a
/// chosen take-in is never whole consent); and a restart reads nothing new:
/// no record, document or generation joins the store's ledger.
#[test]
fn a_store_taking_in_one_session_of_its_own_folder_serves_it_alone_and_restarts_reading_nothing() {
    if superuser() {
        eprintln!("skipped: a superuser reads a file of mode 000");
        return;
    }
    let (home, other) = chosen_home();
    let _locked = Locked::new(other);

    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "the store is live", every_store_live);
    assert_eq!(
        listed_natives(&daemon),
        [BASIC_SESSION],
        "{}",
        daemon.stderr()
    );
    let runtimes = daemon.get("/api/runtimes");
    let rows = runtimes["runtimes"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{runtimes}");
    assert_eq!(rows[0]["enabled"], false, "{runtimes}");
    let stderr = daemon.stderr();
    assert!(!stderr.contains("Permission denied"), "{stderr}");
    assert!(
        !stderr.contains("did not match their content"),
        "nothing picked by name was refused: {stderr}"
    );
    assert!(daemon.interrupt().success());

    let store = home.store("alpha");
    assert_eq!(
        projection_native_sessions(&store.join("store.db")),
        [BASIC_SESSION]
    );
    let runtimes = projection_runtimes(&store.join("store.db"));
    assert!(!runtimes[0].1, "{runtimes:?}");
    let ledger = store.join("store.ledger/claude-code");
    let (read, meta) = ledger_of(&ledger);
    assert!(!read.is_empty());

    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "the store is live again", every_store_live);
    assert_eq!(listed_natives(&daemon), [BASIC_SESSION]);
    assert!(daemon.interrupt().success());
    // Nothing was read: no record, document or generation was added. A warm
    // start writes its inventory's metadata batch, as a store that reads its
    // whole folder does; it names nothing of the other session.
    let (read_after, meta_after) = ledger_of(&ledger);
    assert!(
        read_after == read,
        "a restart with nothing new read a source"
    );
    assert!(meta_after.len() <= meta.len() + 1, "{}", meta_after.len());
    for batch in &meta_after {
        assert!(!batch.contains(TOOL_SESSION), "{batch}");
    }
}

/// A warm start under a selection keeps delivering the chosen session: a
/// line appended while the daemon was down is read by the start, and a
/// reader holding the session open receives the next line as it lands.
#[test]
fn a_warm_start_under_a_selection_reads_the_chosen_sessions_new_lines_and_delivers_them() {
    if superuser() {
        eprintln!("skipped: a superuser reads a file of mode 000");
        return;
    }
    let (home, other) = chosen_home();
    let _locked = Locked::new(other);
    succeeded(&home.serve_once(&[]));

    let chosen = transcript(&home.home.join(".claude"), BASIC_SESSION);
    let offline = "a-line-written-while-the-daemon-was-down";
    rosetta_bench_corpus::claude_code::append_assistant_line(&chosen, offline).unwrap();

    let daemon = home.spawn(&[]);
    let session = session_id(&daemon, BASIC_SESSION);
    let live = "a-line-written-while-a-reader-holds-the-session";
    let frame = deliver(&daemon, &session, &chosen, live);
    assert!(frame.contains(&session), "{frame}");
    daemon.wait_for(
        &format!("/api/sessions/{session}/timeline"),
        "the offline line is served",
        |timeline| timeline.to_string().contains(offline),
    );
    daemon.wait_for("/api/stores", "the store is live", every_store_live);
    assert_eq!(
        listed_natives(&daemon),
        [BASIC_SESSION],
        "{}",
        daemon.stderr()
    );
    assert!(!daemon.stderr().contains("Permission denied"));
}

/// The disk-progressive engine (a store whose projection a metadata-only
/// start left incomplete) reads under the same selection: its first start
/// lists the chosen session alone, the next builds it without opening the
/// other's transcript, and a line of the chosen session reaches its reader.
#[test]
fn the_disk_progressive_engine_reads_under_the_selection_too() {
    if superuser() {
        eprintln!("skipped: a superuser reads a file of mode 000");
        return;
    }
    let (home, other) = chosen_home();
    let _locked = Locked::new(other);

    let mut metadata = home.spawn(&["--stop-after-meta"]);
    let deadline = std::time::Instant::now() + CEILING;
    while !metadata
        .stdout()
        .iter()
        .any(|line| line.starts_with("metadata ready"))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "no metadata ready line; stderr:\n{}",
            metadata.stderr()
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(listed_natives(&metadata), [BASIC_SESSION]);
    assert!(metadata.interrupt().success());
    assert!(home.store("alpha").join("store.db").is_file());

    let daemon = home.spawn(&["--slice-budget", "4096"]);
    daemon.wait_for("/api/stores", "the store is live", every_store_live);
    assert_eq!(
        listed_natives(&daemon),
        [BASIC_SESSION],
        "{}",
        daemon.stderr()
    );
    let session = session_id(&daemon, BASIC_SESSION);
    let chosen = transcript(&home.home.join(".claude"), BASIC_SESSION);
    let frame = deliver(
        &daemon,
        &session,
        &chosen,
        "a-line-after-a-disk-progressive-build",
    );
    assert!(frame.contains(&session), "{frame}");
    let stderr = daemon.stderr();
    assert!(!stderr.contains("Permission denied"), "{stderr}");
    assert!(daemon.interrupt().success());
    assert_eq!(
        projection_native_sessions(&home.store("alpha").join("store.db")),
        [BASIC_SESSION]
    );
}
