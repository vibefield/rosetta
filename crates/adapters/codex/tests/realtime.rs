//! A voice call in a rollout (`src/realtime.rs`).
//!
//! The fixture corpus holds no call. These lines are synthetic: made-up words
//! in the shapes and the order that `groundtruth/codex/groundtruth.json` tells
//! (stream `rollout`, the `realtime-items` facet).

use rosetta_adapter_codex::CodexAdapter;
use rosetta_adapter_codex::tool::CURRENT_WRITER_VERSION;
use rosetta_adapter_support::adapter::{AgentAdapter, LineStatus, NormalizeCtx};
use rosetta_core::timeline::{Notice, TimelineBody, TimelineEntry};
use rosetta_core::{IngestOp, ids};
use serde_json::{Value, json};

const STAMP: &str = "2026-12-24T09:00:00.000Z";
const CALL: &str = "call-1";
const TURN: &str = "turn-1";

fn context() -> NormalizeCtx {
    let runtime_id = ids::runtime_id("codex", "~/.codex");
    let session_id = ids::session_id(&runtime_id, "thread-1");
    let mut ctx = NormalizeCtx::new(runtime_id, session_id);
    ctx.agent_version = Some(CURRENT_WRITER_VERSION.to_owned());
    ctx.state = CodexAdapter.init_state();
    ctx
}

fn run(ctx: &mut NormalizeCtx, lines: &[Vec<u8>]) -> Vec<IngestOp> {
    let mut ops = Vec::new();
    for line in lines {
        let outcome = CodexAdapter.ingest_line(ctx, "rollout", line);
        assert_eq!(outcome.status, LineStatus::Parsed);
        ops.extend(outcome.ops);
    }
    ops
}

fn line(ordinal: u64, record_type: &str, payload: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "timestamp": STAMP,
        "ordinal": ordinal,
        "type": record_type,
        "payload": payload,
    }))
    .unwrap()
}

fn header() -> Vec<u8> {
    line(
        0,
        "session_meta",
        json!({"id": "thread-1", "timestamp": STAMP, "cwd": "/work", "originator": "codex_exec",
               "cli_version": CURRENT_WRITER_VERSION, "source": "cli", "model_provider": "openai"}),
    )
}

fn call_starts(ordinal: u64, call: &str) -> Vec<u8> {
    line(
        ordinal,
        "realtime_item",
        json!({"type": "realtime_session_started", "id": format!("rt-{ordinal}"),
               "realtime_session_id": call}),
    )
}

fn call_closes(ordinal: u64, call: &str) -> Vec<u8> {
    call_closes_as(ordinal, call, "ended")
}

fn call_closes_as(ordinal: u64, call: &str, outcome: &str) -> Vec<u8> {
    line(
        ordinal,
        "realtime_item",
        json!({"type": "realtime_session_closed", "id": format!("rt-{ordinal}"),
               "realtime_session_id": call, "outcome": outcome}),
    )
}

fn spoken(ordinal: u64, role: &str, text: &str) -> Vec<u8> {
    line(
        ordinal,
        "realtime_item",
        json!({"type": "transcript_segment", "id": format!("rt-{ordinal}"),
               "realtime_session_id": CALL, "role": role, "text": text}),
    )
}

/// `trigger` is what opened the turn: `realtime` for a hand-over, `user` for a
/// typed prompt. The turn that takes a call's last words has no attribution.
fn turn_starts(ordinal: u64, turn: &str, trigger: Option<&str>) -> Vec<u8> {
    let mut event = json!({"type": "task_started", "turn_id": turn, "root_turn_id": turn,
                           "started_at": 1, "model_context_window": 1000,
                           "collaboration_mode_kind": "default"});
    if let Some(trigger) = trigger {
        event["turn_attribution"] = json!({"turn_id": turn, "root_turn_id": turn,
            "parent_turn_id": null, "initiating_agent_path": null, "turn_trigger": trigger});
    }
    line(ordinal, "event_msg", event)
}

fn turn_context(ordinal: u64, turn: &str) -> Vec<u8> {
    line(
        ordinal,
        "turn_context",
        json!({"turn_id": turn, "cwd": "/work", "model": "gpt-5.5", "effort": "low",
               "realtime_active": true}),
    )
}

fn turn_ends(ordinal: u64, turn: &str) -> Vec<u8> {
    line(
        ordinal,
        "event_msg",
        json!({"type": "task_complete", "turn_id": turn, "root_turn_id": turn, "started_at": 1,
               "completed_at": 2, "duration_ms": 1000, "last_agent_message": null}),
    )
}

fn user_message(ordinal: u64, text: &str) -> Vec<u8> {
    user_role(ordinal, "user.text", text)
}

/// `label` is Codex's own word for what the message is: `user.` a person's,
/// any other its own context.
fn user_role(ordinal: u64, label: &str, text: &str) -> Vec<u8> {
    line(
        ordinal,
        "response_item",
        json!({"type": "message", "id": format!("msg-{ordinal}"), "role": "user",
               "content": [{"type": "input_text", "text": text}],
               "internal_chat_message_metadata_passthrough": {"content_item_kinds": [label]}}),
    )
}

/// What the voice hands to the thread: the order, and the talk since the last
/// one.
fn hand_over(ordinal: u64) -> Vec<u8> {
    user_message(
        ordinal,
        "<realtime_delegation>\n  <input>Run the tests.</input>\n  \
         <transcript_delta>user: run the tests please</transcript_delta>\n\
         </realtime_delegation>",
    )
}

/// What Codex writes to the thread when a call ends.
fn last_words(ordinal: u64) -> Vec<u8> {
    user_message(
        ordinal,
        "<realtime_delegation>\n  <source>transcript_tail_flush</source>\n  \
         <input>The user just ended their realtime session.</input>\n  \
         <transcript_delta>assistant: They all pass.\nuser: thanks</transcript_delta>\n\
         </realtime_delegation>",
    )
}

fn command(ordinal: u64) -> Vec<u8> {
    line(
        ordinal,
        "response_item",
        json!({"type": "function_call", "name": "exec_command",
               "call_id": format!("tool-{ordinal}"), "arguments": "{\"cmd\":\"make test\"}"}),
    )
}

fn written(ordinal: u64, phase: &str, text: &str) -> Vec<u8> {
    line(
        ordinal,
        "response_item",
        json!({"type": "message", "id": format!("msg-{ordinal}"), "role": "assistant",
               "phase": phase, "status": "completed",
               "content": [{"type": "output_text", "text": text}]}),
    )
}

/// One call: small talk, an order with its work and its answer, the good-bye.
fn whole_call() -> Vec<Vec<u8>> {
    vec![
        header(),
        call_starts(1, CALL),
        spoken(2, "user", " good morning"),
        spoken(3, "assistant", " Good morning. What are we doing today?"),
        turn_starts(4, TURN, Some("realtime")),
        turn_context(5, TURN),
        spoken(6, "user", " run the tests please"),
        hand_over(7),
        spoken(8, "assistant", " On it. "),
        command(9),
        written(10, "final_answer", "All 12 tests pass."),
        turn_ends(11, TURN),
        spoken(12, "assistant", " They all pass, twelve of twelve."),
        spoken(13, "user", " thanks"),
        turn_starts(14, "turn-2", None),
        last_words(15),
        turn_ends(16, "turn-2"),
        call_closes(17, CALL),
    ]
}

fn messages(ops: &[IngestOp]) -> Vec<&TimelineEntry> {
    ops.iter()
        .filter_map(|op| match op {
            IngestOp::Message(row) => Some(&**row),
            _ => None,
        })
        .collect()
}

/// The rows as a reader meets them: who, then the words.
fn read(ops: &[IngestOp]) -> Vec<String> {
    messages(ops)
        .into_iter()
        .map(|row| match &row.body {
            TimelineBody::User { text, .. } => {
                format!("user: {}", text.as_ref().unwrap().as_preview())
            }
            TimelineBody::Agent { text, .. } => {
                format!("agent: {}", text.as_ref().unwrap().as_preview())
            }
            TimelineBody::Thinking { text } => format!("thinking: {}", text.as_preview()),
            TimelineBody::ToolUse { .. } => "tool".to_owned(),
            TimelineBody::Notice {
                notice: Notice::TurnEnded { .. },
            } => "turn ended".to_owned(),
            other => panic!("no such row in a call: {other:?}"),
        })
        .collect()
}

#[test]
fn a_call_reads_as_what_was_said_with_the_work_between() {
    let ops = run(&mut context(), &whole_call());
    assert_eq!(
        read(&ops),
        [
            "user: good morning",
            "agent: Good morning. What are we doing today?",
            "user: run the tests please",
            "agent: On it.",
            "tool",
            "thinking: All 12 tests pass.",
            "turn ended",
            "agent: They all pass, twelve of twelve.",
            "user: thanks",
            "turn ended",
        ]
    );
    // Codex's own id for each spoken line.
    let ids: Vec<_> = messages(&ops)
        .into_iter()
        .filter_map(|row| row.native_id.as_deref())
        .filter(|id| id.starts_with("rt-"))
        .collect();
    assert_eq!(ids, ["rt-2", "rt-3", "rt-6", "rt-8", "rt-12", "rt-13"]);
    assert!(
        !ops.iter().any(|op| matches!(op, IngestOp::Drift(_))),
        "{ops:#?}"
    );
}

#[test]
fn a_hand_over_is_nobodys_message_and_words_about_one_are_a_persons() {
    let mut ctx = context();
    for handed in [hand_over(1), last_words(2)] {
        assert_eq!(run(&mut ctx, &[handed]), []);
    }
    for (ordinal, text) in [
        (3, "What is a <realtime_delegation> element?"),
        (
            4,
            "<realtime_delegation>a</realtime_delegation> is all I got",
        ),
    ] {
        let ops = run(&mut ctx, &[user_message(ordinal, text)]);
        assert_eq!(read(&ops), [format!("user: {text}")]);
    }
}

#[test]
fn a_blank_spoken_line_is_no_row_and_takes_no_place() {
    let ops = run(
        &mut context(),
        &[
            spoken(1, "user", " \n "),
            spoken(2, "user", " good morning"),
        ],
    );
    assert_eq!(read(&ops), ["user: good morning"]);
    assert_eq!(messages(&ops)[0].ordinal, 0);
}

#[test]
fn an_answer_written_after_the_call_is_the_answer() {
    for outcome in ["ended", "failed"] {
        let ops = run(
            &mut context(),
            &[
                header(),
                call_starts(1, CALL),
                turn_starts(2, TURN, Some("realtime")),
                hand_over(3),
                written(4, "commentary", "I'll run them now."),
                call_closes_as(5, CALL, outcome),
                written(6, "final_answer", "All 12 tests pass."),
            ],
        );
        assert_eq!(
            read(&ops),
            ["thinking: I'll run them now.", "agent: All 12 tests pass."],
            "{outcome}"
        );
    }
}

#[test]
fn what_a_voice_cannot_say_stays_a_reply() {
    // The last three can be said: inline code, a list, and a rule beside a bar.
    for (text, who) in [
        ("The run:\n\n```sh\nmake test\n```", "agent"),
        ("The run:\n\n~~~\nmake test\n~~~", "agent"),
        (
            "The slowest:\n\n| Test | Time |\n|:-----|-----:|\n| upload | 9 s |",
            "agent",
        ),
        ("As a chart: ![times](/work/times.png)", "agent"),
        ("It is in [the notes](/work/notes.md).", "agent"),
        ("It runs at http://localhost:8080 now.", "agent"),
        ("It is at https://example.com/runs/7 now.", "agent"),
        ("`make test` passes, all 12 of 12.", "thinking"),
        ("- upload: 9 s\n- login: 2 s", "thinking"),
        ("Twelve ran.\n\n---\n\nupload | 9 s", "thinking"),
    ] {
        let ops = run(
            &mut context(),
            &[
                header(),
                call_starts(1, CALL),
                turn_starts(2, TURN, Some("realtime")),
                hand_over(3),
                written(4, "final_answer", text),
            ],
        );
        assert_eq!(read(&ops), [format!("{who}: {text}")]);
    }
}

#[test]
fn the_call_that_stands_speaks_an_order_an_earlier_one_handed_over() {
    let asked = [
        header(),
        call_starts(1, CALL),
        turn_starts(2, TURN, Some("realtime")),
        hand_over(3),
    ];
    let next = call_starts(4, "call-2");
    // The next call begins after the first has closed, or before it has.
    for moved in [
        [call_closes(5, CALL), next.clone()],
        [next, call_closes(5, CALL)],
    ] {
        let mut ctx = context();
        run(&mut ctx, &asked);
        run(&mut ctx, &moved);
        let ops = run(
            &mut ctx,
            &[written(6, "final_answer", "All 12 tests pass.")],
        );
        assert_eq!(read(&ops), ["thinking: All 12 tests pass."]);
    }
}

#[test]
fn a_typed_prompts_answer_is_an_answer_while_a_call_stands() {
    for trigger in [Some("user"), None] {
        let ops = run(
            &mut context(),
            &[
                header(),
                call_starts(1, CALL),
                turn_starts(2, TURN, trigger),
                user_message(3, "Run the tests."),
                written(4, "commentary", "I'll run them now."),
                // A hand-over can join the turn. It does not take it over.
                hand_over(5),
                written(6, "final_answer", "All 12 tests pass."),
                // What comes after the turn is in no turn of a hand-over's.
                turn_ends(7, TURN),
                written(8, "commentary", "The report is filed."),
            ],
        );
        assert_eq!(
            read(&ops),
            [
                "user: Run the tests.",
                "agent: I'll run them now.",
                "agent: All 12 tests pass.",
                "turn ended",
                "agent: The report is filed.",
            ],
            "{trigger:?}"
        );
    }
}

#[test]
fn what_opened_a_turn_decides_while_nobody_types_into_it() {
    for (trigger, reads) in [
        (Some("realtime"), "thinking: All 12 tests pass."),
        (Some("user"), "agent: All 12 tests pass."),
        (None, "agent: All 12 tests pass."),
    ] {
        let ops = run(
            &mut context(),
            &[
                header(),
                call_starts(1, CALL),
                turn_starts(2, TURN, trigger),
                written(3, "final_answer", "All 12 tests pass."),
            ],
        );
        assert_eq!(read(&ops), [reads], "{trigger:?}");
    }
}

#[test]
fn a_message_typed_into_a_hand_overs_turn_gets_its_answer() {
    let mut ctx = context();
    run(
        &mut ctx,
        &[
            header(),
            call_starts(1, CALL),
            turn_starts(2, TURN, Some("realtime")),
            // A thread's first turn begins with Codex's own context.
            user_role(3, "agents_md.instructions", "Be brief."),
            hand_over(4),
        ],
    );
    let ops = run(
        &mut ctx,
        &[
            written(5, "commentary", "I'll run them now."),
            // The voice can hand over more while the turn runs.
            hand_over(6),
            written(7, "final_answer", "All 12 tests pass."),
            user_message(8, "Which one was the slowest?"),
            written(9, "final_answer", "The upload test: 9 s."),
        ],
    );
    assert_eq!(
        read(&ops),
        [
            "thinking: I'll run them now.",
            "thinking: All 12 tests pass.",
            "user: Which one was the slowest?",
            "agent: The upload test: 9 s.",
        ]
    );
}

#[test]
fn only_the_turn_a_hand_over_opened_is_spoken() {
    let asked = [
        header(),
        call_starts(1, CALL),
        turn_starts(2, TURN, Some("realtime")),
        hand_over(3),
    ];
    // After the turn's end, and in a turn its context alone names.
    for after in [turn_ends(4, TURN), turn_context(4, "turn-2")] {
        let mut ctx = context();
        run(&mut ctx, &asked);
        run(&mut ctx, &[after]);
        let ops = run(
            &mut ctx,
            &[written(5, "final_answer", "All 12 tests pass.")],
        );
        assert_eq!(read(&ops), ["agent: All 12 tests pass."]);
    }
}

#[test]
fn what_the_voice_speaks_from_keeps_its_model_and_its_usage() {
    let usage = json!({"input_tokens": 100, "cached_input_tokens": 0, "cache_write_input_tokens": 0,
                       "output_tokens": 10, "reasoning_output_tokens": 0, "total_tokens": 110});
    let ops = run(
        &mut context(),
        &[
            header(),
            call_starts(1, CALL),
            turn_starts(2, TURN, Some("realtime")),
            turn_context(3, TURN),
            hand_over(4),
            written(5, "final_answer", "All 12 tests pass."),
            line(
                6,
                "event_msg",
                json!({"type": "token_count",
                       "info": {"total_token_usage": usage, "last_token_usage": usage}}),
            ),
        ],
    );
    let rows = messages(&ops);
    let [row] = rows.as_slice() else {
        panic!("one row, got {rows:#?}");
    };
    assert!(matches!(row.body, TimelineBody::Thinking { .. }));
    assert_eq!(row.model.as_deref(), Some("gpt-5.5"));
    assert_eq!(row.effort.as_deref(), Some("low"));
    let on_the_row = ops.iter().filter(
        |op| matches!(op, IngestOp::Usage { response, .. } if *response == row.timeline_id),
    );
    assert_eq!(on_the_row.count(), 1);
}

#[test]
fn a_page_an_answer_presents_in_a_call_stands_on_a_reply() {
    // A link by its number holds nothing else that tells a page.
    for text in [
        "Here it is.\n\n\u{e200}visualize\u{e202}{\"path\":\"/work/times.html\"}\u{e201}",
        "It is in [the report][1].\n\n[1]: /work/times.html",
    ] {
        let ops = run(
            &mut context(),
            &[
                header(),
                call_starts(1, CALL),
                turn_starts(2, TURN, Some("realtime")),
                hand_over(3),
                written(4, "final_answer", text),
            ],
        );
        assert_eq!(read(&ops), [format!("agent: {text}")]);
        let reply = &messages(&ops)[0].timeline_id;
        let pages: Vec<&str> = ops
            .iter()
            .filter_map(|op| match op {
                IngestOp::HtmlArtifact(page) if page.timeline_id == *reply => page.path.as_deref(),
                _ => None,
            })
            .collect();
        assert_eq!(pages, ["/work/times.html"]);
    }
}

#[test]
fn a_record_of_a_call_that_the_ground_truth_does_not_name_is_drift() {
    let mut ctx = context();
    run(
        &mut ctx,
        &[
            header(),
            call_starts(1, CALL),
            turn_starts(2, TURN, Some("realtime")),
        ],
    );
    let later = line(
        3,
        "realtime_item",
        json!({"type": "a_later_kind", "id": "rt-3", "realtime_session_id": CALL}),
    );
    let outcome = CodexAdapter.ingest_line(&mut ctx, "rollout", &later);
    assert_eq!(outcome.status, LineStatus::UnknownType);
    let [IngestOp::Drift(fact)] = outcome.ops.as_slice() else {
        panic!("one drift fact, got {:#?}", outcome.ops);
    };
    assert_eq!(fact.record_kind, "realtime_item/a_later_kind");
    assert_eq!(fact.error_code, "unknown_subtype");
    // The call stands on.
    let ops = run(
        &mut ctx,
        &[written(4, "final_answer", "All 12 tests pass.")],
    );
    assert_eq!(read(&ops), ["thinking: All 12 tests pass."]);
}

/// Read `lines`, with the reader's state saved and opened again before the
/// line at `split`.
fn read_in_two(lines: &[Vec<u8>], split: usize) -> Vec<IngestOp> {
    let mut before = context();
    let mut ops = run(&mut before, &lines[..split]);
    let saved = CodexAdapter
        .checkpoint_state(before.state.as_deref())
        .unwrap()
        .expect("a checkpoint");
    let mut after = context();
    after.next_ordinal = before.next_ordinal;
    after.state = CodexAdapter.restore_state(Some(&saved)).unwrap();
    ops.extend(run(&mut after, &lines[split..]));
    ops
}

#[test]
fn a_checkpoint_anywhere_in_a_call_restores_it() {
    let lines = whole_call();
    let one_pass = run(&mut context(), &lines);
    for split in 1..lines.len() {
        assert_eq!(read_in_two(&lines, split), one_pass, "split at {split}");
    }
}

/// What 0.1.17, which read no call, saved in the middle of a turn that a
/// hand-over opened.
const SAVED_BY_0_1_17: &str = r#"{
    "attached_thread": false, "effort": "low", "header_seen": true, "last_record_usage": null,
    "ledger_only": false, "model": "gpt-5.5", "origin_thread": "thread-1", "parent_session": null,
    "pending_calls": {}, "prev_total": null, "replay_gate": {"kind": "open"}, "request_row": null,
    "request_searches": 0, "route": null, "running_processes": {}, "service_tier": null,
    "shared_history": false, "thread_id": "thread-1", "tier_settled": false, "token_counts": 0,
    "tool_cwd": "/work", "turn": "turn-1", "untiered": [], "yielded_cells": {}
}"#;

#[test]
fn a_checkpoint_from_before_calls_were_read_opens_and_the_next_call_reads_right() {
    let saved: Value = serde_json::from_str(SAVED_BY_0_1_17).unwrap();
    let mut ctx = context();
    ctx.state = CodexAdapter.restore_state(Some(&saved)).unwrap();
    // Where no call stands, what is saved is what was saved before.
    assert_eq!(
        CodexAdapter.checkpoint_state(ctx.state.as_deref()).unwrap(),
        Some(saved)
    );
    let ops = run(
        &mut ctx,
        &[
            written(5, "final_answer", "All 12 tests pass."),
            turn_ends(6, TURN),
            call_closes(7, CALL),
            call_starts(8, "call-2"),
            turn_starts(9, "turn-2", Some("realtime")),
            written(10, "final_answer", "The branch is pushed."),
        ],
    );
    assert_eq!(
        read(&ops),
        [
            "agent: All 12 tests pass.",
            "turn ended",
            "thinking: The branch is pushed.",
        ]
    );
}
