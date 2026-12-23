//! A reload of the record while the daemon serves (`POST
//! /api/enrollment/reload`), end to end: the real binary over ground-truth
//! fixture trees, its HTTP surface and its store folders as the witness. Each
//! test names the rule it holds.

mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;
use support::stores::{
    BASIC_SESSION, Home, TOOL_SESSION, append_picture_and_long_text, generated_ids,
    meta_frames_until, post_with_late_body, projection_native_sessions, request, status_of,
    store_members, succeeded, transcript,
};

const RELOAD: &str = "/api/enrollment/reload?wait_ms=2000";
const RELOAD_LONG: &str = "/api/enrollment/reload?wait_ms=10000";

fn row<'a>(stores: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
    stores["stores"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
}

fn live(stores: &serde_json::Value, names: &[&str]) -> bool {
    names
        .iter()
        .all(|name| row(stores, name).is_some_and(|row| row["state"] == "live"))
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

fn store_natives(daemon: &support::stores::Daemon, name: &str) -> Vec<String> {
    let page = daemon.get(&format!("/api/stores/{name}/sessions"));
    let mut natives: Vec<String> = page["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["native_session_id"].as_str().unwrap().to_string())
        .collect();
    natives.sort();
    natives
}

fn change(answer: &serde_json::Value, name: &str) -> String {
    answer["stores"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .unwrap_or_else(|| panic!("no change for {name}: {answer}"))["change"]
        .as_str()
        .unwrap()
        .to_string()
}

fn sorted(mut natives: Vec<&str>) -> Vec<String> {
    natives.sort_unstable();
    natives.into_iter().map(str::to_string).collect()
}

/// The bytes of every file under `dir`.
fn bytes_under(dir: &Path) -> u64 {
    let mut total = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            total += bytes_under(&entry.path());
        } else if kind.is_file() {
            total += entry.metadata().unwrap().len();
        }
    }
    total
}

fn taking(root: &Path, sessions: &[&str]) -> serde_json::Value {
    json!({ "kind": "claude-code", "root": root, "include": { "sessions": sessions } })
}

/// A session added to a source while the daemon serves is listed
/// within the wait, with no restart of the daemon, and a restart afterwards
/// lists the same sessions. (That the restart reads nothing again is the
/// case below.)
#[test]
fn a_session_added_while_running_is_listed_at_once_and_a_restart_lists_the_same() {
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    home.write_record(json!([{ "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION])] }]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "alpha live", |stores| {
        live(stores, &["alpha"])
    });
    assert_eq!(natives(&daemon.get("/api/sessions")), [BASIC_SESSION]);

    home.write_record(json!([
        { "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION, TOOL_SESSION])] },
    ]));
    let started = Instant::now();
    let (status, answer) = daemon.post(RELOAD, &json!({}));
    let took = started.elapsed();
    assert_eq!(status, 200, "{answer}");
    eprintln!("the reload answered in {} ms", took.as_millis());
    assert!(took < Duration::from_secs(2), "{took:?}: {answer}");
    assert_eq!(change(&answer, "alpha"), "updated", "{answer}");
    let selected = answer["selected"].as_array().unwrap();
    assert_eq!(selected.len(), 1, "{answer}");
    assert_eq!(selected[0]["native_session_id"], TOOL_SESSION);
    assert_eq!(selected[0]["store"], "alpha");
    assert_eq!(selected[0]["state"], "listed", "{answer}");
    assert_eq!(answer["removed_sessions"], 0);
    assert_eq!(
        natives(&daemon.get("/api/sessions")),
        sorted(vec![BASIC_SESSION, TOOL_SESSION])
    );
    let status = daemon.interrupt();
    assert!(status.success(), "{status:?}");

    // A restart afterwards lists the same sessions.
    succeeded(&home.serve_once(&[]));
    assert_eq!(
        projection_native_sessions(&home.store("alpha").join("store.db")),
        sorted(vec![BASIC_SESSION, TOOL_SESSION])
    );
}

/// The second half of the case above: the restart after a reload reads nothing again (the
/// store's ledger keeps its byte count).
#[test]
fn a_restart_after_a_reload_reads_nothing_again() {
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    home.write_record(json!([{ "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION])] }]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "alpha live", |stores| {
        live(stores, &["alpha"])
    });
    home.write_record(json!([
        { "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION, TOOL_SESSION])] },
    ]));
    let (status, answer) = daemon.post(RELOAD, &json!({}));
    assert_eq!(status, 200, "{answer}");
    let status = daemon.interrupt();
    assert!(status.success(), "{status:?}");
    let ledger = home.store("alpha").join("store.ledger");
    let before = bytes_under(&ledger);
    succeeded(&home.serve_once(&[]));
    assert_eq!(
        bytes_under(&ledger),
        before,
        "a warm start read a source again"
    );
}

/// The control of the case above: a store that takes chosen sessions from
/// its first start reads nothing again at a warm start, the first one
/// included (its build leaves the head of the metadata it journaled, and the
/// warm skim differs from the build's only in the sessions' progress).
#[test]
fn a_store_of_chosen_sessions_reads_nothing_again_at_a_warm_start() {
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION, TOOL_SESSION])] },
    ]));
    succeeded(&home.serve_once(&[]));
    let ledger = home.store("alpha").join("store.ledger");
    let built = bytes_under(&ledger);
    succeeded(&home.serve_once(&[]));
    let once = bytes_under(&ledger);
    succeeded(&home.serve_once(&[]));
    assert_eq!(
        (once, bytes_under(&ledger)),
        (built, built),
        "a warm start read a source again"
    );
}

/// A move: a session the record takes from one store to another is listed by
/// the gaining store first, then purged from the one that lost it; it is never
/// listed twice, and every read of it answers throughout.
#[test]
fn a_session_that_moves_is_copied_then_purged_and_every_read_answers_throughout() {
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION, TOOL_SESSION])] },
        { "name": "beta", "sources": [taking(&root, &[])] },
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "both live", |stores| {
        live(stores, &["alpha", "beta"])
    });
    let listed = daemon.get("/api/sessions");
    let id = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["native_session_id"] == TOOL_SESSION)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        store_natives(&daemon, "alpha"),
        sorted(vec![BASIC_SESSION, TOOL_SESSION])
    );

    // Reads of the moving session, all through the reload.
    let reading = Arc::new(AtomicBool::new(true));
    let (reads, misses) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let reader = std::thread::spawn({
        let (origin, reading, reads, misses) = (
            daemon.origin.clone(),
            reading.clone(),
            reads.clone(),
            misses.clone(),
        );
        let path = format!("/api/sessions/{id}/timeline");
        let begun = Instant::now();
        move || {
            while reading.load(Ordering::SeqCst) {
                let (status, body) = request(&origin, "GET", &path, None);
                reads.fetch_add(1, Ordering::SeqCst);
                if status != 200 {
                    let n = misses.fetch_add(1, Ordering::SeqCst);
                    if n == 0 || n == 10 {
                        let (_, a) = request(&origin, "GET", "/api/stores/alpha/sessions", None);
                        let (_, b) = request(&origin, "GET", "/api/sessions", None);
                        eprintln!(
                            "miss {n} at {} ms: {status} {body}\nalpha owns: {a}\nlisted: {b}",
                            begun.elapsed().as_millis()
                        );
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    });
    home.write_record(json!([
        { "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION])] },
        { "name": "beta", "sources": [taking(&root, &[TOOL_SESSION])] },
    ]));
    let posted = Instant::now();
    let (status, answer) = daemon.post(RELOAD_LONG, &json!({}));
    eprintln!(
        "the move's reload answered in {} ms",
        posted.elapsed().as_millis()
    );
    std::thread::sleep(Duration::from_millis(300));
    reading.store(false, Ordering::SeqCst);
    reader.join().unwrap();
    assert_eq!(status, 200, "{answer}");
    assert_eq!(change(&answer, "alpha"), "updated", "{answer}");
    assert_eq!(change(&answer, "beta"), "updated", "{answer}");
    assert_eq!(answer["removed_sessions"], 1, "{answer}");
    assert!(reads.load(Ordering::SeqCst) > 0);
    assert_eq!(
        misses.load(Ordering::SeqCst),
        0,
        "a read of the moving session failed"
    );

    assert_eq!(store_natives(&daemon, "alpha"), [BASIC_SESSION]);
    assert_eq!(store_natives(&daemon, "beta"), [TOOL_SESSION]);
    let listed = daemon.get("/api/sessions");
    assert_eq!(
        natives(&listed),
        sorted(vec![BASIC_SESSION, TOOL_SESSION]),
        "{listed}"
    );
    assert_eq!(
        projection_native_sessions(&home.store("alpha").join("store.db")),
        [BASIC_SESSION]
    );
    drop(daemon);
}

/// A reload answers its client however its request crosses: a body that
/// comes after the request's head (the route takes nothing from it) is read
/// before the answer, so the daemon never closes the connection with part of
/// the request unread, which resets it and can lose the answer. Each round
/// moves a session, there and back, the body a moment behind the head.
#[test]
fn a_reload_whose_body_comes_after_its_head_is_answered_not_reset() {
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    let record = |alpha: &[&str], beta: &[&str]| {
        json!([
            { "name": "alpha", "sources": [taking(&root, alpha)] },
            { "name": "beta", "sources": [taking(&root, beta)] },
        ])
    };
    home.write_record(record(&[BASIC_SESSION, TOOL_SESSION], &[]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "both live", |stores| {
        live(stores, &["alpha", "beta"])
    });
    for round in 0..4 {
        let (alpha, beta) = if round % 2 == 0 {
            (&[BASIC_SESSION][..], &[TOOL_SESSION][..])
        } else {
            (&[BASIC_SESSION, TOOL_SESSION][..], &[][..])
        };
        home.write_record(record(alpha, beta));
        let answered = post_with_late_body(&daemon.origin, RELOAD_LONG, Duration::from_millis(20));
        assert!(matches!(answered, Ok(200)), "round {round}: {answered:?}");
        let owner = if round % 2 == 0 { "beta" } else { "alpha" };
        assert!(
            store_natives(&daemon, owner).contains(&TOOL_SESSION.to_string()),
            "round {round}: {owner} does not hold the session"
        );
    }
    drop(daemon);
}

/// Nothing is purged without a move: when a store's whole-root neighbour is
/// deleted, the store keeps the session it took by name, and the deleted
/// store's sessions go with it.
#[test]
fn a_store_keeps_what_it_took_when_its_whole_root_neighbour_is_deleted() {
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    let alpha = json!({ "name": "alpha", "sources": [taking(&root, &[TOOL_SESSION])] });
    home.write_record(json!([
        alpha.clone(),
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": root }] },
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "both live", |stores| {
        live(stores, &["alpha", "beta"])
    });
    assert_eq!(store_natives(&daemon, "alpha"), [TOOL_SESSION]);

    home.write_record_deleting(json!([alpha]), &["beta"]);
    let (status, answer) = daemon.post(RELOAD, &json!({}));
    assert_eq!(status, 200, "{answer}");
    // alpha's pass changes (its root is no longer read whole beside it), so
    // its engine starts again; what it holds stays.
    assert_eq!(change(&answer, "alpha"), "updated", "{answer}");
    assert_eq!(change(&answer, "beta"), "deleted", "{answer}");
    assert_eq!(answer["removed_sessions"], 0);
    assert!(!home.store("beta").exists());
    assert_eq!(store_natives(&daemon, "alpha"), [TOOL_SESSION]);
    assert_eq!(natives(&daemon.get("/api/sessions")), [TOOL_SESSION]);
    drop(daemon);
}

/// A session whose agent file is gone cannot be copied, so it never moves: it
/// stays in the store that holds it, readable, and is answered `pending` where
/// the record now names it.
#[test]
fn a_session_whose_file_is_gone_never_moves_and_stays_readable() {
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION, TOOL_SESSION])] },
        { "name": "beta", "sources": [taking(&root, &[])] },
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "both live", |stores| {
        live(stores, &["alpha", "beta"])
    });
    std::fs::remove_file(transcript(&root, TOOL_SESSION)).unwrap();

    home.write_record(json!([
        { "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION])] },
        { "name": "beta", "sources": [taking(&root, &[TOOL_SESSION])] },
    ]));
    let (status, answer) = daemon.post(RELOAD, &json!({}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["removed_sessions"], 0, "{answer}");
    assert_eq!(answer["selected"][0]["state"], "pending", "{answer}");
    assert_eq!(
        store_natives(&daemon, "alpha"),
        sorted(vec![BASIC_SESSION, TOOL_SESSION])
    );
    let listed = daemon.get("/api/sessions");
    let id = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["native_session_id"] == TOOL_SESSION)
        .unwrap_or_else(|| panic!("{listed}"))["id"]
        .as_str()
        .unwrap()
        .to_string();
    let timeline = daemon.get(&format!("/api/sessions/{id}/timeline"));
    assert!(
        timeline["entries"]
            .as_array()
            .is_some_and(|entries| !entries.is_empty())
    );
    drop(daemon);
}

/// A store added while running starts and is listed; one the record then
/// leaves out without deleting it is retired, its folder served read-only.
#[test]
fn a_store_added_while_running_starts_and_one_left_out_is_retired() {
    let home = Home::new();
    let a = home.root("a", &["basic-chat"]);
    let b = home.root("b", &["tool-use"]);
    let alpha = json!({ "name": "alpha", "sources": [{ "kind": "claude-code", "root": a }] });
    home.write_record(json!([alpha.clone()]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "alpha live", |stores| {
        live(stores, &["alpha"])
    });

    home.write_record(json!([
        alpha.clone(),
        { "name": "gamma", "sources": [{ "kind": "claude-code", "root": b }] },
    ]));
    let (status, answer) = daemon.post(RELOAD_LONG, &json!({}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(change(&answer, "gamma"), "added", "{answer}");
    daemon.wait_for("/api/stores", "gamma live", |stores| {
        live(stores, &["alpha", "gamma"])
    });
    daemon.wait_for("/api/sessions", "gamma's session listed", |listed| {
        natives(listed).len() == 2
    });

    home.write_record(json!([alpha]));
    let (status, answer) = daemon.post(RELOAD, &json!({}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(change(&answer, "gamma"), "retired", "{answer}");
    let stores = daemon.get("/api/stores");
    assert_eq!(
        row(&stores, "gamma").unwrap()["state"],
        "retired",
        "{stores}"
    );
    assert_eq!(row(&stores, "gamma").unwrap()["named"], false, "{stores}");
    assert_eq!(
        natives(&daemon.get("/api/sessions")),
        sorted(vec![BASIC_SESSION, TOOL_SESSION])
    );
    assert!(home.store("gamma").join("store.db").is_file());
    drop(daemon);
}

/// What the sessions of a store used comes at once when it starts, with no
/// session named: a meta reader hears that any of them may have moved, and
/// what it asks then holds them all. Both a store that is built and one that
/// was built before say so.
#[test]
fn a_store_that_starts_while_running_says_that_usage_moved() {
    let home = Home::new();
    let a = home.root("a", &["basic-chat"]);
    let b = home.root("b", &["tool-use"]);
    let alpha = json!({ "name": "alpha", "sources": [{ "kind": "claude-code", "root": a }] });
    let gamma = json!({ "name": "gamma", "sources": [{ "kind": "claude-code", "root": b }] });
    home.write_record(json!([alpha.clone()]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "alpha live", |stores| {
        live(stores, &["alpha"])
    });
    let started = |what: &str| {
        home.write_record(json!([alpha.clone(), gamma.clone()]));
        let origin = daemon.origin.clone();
        let reload = move || {
            let (status, answer) = request(&origin, "POST", RELOAD_LONG, Some(&json!({})));
            assert_eq!(status, 200, "{answer}");
        };
        meta_frames_until(&daemon.origin, reload, |seen| {
            seen.iter().any(|frame| {
                frame["mutation"]["type"] == "usage_moved"
                    && frame["mutation"]["root_session_id"].is_null()
            })
        });
        let spend = daemon.get("/api/spend?since_ms=0");
        assert_eq!(spend["truncated"], false, "{what}: {spend}");
        let sessions = spend["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 2, "{what}: {spend}");
        for session in sessions {
            assert!(
                session["total"]["tokens"]["output"].as_i64().unwrap() > 0,
                "{what}: {spend}"
            );
        }
    };
    started("built");

    home.write_record(json!([alpha.clone()]));
    let (status, answer) = daemon.post(RELOAD, &json!({}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(change(&answer, "gamma"), "retired", "{answer}");
    started("joined again");
}

/// A record that does not stand is refused whole (400) and nothing changes;
/// a record of format 1 at a daemon of stores is the other known format (409).
#[test]
fn a_reload_of_a_bad_record_changes_nothing() {
    let home = Home::new();
    let a = home.root("a", &["basic-chat"]);
    home.write_record(
        json!([{ "name": "alpha", "sources": [{ "kind": "claude-code", "root": a }] }]),
    );
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "alpha live", |stores| {
        live(stores, &["alpha"])
    });
    home.write_record(json!([{ "name": "Alpha!", "sources": [] }]));
    let (status, body) = daemon.post(RELOAD, &json!({}));
    assert_eq!(status, 400, "{body}");
    home.write_record_text(r#"{"format": 1, "runtimes": []}"#);
    let (status, body) = daemon.post(RELOAD, &json!({}));
    assert_eq!(status, 409, "{body}");
    let stores = daemon.get("/api/stores");
    assert!(live(&stores, &["alpha"]), "{stores}");
    assert_eq!(natives(&daemon.get("/api/sessions")), [BASIC_SESSION]);
    drop(daemon);
}

/// Whether `/api/stores` calls store `name` canonical.
fn canonical(stores: &serde_json::Value, name: &str) -> bool {
    row(stores, name).is_some_and(|row| row["canonical_ready"] == true)
}

/// What a reader saw of one store in one round: its row on `/api/stores`,
/// then its entry among `/api/status`'s stores (`None` when it had none),
/// read after the row.
#[derive(Debug)]
struct Seen {
    state: String,
    canonical: bool,
    /// The sessions the row counted.
    sessions: u64,
    status_canonical: Option<bool>,
}

/// A reader of one store's row on both routes, every few milliseconds, until
/// it is stopped.
struct Watch {
    going: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<Vec<Seen>>,
}

impl Watch {
    fn start(origin: &str, store: &str) -> Self {
        let going = Arc::new(AtomicBool::new(true));
        let thread = std::thread::spawn({
            let (origin, store, going) = (origin.to_string(), store.to_string(), going.clone());
            move || {
                let mut seen = Vec::new();
                while going.load(Ordering::SeqCst) {
                    let (_, stores) = request(&origin, "GET", "/api/stores", None);
                    let (_, status) = request(&origin, "GET", "/api/status", None);
                    if let Some(row) = row(&stores, &store) {
                        let status_canonical = status["daemon"]["stores"]
                            .as_array()
                            .and_then(|rows| rows.iter().find(|row| row["name"] == store))
                            .and_then(|row| row["canonical_ready"].as_bool());
                        seen.push(Seen {
                            state: row["state"].as_str().unwrap_or_default().to_string(),
                            canonical: row["canonical_ready"] == true,
                            sessions: row["sessions"].as_u64().unwrap_or_default(),
                            status_canonical,
                        });
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                seen
            }
        });
        Self { going, thread }
    }

    fn stop(self) -> Vec<Seen> {
        self.going.store(false, Ordering::SeqCst);
        self.thread.join().unwrap()
    }
}

/// A reload that widens what a source of a live store takes in leaves the
/// store live and not canonical, on both routes, until its engine has read
/// what the reload added; then it is canonical again, and lists it. The
/// engine takes the new selection in while it runs and its answer settles
/// the mark, so the mark stands only as long as that reading lasts. The new
/// selection therefore names every session of a generated root (60
/// sessions, 6,000 lines), whose reading outlasts many rounds of the
/// watcher: one small session can be read within a single round, and then
/// no row is met inside the mark. A reload that only narrows leaves the
/// store canonical throughout. (A second store makes `/api/status` answer
/// per store.)
#[test]
fn a_store_a_reload_widens_is_not_canonical_until_its_inventory_ends() {
    use rosetta_bench_corpus::{Agent, CorpusSpec, generate};
    let home = Home::new();
    let root = home.path().join("roots/many");
    std::fs::create_dir_all(&root).unwrap();
    generate(&CorpusSpec::new(Agent::ClaudeCode, 60, 6_000, 5), &root).unwrap();
    let ids = generated_ids(&root);
    let other = home.root("other", &["tool-use"]);
    let gamma = json!({ "name": "gamma", "sources": [{ "kind": "claude-code", "root": other }] });
    let alpha = |sessions: &[String]| {
        json!({ "name": "alpha", "sources": [
            { "kind": "claude-code", "root": root, "include": { "sessions": sessions } },
        ] })
    };
    home.write_record(json!([alpha(&ids[..1]), gamma.clone()]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "both live, alpha canonical", |stores| {
        live(stores, &["alpha", "gamma"]) && canonical(stores, "alpha")
    });
    // Past its inventory, alpha's engine takes a new selection in its live
    // loop; before, a reload would start it again.
    daemon.wait_for("/api/status", "alpha's engine reads live", |status| {
        status["daemon"]["stores"].as_array().is_some_and(|rows| {
            rows.iter().any(|row| {
                row["name"] == "alpha"
                    && row["phase"] == "live"
                    && !row["metadata_ready_at"].is_null()
            })
        })
    });

    let watch = Watch::start(&daemon.origin, "alpha");
    home.write_record(json!([alpha(&ids), gamma.clone()]));
    let asked = Instant::now();
    let (status, answer) = daemon.post(RELOAD_LONG, &json!({}));
    let took = asked.elapsed();
    assert_eq!(status, 200, "{answer}");
    assert_eq!(change(&answer, "alpha"), "updated", "{answer}");
    daemon.wait_for("/api/stores", "alpha canonical again", |stores| {
        canonical(stores, "alpha")
    });
    std::thread::sleep(Duration::from_millis(100));
    let seen = watch.stop();
    eprintln!(
        "the reload answered in {} ms; alpha's row was not canonical in {} of {} rounds",
        took.as_millis(),
        seen.iter().filter(|seen| !seen.canonical).count(),
        seen.len()
    );
    let owed = seen.iter().position(|seen| !seen.canonical);
    assert!(
        owed.is_some(),
        "/api/stores never said alpha was not canonical: {seen:?}"
    );
    assert!(
        seen.iter().any(|seen| seen.status_canonical == Some(false)),
        "/api/status did not follow: {seen:?}"
    );
    // The mark is settled once, by an engine that has read what the reload
    // added: from the first row that was not canonical, a row that says
    // canonical counts every session the record names.
    assert!(
        seen[owed.unwrap()..]
            .iter()
            .all(|seen| !seen.canonical || seen.sessions == ids.len() as u64),
        "/api/stores said alpha was canonical before it listed what the reload added: {seen:?}"
    );
    assert!(
        seen.iter().all(|seen| seen.state == "live"),
        "alpha left live: {seen:?}"
    );
    let status = daemon.get("/api/status");
    assert_eq!(status["canonical_ready"], true, "{status}");
    assert_eq!(store_natives(&daemon, "alpha"), ids);

    // Narrowed: alpha keeps what it holds (no store takes the other
    // sessions) and stays canonical while it takes its new selection in.
    let watch = Watch::start(&daemon.origin, "alpha");
    home.write_record(json!([alpha(&ids[..1]), gamma]));
    let (status, answer) = daemon.post(RELOAD_LONG, &json!({}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(change(&answer, "alpha"), "updated", "{answer}");
    std::thread::sleep(Duration::from_millis(500));
    let seen = watch.stop();
    assert!(!seen.is_empty());
    assert!(
        seen.iter()
            .all(|seen| seen.canonical && seen.status_canonical != Some(false)),
        "a narrowing reload took alpha's canonical flag: {seen:?}"
    );
    assert!(seen.iter().all(|seen| seen.state == "live"), "{seen:?}");
    drop(daemon);
}

/// A reload that adds a source over another root to a live store: the store
/// is not canonical, on both routes, until that source's inventory under the
/// new record has finished, and then lists its session. It stays `live`
/// throughout, though the first reading of a runtime it never read is a
/// backfill, as it is at a start.
#[test]
fn a_source_a_reload_adds_keeps_its_store_not_canonical_until_its_inventory_ends() {
    let home = Home::new();
    let a = home.root("a", &["basic-chat"]);
    let b = home.root("b", &["tool-use"]);
    let other = home.root("other", &["tool-use"]);
    let gamma = json!({ "name": "gamma", "sources": [{ "kind": "claude-code", "root": other }] });
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code", "root": a }] },
        gamma.clone(),
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "both live, alpha canonical", |stores| {
        live(stores, &["alpha", "gamma"]) && canonical(stores, "alpha")
    });

    let watch = Watch::start(&daemon.origin, "alpha");
    home.write_record(json!([
        { "name": "alpha", "sources": [
            { "kind": "claude-code", "root": a },
            { "kind": "claude-code", "root": b },
        ] },
        gamma,
    ]));
    let (status, answer) = daemon.post(RELOAD_LONG, &json!({}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(change(&answer, "alpha"), "updated", "{answer}");
    daemon.wait_for("/api/stores", "alpha live and canonical again", |stores| {
        live(stores, &["alpha"]) && canonical(stores, "alpha")
    });
    daemon.wait_for(
        "/api/stores/alpha/sessions",
        "the added source's session",
        |page| natives(page) == sorted(vec![BASIC_SESSION, TOOL_SESSION]),
    );
    std::thread::sleep(Duration::from_millis(100));
    let seen = watch.stop();
    assert!(
        seen.iter().any(|seen| !seen.canonical),
        "/api/stores never said alpha was not canonical: {seen:?}"
    );
    assert!(
        seen.iter().any(|seen| seen.status_canonical == Some(false)),
        "/api/status did not follow: {seen:?}"
    );
    assert!(
        seen.iter().all(|seen| seen.state == "live"),
        "alpha left live: {seen:?}"
    );
    drop(daemon);
}

/// The same with a daemon of ONE store: its `/api/status` says what its row
/// says. While the row is not canonical, neither is the status, and the row
/// stays `live` though the added root's first reading (300 sessions here)
/// is a backfill.
#[test]
fn a_daemon_of_one_store_says_on_its_status_what_its_row_says_after_a_reload() {
    use rosetta_bench_corpus::{Agent, CorpusSpec, generate};
    let home = Home::new();
    let a = home.root("a", &["basic-chat"]);
    let b = home.path().join("roots/b");
    std::fs::create_dir_all(&b).unwrap();
    generate(&CorpusSpec::new(Agent::ClaudeCode, 300, 3000, 7), &b).unwrap();
    home.write_record(
        json!([{ "name": "alpha", "sources": [{ "kind": "claude-code", "root": a }] }]),
    );
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "alpha live and canonical", |stores| {
        live(stores, &["alpha"]) && canonical(stores, "alpha")
    });
    let going = Arc::new(AtomicBool::new(true));
    let watch = std::thread::spawn({
        let (origin, going) = (daemon.origin.clone(), going.clone());
        move || {
            let mut seen = Vec::new();
            while going.load(Ordering::SeqCst) {
                // The status first: once it says canonical, the row (read
                // after) says so too, the mark being settled for good.
                let (_, status) = request(&origin, "GET", "/api/status", None);
                let (_, stores) = request(&origin, "GET", "/api/stores", None);
                if let Some(row) = row(&stores, "alpha") {
                    seen.push((
                        row["state"].as_str().unwrap_or_default().to_string(),
                        row["canonical_ready"] == true,
                        status["canonical_ready"] == true,
                    ));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            seen
        }
    });
    home.write_record(json!([{ "name": "alpha", "sources": [
        { "kind": "claude-code", "root": a },
        { "kind": "claude-code", "root": b },
    ] }]));
    let (status, answer) = daemon.post(RELOAD_LONG, &json!({}));
    assert_eq!(status, 200, "{answer}");
    daemon.wait_for("/api/stores", "alpha live and canonical again", |stores| {
        live(stores, &["alpha"]) && canonical(stores, "alpha")
    });
    std::thread::sleep(Duration::from_millis(100));
    going.store(false, Ordering::SeqCst);
    let seen = watch.join().unwrap();
    assert!(
        seen.iter().any(|(_, stores, _)| !stores),
        "the row never said alpha was not canonical: {seen:?}"
    );
    // From the sample after the first whose row is not canonical (the
    // reload's mark stands by then), the status never says canonical while
    // the row does not. That first sample may have read the status just
    // before the reload set its mark, and the row just after.
    let owed = seen.iter().position(|(_, stores, _)| !stores).unwrap();
    assert!(
        seen[owed + 1..]
            .iter()
            .all(|(_, stores, status)| *stores || !status),
        "/api/status said canonical while the row did not: {seen:?}"
    );
    assert!(
        seen.iter().all(|(state, ..)| state == "live"),
        "alpha left live: {seen:?}"
    );
    assert_eq!(daemon.get("/api/status")["canonical_ready"], true);
    drop(daemon);
}

/// A clear by generation is one reload: the record names the new generation
/// in `stores` and the old one in `delete` over the same root. The new store
/// starts and lists what it takes in, the old one is deleted with its
/// folder, and the answer says both.
#[test]
fn a_clear_by_generation_is_one_reload() {
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    home.write_record(json!([
        { "name": "keep", "sources": [taking(&root, &[BASIC_SESSION, TOOL_SESSION])] },
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "keep live", |stores| live(stores, &["keep"]));
    home.write_record_deleting(
        json!([{ "name": "keep-g2", "sources": [taking(&root, &[BASIC_SESSION])] }]),
        &["keep"],
    );
    let (status, answer) = daemon.post(RELOAD_LONG, &json!({}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(change(&answer, "keep-g2"), "added", "{answer}");
    assert_eq!(change(&answer, "keep"), "deleted", "{answer}");
    assert_eq!(answer["selected"][0]["state"], "listed", "{answer}");
    let mut folders: Vec<String> = std::fs::read_dir(home.stores_root())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    folders.sort();
    assert_eq!(folders, ["keep-g2"]);
    assert_eq!(natives(&daemon.get("/api/sessions")), [BASIC_SESSION]);
    let status = daemon.interrupt();
    assert!(status.success(), "{status:?}");
}

/// A session newly named by id that no file under the root carries is
/// answered `absent`, and the reload does not wait out its wait for it: the
/// store's engine took the new selection in while it ran and found no such
/// session. The session it does carry is listed.
#[test]
fn a_named_session_no_file_carries_is_absent_and_the_reload_answers_at_once() {
    const NO_FILE: &str = "00000000-0000-4000-8000-00000000dead";
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    home.write_record(json!([{ "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION])] }]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "alpha live", |stores| {
        live(stores, &["alpha"])
    });
    home.write_record(json!([
        { "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION, TOOL_SESSION, NO_FILE])] },
    ]));
    let started = Instant::now();
    let (status, answer) = daemon.post(RELOAD_LONG, &json!({}));
    let took = started.elapsed();
    assert_eq!(status, 200, "{answer}");
    assert!(took < Duration::from_secs(5), "{took:?}: {answer}");
    let state = |native: &str| {
        answer["selected"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["native_session_id"] == native)
            .unwrap_or_else(|| panic!("{native} not answered: {answer}"))["state"]
            .clone()
    };
    assert_eq!(state(TOOL_SESSION), "listed", "{answer}");
    assert_eq!(state(NO_FILE), "absent", "{answer}");
    assert_eq!(
        natives(&daemon.get("/api/sessions")),
        sorted(vec![BASIC_SESSION, TOOL_SESSION])
    );
    let status = daemon.interrupt();
    assert!(status.success(), "{status:?}");
}

/// The other half of the case above: a store that starts again under the new
/// record (here its source's label changed, so its engine cannot take the
/// selection in while it runs) has no engine to say what it found when the
/// reload answers, so a newly named id that no file carries is answered
/// `pending`, never `absent`. The session it does carry is listed once the
/// store has read under the new record.
#[test]
fn a_named_session_no_file_carries_is_pending_when_its_store_starts_again() {
    const NO_FILE: &str = "00000000-0000-4000-8000-00000000dead";
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    home.write_record(json!([{ "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION])] }]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "alpha live", |stores| {
        live(stores, &["alpha"])
    });
    let mut relabelled = taking(&root, &[BASIC_SESSION, TOOL_SESSION, NO_FILE]);
    relabelled["label"] = json!("work");
    home.write_record(json!([{ "name": "alpha", "sources": [relabelled] }]));
    let (status, answer) = daemon.post(RELOAD, &json!({}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(change(&answer, "alpha"), "updated", "{answer}");
    let no_file = answer["selected"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["native_session_id"] == NO_FILE)
        .unwrap_or_else(|| panic!("{NO_FILE} not answered: {answer}"));
    assert_eq!(no_file["state"], "pending", "{answer}");
    daemon.wait_for("/api/sessions", "both listed", |listed| {
        natives(listed) == sorted(vec![BASIC_SESSION, TOOL_SESSION])
    });
    let status = daemon.interrupt();
    assert!(status.success(), "{status:?}");
}

/// A reload that narrows a store and one that widens it back to what it
/// already holds read nothing new: the store's ledger keeps its byte count
/// across both, and across the start after them: the narrowed admission's
/// metadata is a part of what the ledger last journaled, and the widened
/// one is that again.
#[test]
fn a_reload_that_reads_nothing_new_writes_nothing_to_the_ledger() {
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    let both =
        json!([{ "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION, TOOL_SESSION])] }]);
    home.write_record(both.clone());
    let ledger = home.store("alpha").join("store.ledger");
    succeeded(&home.serve_once(&[]));
    let settled = bytes_under(&ledger);

    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "alpha live", |stores| {
        live(stores, &["alpha"])
    });
    home.write_record(json!([{ "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION])] }]));
    let (status, answer) = daemon.post(RELOAD_LONG, &json!({}));
    assert_eq!(status, 200, "{answer}");
    home.write_record(both);
    let (status, answer) = daemon.post(RELOAD_LONG, &json!({}));
    assert_eq!(status, 200, "{answer}");
    daemon.wait_for("/api/stores", "alpha live and canonical", |stores| {
        live(stores, &["alpha"]) && canonical(stores, "alpha")
    });
    let status = daemon.interrupt();
    assert!(status.success(), "{status:?}");
    assert_eq!(
        bytes_under(&ledger),
        settled,
        "a reload wrote to the ledger"
    );
    succeeded(&home.serve_once(&[]));
    assert_eq!(
        bytes_under(&ledger),
        settled,
        "the start after it wrote to the ledger"
    );
}

/// A session that moves is counted once in its project's heatmap and usage
/// after the purge, exactly as before the move: the store that lost it keeps
/// none of its usage, and its engine's own record of usage owners went with
/// that engine.
#[test]
fn a_moved_session_is_counted_once_in_its_projects_heatmap_and_usage() {
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION, TOOL_SESSION])] },
        { "name": "beta", "sources": [taking(&root, &[])] },
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "both live", |stores| {
        live(stores, &["alpha", "beta"])
    });
    let listed = daemon.get("/api/sessions");
    let project = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["native_session_id"] == TOOL_SESSION)
        .and_then(|row| row["project_id"].as_str())
        .unwrap_or_else(|| panic!("no project for the moving session: {listed}"))
        .to_string();
    let heatmap = format!("/api/projects/{project}/heatmap");
    let usage = format!("/api/projects/{project}/usage");
    let (heatmap_before, usage_before) = (daemon.get(&heatmap), daemon.get(&usage));
    assert!(
        heatmap_before["days"]
            .as_array()
            .is_some_and(|days| !days.is_empty()),
        "{heatmap_before}"
    );
    assert!(
        usage_before["models"]
            .as_array()
            .is_some_and(|models| !models.is_empty()),
        "{usage_before}"
    );

    home.write_record(json!([
        { "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION])] },
        { "name": "beta", "sources": [taking(&root, &[TOOL_SESSION])] },
    ]));
    let (status, answer) = daemon.post(RELOAD_LONG, &json!({}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["removed_sessions"], 1, "{answer}");
    assert_eq!(store_natives(&daemon, "beta"), [TOOL_SESSION]);
    assert_eq!(daemon.get(&heatmap), heatmap_before, "the heatmap moved");
    assert_eq!(daemon.get(&usage), usage_before, "the usage moved");
    drop(daemon);
}

/// A session that moves leaves no member behind in the store that lost it:
/// once the purge has run, its picture and its long text are swept from that
/// store's folder, and the store that holds the session now serves them by
/// address. What the store that stays holds of its own is kept.
#[test]
fn a_session_that_moves_leaves_no_member_in_the_store_that_lost_it() {
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    append_picture_and_long_text(&transcript(&root, TOOL_SESSION));
    home.write_record(json!([
        { "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION, TOOL_SESSION])] },
        { "name": "beta", "sources": [taking(&root, &[])] },
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "both live", |stores| {
        live(stores, &["alpha", "beta"])
    });
    let moving = store_members(&home.store("alpha"));
    assert!(
        moving.iter().any(|name| name.ends_with(".png"))
            && moving.iter().any(|name| name.ends_with(".txt")),
        "the moving session's members: {moving:?}"
    );
    assert!(store_members(&home.store("beta")).is_empty());

    home.write_record(json!([
        { "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION])] },
        { "name": "beta", "sources": [taking(&root, &[TOOL_SESSION])] },
    ]));
    let (status, answer) = daemon.post(RELOAD_LONG, &json!({}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["removed_sessions"], 1, "{answer}");
    let left = store_members(&home.store("alpha"));
    assert!(
        moving.iter().all(|name| !left.contains(name)),
        "the store that lost the session keeps {left:?}"
    );
    assert_eq!(store_members(&home.store("beta")), moving);
    for name in &moving {
        let status = status_of(&daemon.origin, &format!("/api/assets/{name}"));
        assert_eq!(
            status, 200,
            "{name} is not served from the store that holds it"
        );
    }
    let listed = daemon.get("/api/sessions");
    assert_eq!(
        natives(&listed),
        sorted(vec![BASIC_SESSION, TOOL_SESSION]),
        "{listed}"
    );
    drop(daemon);
}

/// The rosetta id of `native` as `/api/sessions` lists it.
fn listed_id(daemon: &support::stores::Daemon, native: &str) -> String {
    let listed = daemon.get("/api/sessions");
    listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["native_session_id"] == native)
        .unwrap_or_else(|| panic!("{native} is not listed: {listed}"))["id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// A move whose gaining store lists the session only after the reload's wait
/// is purged from the store that lost it by the next reload, against the
/// record the move was made under, before that reload applies its own: so a
/// clear of the gaining store leaves nothing of the session listed, read or
/// on disk in the store that lost it.
#[test]
fn a_move_listed_after_its_wait_is_purged_before_the_next_reload_clears_its_store() {
    let home = Home::new();
    let r = home.root("r", &["basic-chat", "tool-use"]);
    let take = |name: &str, ids: &[&str]| json!({ "name": name, "sources": [taking(&r, ids)] });
    home.write_record(json!([take("alpha", &[BASIC_SESSION, TOOL_SESSION])]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "alpha holds two", |stores| {
        row(stores, "alpha").is_some_and(|row| {
            row["state"] == "live" && row["canonical_ready"] == true && row["sessions"] == 2
        })
    });
    let tool = listed_id(&daemon, TOOL_SESSION);

    // The tool session moves to a new store; the answer does not wait.
    home.write_record(json!([
        take("beta", &[TOOL_SESSION]),
        take("alpha", &[BASIC_SESSION])
    ]));
    let (status, moved) = daemon.post("/api/enrollment/reload?wait_ms=0", &json!({}));
    assert_eq!(status, 200, "{moved}");
    daemon.wait_for("/api/stores", "beta lists the session", |stores| {
        row(stores, "beta").is_some_and(|row| {
            row["state"] == "live" && row["canonical_ready"] == true && row["sessions"] == 1
        })
    });
    let alpha_db = home.store("alpha").join("store.db");

    // The person clears the store the session moved to.
    home.write_record_deleting(json!([take("alpha", &[BASIC_SESSION])]), &["beta"]);
    let (status, cleared) = daemon.post(RELOAD, &json!({}));
    assert_eq!(status, 200, "{cleared}");
    assert_eq!(change(&cleared, "beta"), "deleted", "{cleared}");
    assert_eq!(
        projection_native_sessions(&alpha_db),
        [BASIC_SESSION],
        "the store that lost the move still holds it"
    );
    assert!(
        !daemon.session_ids().contains(&tool),
        "{}",
        daemon.get("/api/sessions")
    );
    assert_eq!(
        status_of(&daemon.origin, &format!("/api/sessions/{tool}/timeline")),
        404
    );
    drop(daemon);
}

/// A move the gaining store has not listed when that store is cleared is no
/// move: nothing else holds the session (here its file is gone, so the store
/// it moved to can never read it), so the store that lost it keeps it, listed
/// and readable. Nothing is purged without a move.
#[test]
fn a_move_not_listed_when_its_store_is_cleared_leaves_the_session_where_it_was() {
    let home = Home::new();
    let r = home.root("r", &["basic-chat", "tool-use"]);
    let take = |name: &str, ids: &[&str]| json!({ "name": name, "sources": [taking(&r, ids)] });
    home.write_record(json!([take("alpha", &[BASIC_SESSION, TOOL_SESSION])]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "alpha holds two", |stores| {
        row(stores, "alpha").is_some_and(|row| row["state"] == "live" && row["sessions"] == 2)
    });
    let tool = listed_id(&daemon, TOOL_SESSION);
    std::fs::remove_file(transcript(&r, TOOL_SESSION)).unwrap();

    home.write_record(json!([
        take("beta", &[TOOL_SESSION]),
        take("alpha", &[BASIC_SESSION])
    ]));
    let (status, moved) = daemon.post(RELOAD, &json!({}));
    assert_eq!(status, 200, "{moved}");
    daemon.wait_for("/api/stores", "beta live", |stores| live(stores, &["beta"]));

    home.write_record_deleting(json!([take("alpha", &[BASIC_SESSION])]), &["beta"]);
    let (status, cleared) = daemon.post(RELOAD, &json!({}));
    assert_eq!(status, 200, "{cleared}");
    assert_eq!(change(&cleared, "beta"), "deleted", "{cleared}");
    assert_eq!(cleared["removed_sessions"], 0, "{cleared}");
    assert!(daemon.session_ids().contains(&tool));
    assert_eq!(
        status_of(&daemon.origin, &format!("/api/sessions/{tool}/timeline")),
        200
    );
    drop(daemon);
}

/// A session that moved to a new store and was listed there after the
/// reload's wait, whose agent file is then gone, is given BACK to the store
/// that still holds it by the record that clears the new store. Under that
/// record nothing moved, so nothing is purged: the session stays where it
/// was, listed and readable. Purging it there before the clear would lose it
/// from every store, since nothing can copy it any more.
#[test]
fn a_session_given_back_to_its_store_when_the_store_it_moved_to_is_cleared_stays() {
    let home = Home::new();
    let r = home.root("r", &["basic-chat", "tool-use"]);
    let take = |name: &str, ids: &[&str]| json!({ "name": name, "sources": [taking(&r, ids)] });
    home.write_record(json!([take("alpha", &[BASIC_SESSION, TOOL_SESSION])]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "alpha holds two", |stores| {
        row(stores, "alpha").is_some_and(|row| {
            row["state"] == "live" && row["canonical_ready"] == true && row["sessions"] == 2
        })
    });
    let tool = listed_id(&daemon, TOOL_SESSION);
    let alpha_db = home.store("alpha").join("store.db");

    // The tool session moves to a new store; the answer does not wait.
    home.write_record(json!([
        take("beta", &[TOOL_SESSION]),
        take("alpha", &[BASIC_SESSION])
    ]));
    let (status, moved) = daemon.post("/api/enrollment/reload?wait_ms=0", &json!({}));
    assert_eq!(status, 200, "{moved}");
    daemon.wait_for("/api/stores", "beta lists the session", |stores| {
        row(stores, "beta").is_some_and(|row| {
            row["state"] == "live" && row["canonical_ready"] == true && row["sessions"] == 1
        })
    });
    assert!(
        projection_native_sessions(&alpha_db).contains(&TOOL_SESSION.to_string()),
        "the move was purged within its own reload; this case needs it held"
    );
    std::fs::remove_file(transcript(&r, TOOL_SESSION)).unwrap();

    // One record gives the session back to alpha and clears beta.
    home.write_record_deleting(
        json!([take("alpha", &[BASIC_SESSION, TOOL_SESSION])]),
        &["beta"],
    );
    let (status, cleared) = daemon.post(RELOAD, &json!({}));
    assert_eq!(status, 200, "{cleared}");
    assert_eq!(change(&cleared, "beta"), "deleted", "{cleared}");
    assert_eq!(cleared["removed_sessions"], 0, "{cleared}");
    assert_eq!(
        sorted(
            projection_native_sessions(&alpha_db)
                .iter()
                .map(String::as_str)
                .collect()
        ),
        sorted(vec![BASIC_SESSION, TOOL_SESSION]),
        "alpha lost the session it was given back"
    );
    assert!(
        daemon.session_ids().contains(&tool),
        "{}",
        daemon.get("/api/sessions")
    );
    assert_eq!(
        status_of(&daemon.origin, &format!("/api/sessions/{tool}/timeline")),
        200
    );
    drop(daemon);
}

/// Once the LAST store is deleted the daemon answers as one of no store:
/// search is ready and finds nothing, the library is empty, a session of the
/// deleted store answers 404, and the status carries no block of the deleted
/// store's engine, on this build's schema.
#[test]
fn the_last_store_deleted_answers_as_a_daemon_of_no_store() {
    let home = Home::new();
    let root = home.root("a", &["tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code", "root": root }] },
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "alpha live and canonical", |stores| {
        live_and_canonical(stores, "alpha")
    });
    let tool = listed_id(&daemon, TOOL_SESSION);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (status, body) = request(&daemon.origin, "GET", "/api/search?q=echo", None);
        if status == 200 && body["hits"].as_array().is_some_and(|hits| !hits.is_empty()) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no hit before the delete: {status} {body}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let before = status_once_canonical(&daemon);
    assert_eq!(before["canonical_ready"], true, "{before}");

    home.write_record_deleting(json!([]), &["alpha"]);
    let (status, answer) = daemon.post(RELOAD, &json!({}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(change(&answer, "alpha"), "deleted", "{answer}");
    let stores = daemon.get("/api/stores");
    assert!(row(&stores, "alpha").is_none(), "{stores}");

    let (status, search) = request(&daemon.origin, "GET", "/api/search?q=echo", None);
    assert_eq!(status, 200, "{search}");
    assert_eq!(search["hits"].as_array().map(Vec::len), Some(0), "{search}");
    let (status, library) = request(&daemon.origin, "GET", "/api/artifacts", None);
    assert_eq!(status, 200, "{library}");
    assert_eq!(
        library["entries"].as_array().map(Vec::len),
        Some(0),
        "{library}"
    );
    assert!(before["daemon"].is_object(), "{before}");
    for path in [
        format!("/api/sessions/{tool}/timeline"),
        format!("/api/sessions/{tool}/turns"),
    ] {
        assert_eq!(status_of(&daemon.origin, &path), 404, "{path}");
    }
    let (status, after) = request(&daemon.origin, "GET", "/api/status", None);
    assert_eq!(status, 200, "{after}");
    assert!(
        after["daemon"].is_null(),
        "the deleted engine's block: {after}"
    );
    assert_eq!(after["schema_version"], before["schema_version"], "{after}");
    assert_eq!(after["canonical_ready"], true, "{after}");
    assert_ne!(after["search"]["readiness"], "failed", "{after}");
    assert!(daemon.session_ids().is_empty());
    drop(daemon);
}

fn live_and_canonical(stores: &serde_json::Value, name: &str) -> bool {
    row(stores, name).is_some_and(|row| row["state"] == "live" && row["canonical_ready"] == true)
}

/// `/api/status` once it reads canonical, or the last one read within 20 s.
fn status_once_canonical(daemon: &support::stores::Daemon) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let status = daemon.get("/api/status");
        if status["canonical_ready"] == true || Instant::now() > deadline {
            return status;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A reload that leaves the daemon ONE store answers `/api/status` from that
/// store as it is now, never from the store the daemon was built with: after a
/// clear by generation of a lone store, the store that serves is canonical, on
/// the build's schema, its search not failed, its engine's block the daemon's.
#[test]
fn a_lone_store_cleared_by_generation_answers_its_status_from_the_store_that_serves() {
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    home.write_record(json!([
        { "name": "keep", "sources": [taking(&root, &[BASIC_SESSION, TOOL_SESSION])] },
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "keep live and canonical", |stores| {
        live_and_canonical(stores, "keep")
    });
    let before = daemon.get("/api/status");
    home.write_record_deleting(
        json!([{ "name": "keep-g2", "sources": [taking(&root, &[TOOL_SESSION])] }]),
        &["keep"],
    );
    let (status, answer) = daemon.post(RELOAD, &json!({}));
    assert_eq!(status, 200, "{answer}");
    daemon.wait_for("/api/stores", "keep-g2 live and canonical", |stores| {
        live_and_canonical(stores, "keep-g2") && row(stores, "keep").is_none()
    });
    let after = status_once_canonical(&daemon);
    assert_eq!(after["canonical_ready"], true, "{after}");
    assert_eq!(
        after["schema_version"],
        rosetta_store::schema::SCHEMA_VERSION,
        "{after}"
    );
    assert_ne!(after["search"]["readiness"], "failed", "{after}");
    assert_ne!(
        after["daemon"]["started_at"], before["daemon"]["started_at"],
        "the daemon block is the deleted store's engine: {after}"
    );
    drop(daemon);
}

/// The same when the FIRST of two stores is deleted and one is left.
#[test]
fn the_store_left_when_the_first_is_deleted_answers_its_status() {
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION])] },
        { "name": "beta", "sources": [taking(&root, &[TOOL_SESSION])] },
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "both live and canonical", |stores| {
        live_and_canonical(stores, "alpha") && live_and_canonical(stores, "beta")
    });
    home.write_record_deleting(
        json!([{ "name": "beta", "sources": [taking(&root, &[TOOL_SESSION])] }]),
        &["alpha"],
    );
    let (status, answer) = daemon.post(RELOAD, &json!({}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(change(&answer, "alpha"), "deleted", "{answer}");
    let after = status_once_canonical(&daemon);
    assert_eq!(after["canonical_ready"], true, "{after}");
    assert_eq!(
        after["schema_version"],
        rosetta_store::schema::SCHEMA_VERSION,
        "{after}"
    );
    assert_ne!(after["search"]["readiness"], "failed", "{after}");
    drop(daemon);
}

/// After a reload starts the engine of a lone store again (a root added), the
/// daemon block of `/api/status` is the engine that serves now: it reads both
/// roots.
#[test]
fn a_lone_store_restarted_by_a_reload_reports_its_new_engine_on_its_status() {
    let home = Home::new();
    let a = home.root("a", &["basic-chat"]);
    let b = home.root("b", &["tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code", "root": a }] },
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "alpha live and canonical", |stores| {
        live_and_canonical(stores, "alpha")
    });
    home.write_record(json!([{ "name": "alpha", "sources": [
        { "kind": "claude-code", "root": a },
        { "kind": "claude-code", "root": b },
    ] }]));
    let (status, answer) = daemon.post(RELOAD, &json!({}));
    assert_eq!(status, 200, "{answer}");
    daemon.wait_for("/api/stores", "alpha live and canonical again", |stores| {
        live_and_canonical(stores, "alpha")
    });
    let after = daemon.wait_for(
        "/api/status",
        "the daemon block reads two runtimes",
        |status| {
            status["daemon"]["runtimes"].as_array().map_or(0, Vec::len) == 2
                || status["canonical_ready"] == true
        },
    );
    let after = if after["daemon"]["runtimes"].as_array().map_or(0, Vec::len) == 2 {
        after
    } else {
        std::thread::sleep(Duration::from_millis(1500));
        daemon.get("/api/status")
    };
    assert_eq!(
        after["daemon"]["runtimes"].as_array().map_or(0, Vec::len),
        2,
        "{after}"
    );
    drop(daemon);
}

/// `/api/search?q=echo` once it has a hit, or the last answer within 20 s:
/// its status and its hit count.
fn search_echo(daemon: &support::stores::Daemon) -> (u16, usize, serde_json::Value) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (status, body) = request(&daemon.origin, "GET", "/api/search?q=echo", None);
        let hits = body["hits"].as_array().map_or(0, Vec::len);
        if (status == 200 && hits > 0) || Instant::now() > deadline {
            return (status, hits, body);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// What a lone store answers beside its status, from the store the set holds
/// now: search, a project's heatmap and the library.
fn assert_reads_the_store_that_serves(daemon: &support::stores::Daemon) {
    let (status, hits, body) = search_echo(daemon);
    assert_eq!((status, hits > 0), (200, true), "{body}");
    let projects = daemon.get("/api/projects");
    let project = projects["projects"][0]["id"].as_str().unwrap().to_string();
    let (status, body) = request(
        &daemon.origin,
        "GET",
        &format!("/api/projects/{project}/heatmap"),
        None,
    );
    assert_eq!(status, 200, "{body}");
    let (status, body) = request(&daemon.origin, "GET", "/api/artifacts", None);
    assert_eq!(status, 200, "{body}");
}

/// A reload that leaves the daemon ONE store answers search, the aggregates
/// and the library from that store as it is now: after the first of two
/// stores is deleted, and after a lone store is cleared by generation.
#[test]
fn a_lone_store_left_by_a_reload_answers_search_aggregates_and_the_library() {
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [taking(&root, &[BASIC_SESSION])] },
        { "name": "beta", "sources": [taking(&root, &[TOOL_SESSION])] },
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "both live and canonical", |stores| {
        live_and_canonical(stores, "alpha") && live_and_canonical(stores, "beta")
    });
    assert_reads_the_store_that_serves(&daemon);

    // The first of two deleted.
    home.write_record_deleting(
        json!([{ "name": "beta", "sources": [taking(&root, &[TOOL_SESSION])] }]),
        &["alpha"],
    );
    let (status, answer) = daemon.post(RELOAD, &json!({}));
    assert_eq!(status, 200, "{answer}");
    daemon.wait_for("/api/stores", "beta alone, live and canonical", |stores| {
        live_and_canonical(stores, "beta") && row(stores, "alpha").is_none()
    });
    assert_reads_the_store_that_serves(&daemon);

    // The lone store cleared by generation.
    home.write_record_deleting(
        json!([{ "name": "beta-g2", "sources": [taking(&root, &[TOOL_SESSION])] }]),
        &["beta"],
    );
    let (status, answer) = daemon.post(RELOAD, &json!({}));
    assert_eq!(status, 200, "{answer}");
    daemon.wait_for(
        "/api/stores",
        "beta-g2 alone, live and canonical",
        |stores| live_and_canonical(stores, "beta-g2") && row(stores, "beta").is_none(),
    );
    assert_reads_the_store_that_serves(&daemon);
    drop(daemon);
}
