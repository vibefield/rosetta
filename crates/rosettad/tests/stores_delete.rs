//! Deleting one store of a daemon of several, end to end: the real binary
//! over ground-truth fixture trees, its HTTP surface, its meta socket and its
//! store folders as the witness. Each test names the rule it holds.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;
use support::stores::{
    BASIC_SESSION, Home, TOOL_SESSION, append_picture_and_long_text, post_with_late_body, request,
    status_of, store_members, succeeded, transcript,
};

fn row<'a>(stores: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
    stores["stores"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
}

fn names(stores: &serde_json::Value) -> Vec<String> {
    stores["stores"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["name"].as_str().unwrap().to_string())
        .collect()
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

fn session_id(listed: &serde_json::Value, native: &str) -> String {
    listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["native_session_id"] == native)
        .unwrap_or_else(|| panic!("no session {native}: {listed}"))["id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Every folder under `<db>.stores`, dot folders included.
fn folders(home: &Home) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(home.stores_root())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn two_stores(home: &Home) -> (serde_json::Value, serde_json::Value) {
    let a = home.root("a", &["basic-chat"]);
    let b = home.root("b", &["tool-use"]);
    let alpha = json!({ "name": "alpha", "sources": [{ "kind": "claude-code", "root": a }] });
    let beta = json!({ "name": "beta", "sources": [{ "kind": "claude-code", "root": b }] });
    home.write_record(json!([alpha.clone(), beta.clone()]));
    (alpha, beta)
}

/// The frames a meta socket reads from its snapshot on, while `act` runs once
/// the first snapshot is in: up to and including the next snapshot after a
/// resync.
async fn meta_frames_across(
    origin: &str,
    act: impl FnOnce() + Send + 'static,
) -> Vec<serde_json::Value> {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    let address = origin.strip_prefix("http://").unwrap();
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/ws/meta"))
        .await
        .unwrap();
    let mut seen: Vec<serde_json::Value> = Vec::new();
    let mut act = Some(act);
    let mut acting = None;
    let deadline = tokio::time::Instant::now() + support::stores::CEILING;
    loop {
        let message = tokio::time::timeout_at(deadline, socket.next())
            .await
            .unwrap_or_else(|_| panic!("no snapshot after a resync; frames: {seen:?}"));
        let Some(Ok(Message::Text(text))) = message else {
            if matches!(message, Some(Ok(Message::Ping(_) | Message::Pong(_)))) {
                continue;
            }
            panic!("the socket ended; frames: {seen:?}");
        };
        let frame: serde_json::Value = serde_json::from_str(text.as_str()).unwrap();
        let snapshot = frame["frame"] == "meta_snapshot";
        seen.push(frame);
        let resynced = seen.iter().any(|frame| frame["frame"] == "resync");
        if snapshot && resynced {
            if let Some(acting) = acting.take() {
                let _ = acting.await;
            }
            return seen;
        }
        if snapshot && let Some(act) = act.take() {
            acting = Some(tokio::task::spawn_blocking(act));
        }
    }
}

/// A store deleted while the daemon serves: the answer
/// comes at once, its folder is gone with nothing left beside it, its sessions
/// and its own address answer 404, the other store reads on, a meta reader
/// sees a resync and then a snapshot carrying the library value without the
/// deleted store, and nothing of it comes back at the next start.
#[test]
fn a_store_deleted_while_running_leaves_nothing_and_the_other_store_reads_on() {
    let home = Home::new();
    let (alpha, _) = two_stores(&home);
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "both stores live", |stores| {
        ["alpha", "beta"]
            .iter()
            .all(|name| row(stores, name).is_some_and(|row| row["state"] == "live"))
    });
    let listed = daemon.get("/api/sessions");
    assert_eq!(natives(&listed), [TOOL_SESSION, BASIC_SESSION]);
    let gone = session_id(&listed, TOOL_SESSION);
    let kept = session_id(&listed, BASIC_SESSION);
    let library_before = daemon.get("/api/status")["artifacts_revision"].clone();
    // The record no longer names beta, then the door deletes it, while a meta
    // reader is open.
    home.write_record(json!([alpha]));
    let origin = daemon.origin.clone();
    let answer = std::sync::Arc::new(std::sync::Mutex::new(None));
    let took = std::sync::Arc::new(std::sync::Mutex::new(Duration::ZERO));
    let frames = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(meta_frames_across(&daemon.origin, {
            let (answer, took) = (answer.clone(), took.clone());
            move || {
                let started = Instant::now();
                let reply = request(&origin, "POST", "/api/stores/beta/delete", Some(&json!({})));
                *took.lock().unwrap() = started.elapsed();
                *answer.lock().unwrap() = Some(reply);
            }
        }));
    let (status, answer) = answer.lock().unwrap().take().unwrap();
    let took = *took.lock().unwrap();
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["deleted"], "beta", "{answer}");
    assert_eq!(answer["sessions"], 1, "{answer}");
    assert_eq!(answer["removed"], true, "{answer}");
    eprintln!("the delete answered in {} ms", took.as_millis());
    assert!(took < Duration::from_secs(2), "{took:?}");

    // Nothing of it is on disk.
    assert!(!home.store("beta").exists());
    assert_eq!(folders(&home), ["alpha"]);
    // Nothing of it is listed or served.
    let stores = daemon.get("/api/stores");
    assert_eq!(names(&stores), ["alpha"], "{stores}");
    assert_eq!(natives(&daemon.get("/api/sessions")), [BASIC_SESSION]);
    let origin = &daemon.origin;
    let (status, _) = request(
        origin,
        "GET",
        &format!("/api/sessions/{gone}/timeline"),
        None,
    );
    assert_eq!(status, 404);
    let (status, _) = request(origin, "GET", "/api/stores/beta/sessions", None);
    assert_eq!(status, 404);
    // The other store reads on.
    let timeline = daemon.get(&format!("/api/sessions/{kept}/timeline"));
    assert!(
        timeline["entries"]
            .as_array()
            .is_some_and(|entries| !entries.is_empty()),
        "{timeline}"
    );
    // The meta reader: a snapshot, a resync, then a snapshot whose library
    // value is the one the daemon now answers, and moved.
    let kinds: Vec<&str> = frames
        .iter()
        .map(|frame| frame["frame"].as_str().unwrap())
        .collect();
    let resync = kinds.iter().position(|kind| *kind == "resync").unwrap();
    assert_eq!(kinds.last(), Some(&"meta_snapshot"), "{kinds:?}");
    assert!(resync > 0, "{kinds:?}");
    let library_after = daemon.get("/api/status")["artifacts_revision"].clone();
    assert_eq!(frames.last().unwrap()["artifacts_revision"], library_after);
    assert_ne!(library_after, library_before);

    let status = daemon.interrupt();
    assert!(status.success(), "{status:?}");
    // The next start: alpha alone, and no folder of beta.
    let daemon = home.spawn(&[]);
    assert_eq!(names(&daemon.get("/api/stores")), ["alpha"]);
    assert_eq!(natives(&daemon.get("/api/sessions")), [BASIC_SESSION]);
    assert_eq!(folders(&home), ["alpha"]);
    drop(daemon);
}

/// The last store of a daemon deleted: the daemon goes on serving (it can be
/// read and can take a reload), and stops on its signal.
#[test]
fn a_daemon_whose_last_store_is_deleted_serves_on_until_it_is_stopped() {
    let home = Home::new();
    let root = home.root("b", &["tool-use"]);
    home.write_record(json!([
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": root }] },
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "beta live", |stores| {
        row(stores, "beta").is_some_and(|row| row["state"] == "live")
    });
    home.write_record(json!([]));
    let (status, answer) = daemon.post("/api/stores/beta/delete", &json!({}));
    assert_eq!(status, 200, "{answer}");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(names(&daemon.get("/api/stores")), Vec::<String>::new());
    assert_eq!(natives(&daemon.get("/api/sessions")), Vec::<String>::new());
    let status = daemon.interrupt();
    assert!(status.success(), "{status:?}");
}

/// The last store deleted by the door: a session it held answers 404 on every
/// per-session read, and search, the library and the aggregates answer 200
/// with nothing, never an error naming the deleted folder.
#[test]
fn the_last_store_deleted_by_the_door_answers_its_sessions_404_and_the_rest_empty() {
    let home = Home::new();
    let root = home.root("b", &["tool-use"]);
    home.write_record(json!([
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": root }] },
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "beta live and canonical", |stores| {
        row(stores, "beta")
            .is_some_and(|row| row["state"] == "live" && row["canonical_ready"] == true)
    });
    let tool = session_id(&daemon.get("/api/sessions"), TOOL_SESSION);
    home.write_record(json!([]));
    let (status, answer) = daemon.post("/api/stores/beta/delete", &json!({}));
    assert_eq!(status, 200, "{answer}");
    let mut wrong = Vec::new();
    for (path, want) in [
        (format!("/api/sessions/{tool}/timeline"), 404),
        (format!("/api/sessions/{tool}/turns"), 404),
        (format!("/api/sessions/{tool}/turns/outline"), 404),
        ("/api/search?q=the".to_string(), 200),
        ("/api/artifacts".to_string(), 200),
        ("/api/pricing".to_string(), 200),
    ] {
        let (got, body) = request(&daemon.origin, "GET", &path, None);
        if got != want {
            wrong.push(format!("{path}: {got} (want {want}) {body}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    let status = daemon.get("/api/status");
    assert!(
        status["daemon"].is_null(),
        "the deleted engine's block: {status}"
    );
    let status = daemon.interrupt();
    assert!(status.success(), "{status:?}");
}

/// The last store deleted while its first build still reads into memory: a
/// session that was readable mid-build answers 404 after the delete. The
/// daemon's state keeps no reader of the deleted store's projection, so its
/// memory generation goes with its engine and its handle.
#[test]
fn the_last_store_deleted_during_its_first_build_serves_nothing_of_it() {
    use rosetta_bench_corpus::{Agent, CorpusSpec, generate};
    let home = Home::new();
    let small = home.root("small", &["tool-use"]);
    let big = home.path().join("roots/big");
    std::fs::create_dir_all(&big).unwrap();
    generate(&CorpusSpec::new(Agent::ClaudeCode, 2000, 30_000, 17), &big).unwrap();
    home.write_record(json!([
        { "name": "beta", "sources": [
            { "kind": "claude-code", "root": small },
            { "kind": "claude-code", "root": big },
        ] },
    ]));
    let daemon = home.spawn(&[]);
    // The tool session readable while beta still builds.
    let deadline = Instant::now() + Duration::from_secs(300);
    let tool = loop {
        let stores = daemon.get("/api/stores");
        let state = row(&stores, "beta").map(|row| row["state"].clone());
        assert_ne!(
            state,
            Some(json!("live")),
            "beta's first build ended before its tool session was read mid-build"
        );
        let listed = daemon.get("/api/sessions");
        let id = listed["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["native_session_id"] == TOOL_SESSION)
            .map(|row| row["id"].as_str().unwrap().to_string());
        if let Some(id) = id {
            let (got, body) = request(
                &daemon.origin,
                "GET",
                &format!("/api/sessions/{id}/timeline"),
                None,
            );
            let entries = body["entries"].as_array().map_or(0, Vec::len);
            if got == 200 && entries > 0 && daemon.get("/api/status")["canonical_ready"] != true {
                break id;
            }
        }
        assert!(Instant::now() < deadline, "never readable mid-build");
        std::thread::sleep(Duration::from_millis(100));
    };
    home.write_record_deleting(json!([]), &["beta"]);
    let (status, answer) = daemon.post("/api/enrollment/reload?wait_ms=2000", &json!({}));
    assert_eq!(status, 200, "{answer}");
    assert!(names(&daemon.get("/api/stores")).is_empty());
    for path in [
        format!("/api/sessions/{tool}/timeline"),
        format!("/api/sessions/{tool}/turns"),
    ] {
        let (got, body) = request(&daemon.origin, "GET", &path, None);
        assert_eq!(
            got, 404,
            "a session of the deleted store is served: {path} {body}"
        );
    }
    drop(daemon);
}

/// The door's refusals: a store the record on disk still names (409), the
/// home store (400), a name no store has (404). Each changes nothing.
#[test]
fn the_door_refuses_a_store_the_record_names_the_home_store_and_an_unknown_name() {
    let home = Home::new();
    two_stores(&home);
    let daemon = home.spawn(&[]);
    let origin = &daemon.origin;
    let (status, body) = request(origin, "POST", "/api/stores/beta/delete", Some(&json!({})));
    assert_eq!(status, 409, "{body}");
    let (status, body) = request(origin, "POST", "/api/stores/_home/delete", Some(&json!({})));
    assert_eq!(status, 400, "{body}");
    let (status, body) = request(origin, "POST", "/api/stores/gamma/delete", Some(&json!({})));
    assert_eq!(status, 404, "{body}");
    assert_eq!(folders(&home), ["alpha", "beta"]);
    assert_eq!(names(&daemon.get("/api/stores")), ["alpha", "beta"]);
    drop(daemon);
}

/// The door answers its client however its request crosses: a body that
/// comes after the request's head (the door takes nothing from it) is read
/// before the answer, so neither a refusal nor a delete closes the connection
/// with part of the request unread, which resets it and can lose the answer.
#[test]
fn the_door_answers_a_body_that_comes_after_its_head_not_a_reset() {
    let home = Home::new();
    let (alpha, _) = two_stores(&home);
    let daemon = home.spawn(&[]);
    let gap = Duration::from_millis(100);
    let answered = post_with_late_body(&daemon.origin, "/api/stores/gamma/delete", gap);
    assert!(matches!(answered, Ok(404)), "a refusal: {answered:?}");
    daemon.wait_for("/api/stores", "beta live", |stores| {
        row(stores, "beta").is_some_and(|row| row["state"] == "live")
    });
    home.write_record(json!([alpha]));
    let answered = post_with_late_body(&daemon.origin, "/api/stores/beta/delete", gap);
    assert!(matches!(answered, Ok(200)), "the delete: {answered:?}");
    assert_eq!(names(&daemon.get("/api/stores")), ["alpha"]);
    drop(daemon);
}

/// A daemon that died before its rename finds the store in the record's
/// `delete` at its next start; one that died after it finds the renamed
/// folder. Both are gone before the first answer.
#[test]
fn a_start_deletes_what_the_record_deletes_and_what_a_delete_left_before_it_answers() {
    let home = Home::new();
    let (alpha, _) = two_stores(&home);
    succeeded(&home.serve_once(&[]));
    assert_eq!(folders(&home), ["alpha", "beta"]);
    let left = home.stores_root().join(".deleting-gamma-1764100000000");
    std::fs::create_dir_all(left.join("store.ledger")).unwrap();
    std::fs::write(left.join("store.db"), b"what a delete left").unwrap();
    home.write_record_deleting(json!([alpha]), &["beta"]);

    let daemon = home.spawn(&[]);
    let stores = daemon.get("/api/stores");
    assert_eq!(names(&stores), ["alpha"], "{stores}");
    assert_eq!(folders(&home), ["alpha"]);
    assert_eq!(natives(&daemon.get("/api/sessions")), [BASIC_SESSION]);
    drop(daemon);
}

/// A picture a second store holds answers by address and as a rendition made
/// from that store's folder; once the store is deleted both addresses answer
/// 404, and no rendition of it is left on disk (renditions live and go with
/// the store's own folder).
#[test]
fn a_deleted_stores_picture_and_its_rendition_answer_404_and_leave_nothing() {
    let home = Home::new();
    let a = home.root("a", &["basic-chat"]);
    let b = home.root("b", &["tool-use"]);
    append_picture_and_long_text(&transcript(&b, TOOL_SESSION));
    let alpha = json!({ "name": "alpha", "sources": [{ "kind": "claude-code", "root": a }] });
    let beta = json!({ "name": "beta", "sources": [{ "kind": "claude-code", "root": b }] });
    home.write_record(json!([alpha.clone(), beta]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "both stores live", |stores| {
        ["alpha", "beta"]
            .iter()
            .all(|name| row(stores, name).is_some_and(|row| row["state"] == "live"))
    });
    let picture = store_members(&home.store("beta"))
        .into_iter()
        .find(|name| name.ends_with(".png"))
        .expect("beta holds the session's picture");
    let member = format!("/api/assets/{picture}");
    let rendition = format!("{member}?image=tile");
    assert_eq!(status_of(&daemon.origin, &member), 200);
    assert_eq!(status_of(&daemon.origin, &rendition), 200);
    let digest = picture.split_once('.').unwrap().0;
    let made = std::fs::read_dir(home.store("beta").join("store.db.assets"))
        .unwrap()
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .any(|name| name.starts_with(digest) && name.contains(".image-v"));
    assert!(made, "the rendition was made in beta's own folder");

    home.write_record(json!([alpha]));
    let (status, answer) = daemon.post("/api/stores/beta/delete", &json!({}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["removed"], true, "{answer}");
    assert_eq!(status_of(&daemon.origin, &member), 404);
    assert_eq!(status_of(&daemon.origin, &rendition), 404);
    assert_eq!(folders(&home), ["alpha"]);
    drop(daemon);
}

/// A picture of `side` x `side` pixels whose bytes do not compress away, so
/// that making its renditions takes a while.
fn big_png(side: u32) -> Vec<u8> {
    let image = image::RgbImage::from_fn(side, side, |x, y| {
        let v = x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503) ^ (x * y);
        image::Rgb([v as u8, (v >> 8) as u8, (v >> 16) as u8])
    });
    let mut bytes = Vec::new();
    image
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
    bytes
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Append a large picture to the tool session's transcript at `path`.
fn append_big_picture(path: &std::path::Path) {
    let mut lines = std::fs::read_to_string(path).unwrap();
    lines.push_str(
        &json!({
            "type": "user",
            "parentUuid": "85acd8c4-dd52-415f-b562-fc3de3418ed7",
            "isSidechain": false,
            "message": {"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png",
                    "data": base64(&big_png(1200))}},
            ]},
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
    std::fs::write(path, lines).unwrap();
}

/// How long a reader's connection is silent, the daemon stopped, before the
/// reader has read all the daemon had written: several times the longest
/// the kernel holds a written byte back on a loopback connection.
#[cfg(unix)]
const SILENCE: Duration = Duration::from_secs(1);

/// Eight readers asking for `path`, something store beta answers 200 for,
/// across the delete of beta (the record is left naming `alpha` alone): the
/// bytes of answers 200 the daemon sent after the delete had answered. A
/// reader rests `pace` after each read, so that an answer larger than its
/// connection buffers is still being sent when the delete comes.
///
/// A reader cannot tell when a byte it reads was sent, only that it was sent
/// before it was read: what the daemon wrote before the delete answered
/// waits in the kernel until the reader's thread runs, so no reader's clock
/// says which came first. Instead the daemon is stopped as soon as the
/// delete's answer is in hand, and every reader reads on until its
/// connection has been silent for [`SILENCE`]: all the daemon had written by
/// then. The daemon then runs again, and whatever a reader gets of a 200 from
/// there on was sent after the delete had answered, the whole of an answer to
/// a request made after it among that.
#[cfg(unix)]
fn late_bytes_across_the_delete(
    home: &Home,
    daemon: &support::stores::Daemon,
    alpha: serde_json::Value,
    path: &str,
    pace: Duration,
) -> usize {
    use std::io::{ErrorKind, Read, Write};
    let address = daemon.origin.strip_prefix("http://").unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::new(AtomicBool::new(false));
    let silent = Arc::new(AtomicUsize::new(0));
    let late = Arc::new(AtomicUsize::new(0));
    let readers: Vec<_> = (0..8)
        .map(|_| {
            let (stop, stopped, silent, late) =
                (stop.clone(), stopped.clone(), silent.clone(), late.clone());
            let (address, path) = (address.to_string(), path.to_string());
            std::thread::spawn(move || {
                // Whether this reader has read all the stopped daemon wrote.
                let mut drained = false;
                let mut chunk = vec![0; 64 * 1024];
                while !stop.load(Ordering::SeqCst) {
                    let Ok(mut stream) = std::net::TcpStream::connect(&address) else {
                        continue;
                    };
                    stream.set_read_timeout(Some(SILENCE)).unwrap();
                    let asked = write!(
                        stream,
                        "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
                    );
                    if asked.is_err() {
                        continue;
                    }
                    // `HTTP/1.1 200`, and the bytes of this answer read once
                    // the daemon ran again.
                    let mut head = Vec::new();
                    let mut after = 0;
                    loop {
                        let was_stopped = stopped.load(Ordering::SeqCst);
                        match stream.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(read) => {
                                let more = read.min(12 - head.len());
                                head.extend_from_slice(&chunk[..more]);
                                if drained {
                                    after += read;
                                }
                                std::thread::sleep(pace);
                            }
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    ErrorKind::WouldBlock | ErrorKind::TimedOut
                                ) =>
                            {
                                if was_stopped && !drained {
                                    drained = true;
                                    silent.fetch_add(1, Ordering::SeqCst);
                                }
                                if stop.load(Ordering::SeqCst) {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    if head.len() == 12 && head.ends_with(b"200") {
                        late.fetch_add(after, Ordering::SeqCst);
                    }
                }
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(1500));
    home.write_record(json!([alpha]));
    let (status, answer) = daemon.post("/api/stores/beta/delete", &json!({}));
    daemon.signal("STOP");
    stopped.store(true, Ordering::SeqCst);
    let deadline = Instant::now() + support::stores::CEILING;
    while silent.load(Ordering::SeqCst) < readers.len() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let drained = silent.load(Ordering::SeqCst);
    daemon.signal("CONT");
    assert_eq!(status, 200, "{answer}");
    assert_eq!(
        drained,
        readers.len(),
        "a reader never read all the stopped daemon had written"
    );
    std::thread::sleep(Duration::from_millis(1500));
    stop.store(true, Ordering::SeqCst);
    for reader in readers {
        reader.join().unwrap();
    }
    late.load(Ordering::SeqCst)
}

/// Renditions of a store's picture still being made when the store is
/// deleted never bring its folder back: after the delete only the other
/// store's folder is there, the deleted store is listed no more, and nothing
/// of a rendition answered 200 is sent once the delete has answered (the
/// store's image cache takes no more work, and the renditions under way end,
/// their answers written, before its folder goes). Three rounds, eight
/// readers asking for a fresh rendition across each delete.
#[cfg(unix)]
#[test]
fn a_rendition_being_made_when_its_store_is_deleted_brings_nothing_back() {
    for round in 0..3 {
        let home = Home::new();
        let a = home.root("a", &["basic-chat"]);
        let b = home.root("b", &["tool-use"]);
        append_big_picture(&transcript(&b, TOOL_SESSION));
        let alpha = json!({ "name": "alpha", "sources": [{ "kind": "claude-code", "root": a }] });
        let beta = json!({ "name": "beta", "sources": [{ "kind": "claude-code", "root": b }] });
        home.write_record(json!([alpha.clone(), beta]));
        let daemon = home.spawn(&[]);
        daemon.wait_for("/api/stores", "both live", |stores| {
            ["alpha", "beta"]
                .iter()
                .all(|name| row(stores, name).is_some_and(|row| row["state"] == "live"))
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        let picture = loop {
            if let Some(name) = store_members(&home.store("beta"))
                .into_iter()
                .find(|name| name.ends_with(".png"))
            {
                break name;
            }
            assert!(Instant::now() < deadline, "beta never held the picture");
            std::thread::sleep(Duration::from_millis(100));
        };
        let path = format!("/api/assets/{picture}?image=full&retry=1");
        assert_eq!(status_of(&daemon.origin, &path), 200);

        let late = late_bytes_across_the_delete(&home, &daemon, alpha, &path, Duration::ZERO);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            folders(&home),
            ["alpha"],
            "round {round}: beta's folder came back: {:?}",
            store_members(&home.store("beta"))
        );
        let stores = daemon.get("/api/stores");
        assert_eq!(names(&stores), ["alpha"], "round {round}: {stores}");
        assert_eq!(
            late, 0,
            "round {round}: bytes of a rendition answered 200 were sent after the delete had answered"
        );
        drop(daemon);
    }
}

/// A `.deleting-*` folder the start cannot remove whole is said and left (it
/// is out of every list already); the daemon still starts and serves its
/// stores.
#[cfg(unix)]
#[test]
fn a_leftover_the_start_cannot_remove_does_not_keep_the_daemon_from_serving() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    let a = home.root("a", &["basic-chat"]);
    home.write_record(
        json!([{ "name": "alpha", "sources": [{ "kind": "claude-code", "root": a }] }]),
    );
    let locked = home.stores_root().join(".deleting-zeta-1").join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::write(locked.join("member.png"), b"x").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let output = home.serve_once(&[]);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "{:?}\nstderr:\n{stderr}",
        output.status
    );
    assert!(stderr.contains("the next start tries again"), "{stderr}");
    assert!(home.stores_root().join("alpha").join("store.db").is_file());
}

/// A `Read` of `picture` by the tool-use session, with its result: a second
/// block of the fixture's own tool call and of its result, so every line is
/// one the fixture already carries.
fn append_read(path: &std::path::Path, picture: &std::path::Path) {
    let text = std::fs::read_to_string(path).unwrap();
    let mut out = String::new();
    let mut seen = (false, false);
    for line in text.lines() {
        let mut value: serde_json::Value = serde_json::from_str(line).unwrap();
        if value["uuid"] == "741ae4e4-7d74-4293-859d-a8d892fd40b6" {
            value["message"]["content"].as_array_mut().unwrap().push(json!(
                {"id": "toolu_read_png", "input": {"file_path": picture}, "name": "Read", "type": "tool_use"}
            ));
            seen.0 = true;
        }
        if value["uuid"] == "54b4d4ef-7e2f-4b5c-bf99-3eac23837fca" {
            value["message"]["content"].as_array_mut().unwrap().push(json!(
                {"tool_use_id": "toolu_read_png", "type": "tool_result", "content": "read the picture", "is_error": false}
            ));
            seen.1 = true;
        }
        out.push_str(&value.to_string());
        out.push('\n');
    }
    assert_eq!(seen, (true, true), "the fixture's tool call and its result");
    std::fs::write(path, out).unwrap();
}

/// Renditions of a file a session's tool read (`/read/{n}?image=`), still
/// being made when the session's store is deleted, bring nothing of the store
/// back: its folder stays gone and unlisted, with no rendition of the picture
/// in it, and nothing of a rendition answered 200 is sent once the delete has
/// answered.
#[cfg(unix)]
#[test]
fn a_live_file_rendition_being_made_when_its_store_is_deleted_brings_nothing_back() {
    for round in 0..3 {
        let home = Home::new();
        let a = home.root("a", &["basic-chat"]);
        let b = home.root("b", &["tool-use"]);
        let picture = home.path().join("work").join("shot.png");
        std::fs::create_dir_all(picture.parent().unwrap()).unwrap();
        std::fs::write(&picture, big_png(1200)).unwrap();
        append_read(&transcript(&b, TOOL_SESSION), &picture);
        let alpha = json!({ "name": "alpha", "sources": [{ "kind": "claude-code", "root": a }] });
        let beta = json!({ "name": "beta", "sources": [{ "kind": "claude-code", "root": b }] });
        home.write_record(json!([alpha.clone(), beta]));
        let daemon = home.spawn(&[]);
        daemon.wait_for("/api/stores", "both live", |stores| {
            ["alpha", "beta"]
                .iter()
                .all(|name| row(stores, name).is_some_and(|row| row["state"] == "live"))
        });
        let sid = session_id(&daemon.get("/api/sessions"), TOOL_SESSION);
        let shown = picture.to_str().unwrap().to_string();
        let timeline = daemon.wait_for(
            &format!("/api/sessions/{sid}/timeline"),
            "the read is in the timeline",
            |page| {
                page["entries"]
                    .as_array()
                    .is_some_and(|entries| entries.iter().any(|e| e.to_string().contains(&shown)))
            },
        );
        let tid = timeline["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry.to_string().contains(&shown))
            .unwrap()["timeline_id"]
            .as_str()
            .unwrap()
            .to_string();
        let path = format!("/api/sessions/{sid}/timeline/{tid}/read/0?image=full&retry=1");
        assert_eq!(status_of(&daemon.origin, &path), 200, "{path}");

        let late = late_bytes_across_the_delete(&home, &daemon, alpha, &path, Duration::ZERO);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            folders(&home),
            ["alpha"],
            "round {round}: beta's folder came back: {:?}",
            store_members(&home.store("beta"))
        );
        let stores = daemon.get("/api/stores");
        assert_eq!(names(&stores), ["alpha"], "round {round}: {stores}");
        assert_eq!(
            late, 0,
            "round {round}: bytes of a rendition answered 200 were sent after the delete had answered"
        );
        drop(daemon);
    }
}

/// A video of `len` bytes at `clip`, and the tool-use session sending it to
/// the user by path: a tool call and its result, as the agent records them.
/// The store copies the file in as a member.
fn append_sent_video(transcript: &std::path::Path, clip: &std::path::Path, len: usize) {
    let mut video = 20_u32.to_be_bytes().to_vec();
    video.extend_from_slice(b"ftypisom");
    video.extend_from_slice(&[0, 0, 2, 0]);
    video.extend_from_slice(b"mp41");
    video.extend_from_slice(&u32::try_from(len - 20).unwrap().to_be_bytes());
    video.extend_from_slice(b"free");
    video.extend((video.len()..len).map(|index| (index % 251) as u8));
    std::fs::create_dir_all(clip.parent().unwrap()).unwrap();
    std::fs::write(clip, &video).unwrap();
    let record = |kind: &str, uuid: &str, parent: &str, message: serde_json::Value| {
        json!({
            "type": kind,
            "parentUuid": parent,
            "isSidechain": false,
            "message": message,
            "uuid": uuid,
            "timestamp": "2026-08-25T02:35:20.000Z",
            "sessionId": TOOL_SESSION,
            "version": "2.1.241",
            "cwd": "/private/tmp/rosetta-farm/tool-use/project",
            "gitBranch": "HEAD",
            "userType": "external",
        })
    };
    let sent = record(
        "assistant",
        "55555555-5555-5555-5555-555555555555",
        "85acd8c4-dd52-415f-b562-fc3de3418ed7",
        json!({"id": "response-send", "type": "message", "role": "assistant",
            "model": "claude-opus-5", "stop_reason": "tool_use",
            "content": [{"type": "tool_use", "id": "send-1", "name": "SendUserFile",
                "input": {"files": [clip], "caption": "The recording"}}]}),
    );
    let mut result = record(
        "user",
        "66666666-6666-6666-6666-666666666666",
        "55555555-5555-5555-5555-555555555555",
        json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "send-1",
            "content": "sent", "is_error": false}]}),
    );
    result["toolUseResult"] = json!({"caption": "The recording", "display": "inline",
        "attachments": [{"path": clip, "size": len, "media_type": "video/mp4",
            "isImage": false, "pathValidated": true,
            "file_uuid": "00000000-0000-4000-8000-000000000000"}]});
    let mut lines = std::fs::read_to_string(transcript).unwrap();
    for line in [sent, result] {
        lines.push_str(&line.to_string());
        lines.push('\n');
    }
    std::fs::write(transcript, lines).unwrap();
}

/// A member of a store being sent when the store is deleted is sent no
/// further: nothing of an answer 200 for it leaves the daemon once the delete
/// has answered, and nothing of the store comes back. The member is a video
/// larger than a loopback connection buffers, read by eight readers at a
/// player's pace, so each of them is in the middle of it when the delete
/// comes.
#[cfg(unix)]
#[test]
fn a_member_being_sent_when_its_store_is_deleted_is_sent_no_further() {
    for round in 0..3 {
        let home = Home::new();
        let a = home.root("a", &["basic-chat"]);
        let b = home.root("b", &["tool-use"]);
        let clip = home.path().join("work").join("recording.mp4");
        append_sent_video(&transcript(&b, TOOL_SESSION), &clip, 32 << 20);
        let alpha = json!({ "name": "alpha", "sources": [{ "kind": "claude-code", "root": a }] });
        let beta = json!({ "name": "beta", "sources": [{ "kind": "claude-code", "root": b }] });
        home.write_record(json!([alpha.clone(), beta]));
        let daemon = home.spawn(&[]);
        daemon.wait_for("/api/stores", "both live", |stores| {
            ["alpha", "beta"]
                .iter()
                .all(|name| row(stores, name).is_some_and(|row| row["state"] == "live"))
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        let video = loop {
            if let Some(name) = store_members(&home.store("beta"))
                .into_iter()
                .find(|name| name.ends_with(".mp4"))
            {
                break name;
            }
            assert!(Instant::now() < deadline, "beta never held the video");
            std::thread::sleep(Duration::from_millis(100));
        };
        let path = format!("/api/assets/{video}");
        assert_eq!(status_of(&daemon.origin, &path), 200, "{path}");

        // Each reader takes the video in over a few seconds, as a player does.
        let pace = Duration::from_millis(5);
        let late = late_bytes_across_the_delete(&home, &daemon, alpha, &path, pace);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            folders(&home),
            ["alpha"],
            "round {round}: beta's folder came back: {:?}",
            store_members(&home.store("beta"))
        );
        let stores = daemon.get("/api/stores");
        assert_eq!(names(&stores), ["alpha"], "round {round}: {stores}");
        assert_eq!(
            late, 0,
            "round {round}: bytes of a member answered 200 were sent after the delete had answered"
        );
        assert_eq!(status_of(&daemon.origin, &path), 404, "round {round}");
        drop(daemon);
    }
}
