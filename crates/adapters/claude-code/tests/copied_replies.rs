//! A reply counts for the session that made it. A fork opens with its
//! origin's replies, and a copied subagent file holds another session's; each
//! copied line names its maker, so the adapter needs nothing else to tell a
//! copy (ARCHITECTURE §4.1.3, counting rule 2). Synthetic lines in the shapes
//! of `groundtruth/claude-code/sources/observed-copied-replies-2026-12-22.json`.

use rosetta_adapter_claude_code::ClaudeCodeAdapter;
use rosetta_adapter_support::{AgentAdapter, LineStatus, NormalizeCtx};
use rosetta_core::{GroupDerivation, IngestOp, ResponseGroup, ids};
use serde_json::{Value, json};

const MAIN: &str = "projects/-w-app/fork.jsonl";
const SUBAGENT: &str = "projects/-w-app/fork/subagents/agent-kid.jsonl";

fn reply(id: &str, session: &str, extra: Value) -> Value {
    let mut line = json!({
        "type": "assistant",
        "parentUuid": null,
        "isSidechain": false,
        "message": {
            "id": id,
            "type": "message",
            "role": "assistant",
            "model": "claude-opus-5",
            "content": [{"type": "text", "text": "answer"}],
            "stop_reason": "end_turn",
            "stop_sequence": null,
            "usage": {
                "input_tokens": 10,
                "output_tokens": 20,
                "cache_read_input_tokens": 9,
                "cache_creation_input_tokens": 7,
                "cache_creation": {},
                "speed": "standard",
                "iterations": [
                    {"type": "message", "input_tokens": 10, "output_tokens": 20},
                    {"type": "advisor_message", "input_tokens": 50, "output_tokens": 5},
                ],
            },
        },
        "uuid": format!("uuid-{id}"),
        "timestamp": "2026-12-20T10:00:00.000Z",
        "sessionId": session,
        "version": "2.1.350",
        "cwd": "/w/app",
        "gitBranch": "main",
        "userType": "external",
        "requestId": "req_1",
    });
    let (Value::Object(fields), Value::Object(extra)) = (&mut line, extra) else {
        unreachable!("both are objects");
    };
    fields.extend(extra);
    line
}

/// (timeline rows, usage facts and samples, rows marked as a copied reply's)
/// that `lines` leave, read as the file at `path`.
fn read(path: &str, lines: &[Value]) -> (usize, usize, usize) {
    let named = ClaudeCodeAdapter.named_path(path).unwrap();
    let mut ctx = NormalizeCtx::new(
        "rt",
        ids::session_id("rt", named.session.as_deref().unwrap()),
    );
    ctx.native_session_id = named.session;
    ctx.source_identity = Some(path.to_owned());
    ctx.state = ClaudeCodeAdapter.init_state();
    let stream = ClaudeCodeAdapter.layout().matching_stream(path).unwrap();
    let mut counted = (0, 0, 0);
    for line in lines {
        let outcome =
            ClaudeCodeAdapter.ingest_line(&mut ctx, &stream.id, line.to_string().as_bytes());
        assert_eq!(outcome.status, LineStatus::Parsed);
        for op in outcome.ops {
            match op {
                IngestOp::Message(row) => {
                    counted.0 += 1;
                    let copied =
                        |reply: &ResponseGroup| reply.derivation == GroupDerivation::Copied;
                    counted.2 += usize::from(row.response.as_ref().is_some_and(copied));
                }
                IngestOp::Usage { .. } | IngestOp::SessionUsage(_) => counted.1 += 1,
                _ => {}
            }
        }
    }
    counted
}

#[test]
fn a_line_that_names_another_session_as_its_maker_is_no_usage() {
    let own = read(MAIN, &[reply("msg_own", "fork", json!({}))]);
    // The reply, its turn's end; its usage and its advisor's request.
    assert_eq!(own, (2, 2, 0));
    for maker in [
        // The maker itself; a fork of a fork also names the session it was
        // copied from, which is not the maker.
        json!({"requestSessionId": "origin"}),
        json!({"requestSessionId": "origin", "forkedFrom": {"sessionId": "middle", "messageUuid": "u"}}),
        // Only the session it was copied from.
        json!({"forkedFrom": {"sessionId": "origin", "messageUuid": "u"}}),
    ] {
        let copied = read(MAIN, &[reply("msg_copy", "fork", maker.clone())]);
        assert_eq!(copied, (own.0, 0, 1), "{maker}");
    }
}

#[test]
fn a_subagents_line_belongs_to_the_session_whose_folder_holds_the_file() {
    assert_eq!(read(SUBAGENT, &[reply("msg_kid", "fork", json!({}))]).1, 2);
    // A copied subagent file keeps the maker's own session id on every line.
    let copied = read(SUBAGENT, &[reply("msg_kid", "origin", json!({}))]);
    assert_eq!(copied, (2, 0, 1));
}

#[test]
fn copies_are_told_line_by_line_around_a_forks_own_replies() {
    let copy = |id| reply(id, "fork", json!({"requestSessionId": "origin"}));
    let own = |id| reply(id, "fork", json!({}));
    let lines = [copy("msg_1"), own("msg_2"), copy("msg_3"), own("msg_4")];
    assert_eq!(read(MAIN, &lines), (8, 4, 2));
}

#[test]
fn a_copy_of_a_reply_cut_short_is_not_an_unrecorded_output() {
    let mut cut = reply("msg_cut", "fork", json!({"requestSessionId": "origin"}));
    cut["message"]["stop_reason"] = Value::Null;
    assert_eq!(read(MAIN, &[cut]), (1, 0, 1));
}
