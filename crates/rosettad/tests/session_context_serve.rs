//! `GET /api/sessions/{id}/context` end to end: the real binary over a Codex
//! root the test wrote. The window comes from the agent's own record as it is
//! when somebody asks, so a request that ran in between is in the next answer;
//! and a record that cannot say, or is gone, is answered as that.

mod support;

use std::fs::{self, File};
use std::io::Write;

use serde_json::{Value, json};
use support::stores::{Home, copy_tree};

const SESSION: &str = "01a13f5c-6e18-73f3-8c07-d4430763840b";
/// The session of the `basic-chat` rollout, written before a rollout held the
/// tool definitions.
const OLD_SESSION: &str = "01a036c5-6e18-73f3-8c07-d4430763840b";

/// The writer puts a record's type before its payload, and a payload's before
/// its other fields.
fn record(kind: &str, payload: &str) -> String {
    format!(
        "{{\"timestamp\":\"2026-12-22T10:00:00.000Z\",\"type\":\"{kind}\",\"payload\":{payload}}}\n"
    )
}

fn item(kind: &str, fields: &Value) -> String {
    let payload = format!("{{\"type\":\"{kind}\",{}", &fields.to_string()[1..]);
    record("response_item", &payload)
}

fn message(role: &str, label: &str, text: &str) -> String {
    let fields = json!({
        "role": role,
        "content": [{ "type": "input_text", "text": text }],
        "internal_chat_message_metadata_passthrough": { "content_item_kinds": [label] },
    });
    item("message", &fields)
}

fn count(input: u64, output: u64) -> String {
    let usage = json!({
        "input_tokens": input, "cached_input_tokens": 0, "cache_write_input_tokens": 0,
        "output_tokens": output, "reasoning_output_tokens": 0, "total_tokens": input + output,
    });
    let info = json!({
        "last_token_usage": usage, "total_token_usage": usage, "model_context_window": 258_400,
    });
    let payload = format!("{{\"type\":\"token_count\",\"info\":{info},\"rate_limits\":null}}");
    record("event_msg", &payload)
}

/// The tokens of the entry `name`, which the answer must hold.
fn tokens(answer: &Value, name: &str) -> u64 {
    let parts = answer["reading"]["parts"].as_array();
    parts
        .into_iter()
        .flatten()
        .flat_map(|part| part["entries"].as_array().into_iter().flatten())
        .find(|entry| entry["name"] == name)
        .and_then(|entry| entry["tokens"].as_u64())
        .unwrap_or_else(|| panic!("no {name}: {answer}"))
}

#[test]
fn a_window_is_read_from_the_agents_own_record_when_somebody_asks() {
    let home = Home::new();
    let codex = home.home.join(".codex");
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../groundtruth/codex/fixtures/0.149.1/basic-chat/codex-home"
    );
    copy_tree(fixture.as_ref(), &codex);
    let day = codex.join("sessions/2026/12/22");
    fs::create_dir_all(&day).unwrap();
    let rollout = day.join(format!("rollout-2026-12-22T10-00-00-{SESSION}.jsonl"));
    let meta = json!({
        "id": SESSION, "timestamp": "2026-12-22T10:00:00.000Z", "cwd": "/fixture",
        "originator": "codex_exec", "cli_version": "0.179.0", "source": "cli",
        "model_provider": "openai",
    });
    let tools = json!({ "role": "developer", "tools": [
        { "type": "namespace", "name": "mcp__notes", "description": "", "tools": [
            { "type": "function", "name": "find", "description": "Finds a note" },
        ] },
    ] });
    let skills = "### Skill roots\n- `r0` = `/fixture/.agents/skills`\n\
        ### Available skills\n- release: Ships it (file: r0/release/SKILL.md)\n";
    let yours = "# AGENTS.md instructions\n\n<INSTRUCTIONS>\nBe brief.\n</INSTRUCTIONS>";
    let opening = [
        record("session_meta", &meta.to_string()),
        item("additional_tools", &tools),
        message("developer", "model.base_instructions", "Be of help."),
        message("developer", "host_skills.instructions", skills),
        message("user", "agents_md.instructions", yours),
        message("user", "user.text", "Where is it?"),
        message("assistant", "unknown", "I will look."),
        count(1_000, 20),
    ];
    fs::write(&rollout, opening.concat()).unwrap();
    home.write_record_text(r#"{ "format": 1, "enabled_kinds": ["codex"] }"#);

    let daemon = home.spawn(&[]);
    let listed = daemon.wait_for("/api/sessions", "both sessions listed", |sessions| {
        sessions["sessions"].as_array().unwrap().len() == 2
    });
    let context = |native: &str| {
        let sessions = listed["sessions"].as_array().unwrap();
        let session = sessions
            .iter()
            .find(|row| row["native_session_id"] == native)
            .unwrap_or_else(|| panic!("no session {native}: {listed}"));
        daemon.get(&format!(
            "/api/sessions/{}/context",
            session["id"].as_str().unwrap()
        ))
    };

    let first = context(SESSION);
    assert_eq!(first["status"], "read", "{first}");
    assert_eq!(first["reading"]["used_tokens"], 1_020);
    assert_eq!(first["reading"]["window_tokens"], 258_400);
    assert_eq!(first["reading"]["compacts_at_tokens"], 244_800);
    let parts = first["reading"]["parts"].as_array().unwrap();
    assert_eq!(
        parts.iter().map(|part| &part["id"]).collect::<Vec<_>>(),
        ["system", "mcp", "skills", "instructions", "conversation"]
    );
    assert_eq!(
        parts
            .iter()
            .filter_map(|part| part["tokens"].as_u64())
            .sum::<u64>(),
        1_020
    );
    assert_eq!(
        parts[1]["entries"][0]["holds"][0]["name"], "find",
        "{first}"
    );
    assert_eq!(
        parts[2]["entries"][0]["holds"][0]["path"], "/fixture/.agents/skills/release/SKILL.md",
        "{first}"
    );
    assert_eq!(
        parts[3]["entries"][0]["name"],
        codex.join("AGENTS.md").to_str().unwrap(),
        "{first}"
    );
    assert_eq!(tokens(&first, "replies"), 20);
    let asked = tokens(&first, "your-messages");

    // The agent goes on, and the next answer has it at once.
    let more = [
        item(
            "custom_tool_call",
            &json!({ "call_id": "c1", "name": "exec", "input": "look" }),
        ),
        count(1_030, 15),
        item(
            "custom_tool_call_output",
            &json!({ "call_id": "c1", "output": "It is here." }),
        ),
        message("assistant", "unknown", "Here it is."),
        count(1_545, 5),
    ];
    let mut file = File::options().append(true).open(&rollout).unwrap();
    file.write_all(more.concat().as_bytes()).unwrap();
    let next = context(SESSION);
    assert_eq!(next["reading"]["used_tokens"], 1_550, "{next}");
    assert_eq!(tokens(&next, "tool-calls"), 15);
    assert_eq!(tokens(&next, "tool-results"), 500);
    assert_eq!(tokens(&next, "replies"), 25);
    assert_eq!(tokens(&next, "overhead"), 10);
    assert_eq!(tokens(&next, "your-messages"), asked);

    assert_eq!(
        context(OLD_SESSION),
        json!({ "status": "unavailable", "reason": "unsupported", "retryable": false })
    );
    fs::rename(&rollout, home.path().join("moved-aside.jsonl")).unwrap();
    assert_eq!(
        context(SESSION),
        json!({ "status": "unavailable", "reason": "missing", "retryable": true })
    );
}
