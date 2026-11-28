//! A turn's end and an MCP call's server, as Claude Code's normalizer projects
//! them (`src/turn_end.rs`).
//!
//! The farm's fixtures hold plain replies that end `end_turn`; the API error
//! record, the interruption's marker and an MCP server's call are synthetic
//! records in the shapes the canonical ground truth declares for the
//! `assistant` and `user` types (`isApiErrorMessage`, `turnOrigin`, a
//! `tool_use` block's name).

use rosetta_adapter_claude_code::ClaudeCodeAdapter;
use rosetta_adapter_support::{AgentAdapter, NormalizeCtx};
use rosetta_core::timeline::{
    GroupKind, Notice, TimelineBody, TimelineEntry, ToolAction, TurnEndOutcome,
};
use rosetta_core::{IngestOp, ids};
use serde_json::{Value, json};

const SESSION: &str = "session-under-test";

fn run(lines: &[Value]) -> Vec<IngestOp> {
    let adapter = ClaudeCodeAdapter;
    let runtime_id = ids::runtime_id(adapter.kind(), &adapter.layout().data_root);
    let mut ctx = NormalizeCtx::new(&runtime_id, ids::session_id(&runtime_id, SESSION));
    ctx.state = adapter.init_state();
    let mut ops = Vec::new();
    for line in lines {
        ops.extend(
            adapter
                .ingest_line(&mut ctx, "transcript", line.to_string().as_bytes())
                .ops,
        );
    }
    ops
}

fn assistant(
    response_id: &str,
    uuid: &str,
    model: &str,
    content: Value,
    stop_reason: Option<&str>,
) -> Value {
    json!({
        "type": "assistant",
        "parentUuid": "00000000-0000-0000-0000-000000000001",
        "isSidechain": false,
        "message": {
            "id": response_id,
            "type": "message",
            "role": "assistant",
            "model": model,
            "content": content,
            "stop_reason": stop_reason,
            "stop_sequence": null,
        },
        "uuid": uuid,
        "timestamp": "2026-08-25T02:35:19.072Z",
        "sessionId": SESSION,
        "version": "2.1.241",
        "cwd": "/tmp/project",
        "gitBranch": "main",
        "userType": "external",
    })
}

fn reply(response_id: &str, uuid: &str, text: &str, stop_reason: Option<&str>) -> Value {
    assistant(
        response_id,
        uuid,
        "claude-opus-5",
        json!([{"type": "text", "text": text}]),
        stop_reason,
    )
}

fn user(uuid: &str, content: Value) -> Value {
    json!({
        "type": "user",
        "parentUuid": "00000000-0000-0000-0000-000000000001",
        "isSidechain": false,
        "message": {"role": "user", "content": content},
        "uuid": uuid,
        "timestamp": "2026-08-25T02:35:20.000Z",
        "sessionId": SESSION,
        "version": "2.1.241",
        "cwd": "/tmp/project",
        "gitBranch": "main",
        "userType": "external",
    })
}

fn messages(ops: &[IngestOp]) -> Vec<&TimelineEntry> {
    ops.iter()
        .filter_map(|op| match op {
            IngestOp::Message(row) => Some(&**row),
            _ => None,
        })
        .collect()
}

/// Each turn end among the ops: (timeline id, ordinal, outcome, reason).
fn ends(ops: &[IngestOp]) -> Vec<(String, i64, TurnEndOutcome, Option<String>)> {
    messages(ops)
        .into_iter()
        .filter_map(|row| match &row.body {
            TimelineBody::Notice {
                notice: Notice::TurnEnded { outcome, reason },
            } => Some((
                row.timeline_id.clone(),
                row.ordinal,
                *outcome,
                reason.clone(),
            )),
            _ => None,
        })
        .collect()
}

fn kinds(ops: &[IngestOp]) -> Vec<&'static str> {
    messages(ops)
        .into_iter()
        .map(|row| match &row.body {
            TimelineBody::User { .. } => "user",
            TimelineBody::Agent { .. } => "agent",
            TimelineBody::Thinking { .. } => "thinking",
            TimelineBody::Collaboration { .. } => "collaboration",
            TimelineBody::ToolUse { .. } => "tool_use",
            TimelineBody::Notice { .. } => "notice",
            TimelineBody::Summary { .. } => "summary",
        })
        .collect()
}

fn timeline_id(discriminator: &str) -> String {
    let adapter = ClaudeCodeAdapter;
    let runtime_id = ids::runtime_id(adapter.kind(), &adapter.layout().data_root);
    ids::timeline_id(&ids::session_id(&runtime_id, SESSION), discriminator)
}

#[test]
fn a_reply_that_ends_its_turn_is_followed_by_one_finished_end() {
    let ops = run(&[reply("msg_1", "a-1", "Done.", Some("end_turn"))]);
    assert_eq!(kinds(&ops), ["agent", "notice"]);
    let ends = ends(&ops);
    assert_eq!(
        ends,
        [(
            timeline_id("msg_1#turn-end"),
            1,
            TurnEndOutcome::Finished,
            None
        )]
    );
    let end = messages(&ops)[1];
    assert_eq!(end.group.kind, GroupKind::SystemCycle);
    assert_eq!(end.group.id, "msg_1#turn-end");
    assert_eq!(end.native_id.as_deref(), Some("a-1"));
    assert!(end.at.is_some());
    assert!(end.validate().is_ok());
}

#[test]
fn every_terminal_stop_reason_finishes_and_tool_use_goes_on() {
    for reason in ["end_turn", "max_tokens", "stop_sequence", "refusal"] {
        let ops = run(&[reply("msg_1", "a-1", "Done.", Some(reason))]);
        assert_eq!(ends(&ops).len(), 1, "{reason}");
    }
    let call = assistant(
        "msg_1",
        "a-1",
        "claude-opus-5",
        json!([{"type": "tool_use", "id": "toolu_1", "name": "Bash",
                "input": {"command": "true"}}]),
        Some("tool_use"),
    );
    for record in [call, reply("msg_2", "a-2", "Still going.", None)] {
        assert!(ends(&run(&[record])).is_empty());
    }
}

#[test]
fn a_response_split_over_records_ends_its_turn_once_after_its_last_record() {
    // The first record carries no reason, the second the terminal one.
    let ops = run(&[
        reply("msg_1", "a-1", "First part.", None),
        reply("msg_1", "a-2", "Second part.", Some("end_turn")),
    ]);
    assert_eq!(kinds(&ops), ["agent", "agent", "notice"]);
    let rows = messages(&ops);
    let end = rows[2];
    assert!(end.ordinal > rows[0].ordinal && end.ordinal > rows[1].ordinal);

    // Both records carry it: one end, keyed by the response, and the last
    // emission of it follows the second record's row.
    let ops = run(&[
        reply("msg_1", "a-1", "First part.", Some("end_turn")),
        reply("msg_1", "a-2", "Second part.", Some("end_turn")),
    ]);
    let ends = ends(&ops);
    assert_eq!(ends.len(), 2, "each record says it, under one key");
    assert_eq!(ends[0].0, ends[1].0, "one end per response");
    assert_eq!(ends[0].0, timeline_id("msg_1#turn-end"));
    let second_reply = messages(&ops)
        .into_iter()
        .filter(|row| matches!(row.body, TimelineBody::Agent { .. }))
        .map(|row| row.ordinal)
        .max()
        .unwrap();
    assert!(ends[1].1 > second_reply);
}

#[test]
fn a_synthetic_record_that_is_no_api_error_ends_nothing() {
    let ops = run(&[assistant(
        "msg_s",
        "a-s",
        "<synthetic>",
        json!([{"type": "text", "text": "No response requested."}]),
        Some("stop_sequence"),
    )]);
    assert!(ends(&ops).is_empty());
    assert_eq!(kinds(&ops), ["agent"]);
}

#[test]
fn an_api_error_record_fails_its_turn_with_its_text_and_is_no_reply() {
    let mut record = assistant(
        "msg_e",
        "a-e",
        "<synthetic>",
        json!([{"type": "text", "text": "API Error: 529 Overloaded"}]),
        Some("stop_sequence"),
    );
    record["isApiErrorMessage"] = json!(true);
    record["error"] = json!("overloaded");
    let ops = run(&[record]);
    assert_eq!(kinds(&ops), ["notice"], "no agent row");
    assert_eq!(
        ends(&ops),
        [(
            timeline_id("a-e#turn-end"),
            0,
            TurnEndOutcome::Failed,
            Some("API Error: 529 Overloaded".to_owned())
        )]
    );

    // A reason past the bound is cut to it, whole characters only.
    let mut long = assistant(
        "msg_e",
        "a-e",
        "<synthetic>",
        json!([{"type": "text", "text": "é".repeat(400)}]),
        Some("stop_sequence"),
    );
    long["isApiErrorMessage"] = json!(true);
    let ends = ends(&run(&[long]));
    let reason = ends[0].3.as_deref().unwrap();
    assert!(reason.len() <= rosetta_core::timeline::FAILURE_SUMMARY_MAX_BYTES);
    assert!(reason.chars().all(|c| c == 'é'));
}

#[test]
fn an_interruption_stops_its_turn_and_opens_none() {
    for marker in [
        "[Request interrupted by user]",
        "[Request interrupted by user for tool use]",
    ] {
        // As a plain string and as a text block.
        for content in [json!(marker), json!([{"type": "text", "text": marker}])] {
            let ops = run(&[
                user("u-1", json!("Do the thing.")),
                reply("msg_1", "a-1", "Starting.", None),
                user("u-2", content),
            ]);
            assert_eq!(kinds(&ops), ["user", "agent", "notice"], "{marker}");
            assert_eq!(
                ends(&ops),
                [(
                    timeline_id("u-2#turn-end"),
                    2,
                    TurnEndOutcome::Stopped,
                    None
                )],
                "{marker}"
            );
        }
    }
}

#[test]
fn an_interruption_with_tool_results_stops_its_turn_and_still_folds_them() {
    let call = assistant(
        "msg_1",
        "a-1",
        "claude-opus-5",
        json!([{"type": "tool_use", "id": "toolu_1", "name": "Bash",
                "input": {"command": "sleep 100"}}]),
        Some("tool_use"),
    );
    let marker = user(
        "u-2",
        json!([
            {"type": "tool_result", "tool_use_id": "toolu_1", "is_error": true,
             "content": "[Request interrupted by user for tool use]"},
            {"type": "text", "text": "[Request interrupted by user for tool use]"},
        ]),
    );
    let ops = run(&[call, marker]);
    assert_eq!(kinds(&ops), ["tool_use", "notice"], "no prompt row");
    assert_eq!(ends(&ops)[0].2, TurnEndOutcome::Stopped);
    let folded = ops.iter().any(|op| {
        matches!(op, IngestOp::ToolUpdate { correlation_key, .. } if correlation_key == "toolu_1")
    });
    assert!(folded, "the result folds onto its call: {ops:#?}");
}

#[test]
fn a_marker_a_hook_wrote_or_quoted_text_is_a_prompt() {
    let mut hooked = user("u-2", json!("[Request interrupted by user]"));
    hooked["turnOrigin"] = json!("hook");
    let quoted = user(
        "u-3",
        json!("Why did it say [Request interrupted by user]?"),
    );
    for record in [hooked, quoted] {
        let ops = run(&[record]);
        assert_eq!(kinds(&ops), ["user"]);
        assert!(ends(&ops).is_empty());
    }
}

#[test]
fn an_mcp_servers_call_says_its_server_and_keeps_its_name() {
    let call = |name: &str| {
        assistant(
            "msg_1",
            "a-1",
            "claude-opus-5",
            json!([{"type": "tool_use", "id": "toolu_1", "name": name,
                    "input": {"text": "remember this"}}]),
            Some("tool_use"),
        )
    };
    let native_of = |name: &str| {
        let ops = run(&[call(name)]);
        let row = messages(&ops)
            .into_iter()
            .find_map(|row| match &row.body {
                TimelineBody::ToolUse { tool } => Some(tool.as_ref().clone()),
                _ => None,
            })
            .unwrap();
        assert!(matches!(row.action, ToolAction::Unknown { .. }), "{name}");
        row.native
    };

    let native = native_of("mcp__notes__add");
    assert_eq!(native.namespace.as_deref(), Some("mcp"));
    assert_eq!(native.provider.as_deref(), Some("notes"));
    assert_eq!(native.name, "mcp__notes__add");
    assert_eq!(native.id.as_deref(), Some("toolu_1"));

    for name in ["mcp__x", "mcp____y", "SomeUnregisteredTool"] {
        let native = native_of(name);
        assert_eq!(native.namespace, None, "{name}");
        assert_eq!(native.provider, None, "{name}");
        assert_eq!(native.name, name);
    }
}
