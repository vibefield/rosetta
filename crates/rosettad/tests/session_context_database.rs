//! `GET /api/sessions/{id}/context` for an agent whose sessions have a
//! database each: the real binary finds an Antigravity conversation's own
//! store by the session's id, and reads its window there.

mod support;

use support::stores::{Home, copy_tree};

#[test]
fn an_antigravity_window_is_read_from_the_conversations_own_store() {
    let home = Home::new();
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../groundtruth/antigravity/fixtures/1.4.12/usage/antigravity-cli"
    );
    copy_tree(fixture.as_ref(), &home.home.join(".gemini/antigravity-cli"));
    home.write_record_text(r#"{ "format": 1, "enabled_kinds": ["antigravity"] }"#);

    let daemon = home.spawn(&[]);
    let listed = daemon.wait_for("/api/sessions", "the session listed", |sessions| {
        sessions["sessions"].as_array().unwrap().len() == 1
    });
    let session = listed["sessions"][0]["id"].as_str().unwrap();
    let answer = daemon.get(&format!("/api/sessions/{session}/context"));
    assert_eq!(answer["status"], "read", "{answer}");
    assert_eq!(answer["reading"]["used_tokens"], 7_540);
    assert_eq!(answer["reading"]["window_tokens"], 256_000);
    let parts = answer["reading"]["parts"].as_array().unwrap();
    let figures: Vec<_> = parts.iter().map(|part| part["tokens"].as_u64()).collect();
    assert_eq!(figures, [Some(5_918), None, None, None, Some(1_622)]);
}
