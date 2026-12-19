//! `GET /api/session-sources` end to end: the real binary over ground-truth
//! fixture trees in a home the test made. A session whose transcript is in
//! its agent's root is present, whichever store holds it and whether the root
//! is the agent's own or an enrolled one; once the transcript is gone a fresh
//! look says so, and the session is kept and read as before.

mod support;

use serde_json::{Value, json};
use support::stores::{BASIC_SESSION, Home, TOOL_SESSION, request, transcript};

/// The canonical id the daemon lists for a native session.
fn canonical(daemon: &support::stores::Daemon, native: &str) -> String {
    daemon.get(&format!("/api/sessions?native_session_id={native}"))["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["native_session_id"] == native)
        .unwrap_or_else(|| panic!("no session {native}"))["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn present(answer: &Value, session_id: &str) -> Value {
    answer["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["session_id"] == session_id)
        .unwrap_or_else(|| panic!("no row for {session_id}: {answer}"))["present"]
        .clone()
}

#[test]
fn a_daemon_of_stores_says_what_each_agent_root_still_holds() {
    let home = Home::new();
    let enrolled = home.root("other", &["tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code" }] },
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": enrolled }] },
    ]));
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "both stores live", |stores| {
        stores["stores"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["state"] == "live" && row["canonical_ready"] == true)
    });
    let own = canonical(&daemon, BASIC_SESSION);
    let other = canonical(&daemon, TOOL_SESSION);

    // Both transcripts are where their agents left them; a session no store
    // holds is left out; the order is the order asked.
    let answer = daemon.get(&format!(
        "/api/session-sources?session_id={other},nobody,{own}"
    ));
    assert_eq!(
        answer,
        json!({ "sources": [
            { "session_id": other, "present": true },
            { "session_id": own, "present": true },
        ] })
    );

    // The agent's own copy of one session goes; the other root is untouched.
    let gone = transcript(&home.home.join(".claude"), BASIC_SESSION);
    std::fs::rename(&gone, home.path().join("moved-aside.jsonl")).unwrap();
    let fresh = daemon.get(&format!(
        "/api/session-sources?session_id={own},{other}&fresh=1"
    ));
    assert_eq!(present(&fresh, &own), json!(false), "{fresh}");
    assert_eq!(present(&fresh, &other), json!(true), "{fresh}");
    // The look reads names and writes nothing: the session is kept and read.
    assert_eq!(
        daemon.get(&format!("/api/sessions/{own}"))["session"]["id"],
        own
    );
    assert!(daemon.session_ids().contains(&own));
    assert!(!gone.exists(), "nothing put the transcript back");

    // The most a call may name is answered over a real request line, and one
    // more is refused.
    let filler: Vec<String> = (0..255).map(|n| format!("{n:064x}")).collect();
    let most = format!("{own},{}", filler.join(","));
    let answer = daemon.get(&format!("/api/session-sources?session_id={most}"));
    assert_eq!(answer["sources"].as_array().unwrap().len(), 1, "{answer}");
    let (status, refusal) = request(
        &daemon.origin,
        "GET",
        &format!("/api/session-sources?session_id={most},one-more"),
        None,
    );
    assert_eq!(status, 400, "{refusal}");
    assert_eq!(refusal["error"]["code"], "bad_request", "{refusal}");
}

#[test]
fn a_daemon_of_one_store_answers_too() {
    let home = Home::new();
    home.write_record_text(r#"{ "format": 1, "enabled_kinds": ["claude-code"] }"#);
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/sessions", "the session listed", |sessions| {
        sessions["sessions"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
    });
    let own = canonical(&daemon, BASIC_SESSION);
    let answer = daemon.get(&format!("/api/session-sources?session_id={own}"));
    assert_eq!(present(&answer, &own), json!(true), "{answer}");
    let gone = transcript(&home.home.join(".claude"), BASIC_SESSION);
    std::fs::rename(&gone, home.path().join("moved-aside.jsonl")).unwrap();
    let fresh = daemon.get(&format!("/api/session-sources?session_id={own}&fresh=1"));
    assert_eq!(present(&fresh, &own), json!(false), "{fresh}");
    assert!(daemon.session_ids().contains(&own), "the session is kept");
}
