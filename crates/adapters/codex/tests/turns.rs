//! Rows grouped by the turn Codex names, and a turn's end (`src/turns.rs`).
//!
//! The fixture corpus holds whole turns that end `task_complete`
//! (`golden_ops.rs`); a turn cut short, a checkpoint inside a turn and rows
//! before any turn id are synthetic lines in the shapes the ground truth
//! declares for `event_msg/task_started`, `task_complete`, `turn_aborted`
//! and `turn_context`.

use rosetta_adapter_codex::CodexAdapter;
use rosetta_adapter_codex::tool::CURRENT_WRITER_VERSION;
use rosetta_adapter_support::adapter::{AgentAdapter, NormalizeCtx};
use rosetta_core::timeline::{
    GroupDerivation, GroupKind, Notice, TimelineBody, TimelineEntry, TimelineGroup, TurnEndOutcome,
};
use rosetta_core::{IngestOp, ids};
use serde_json::{Value, json};

const STAMP: &str = "2026-08-25T02:35:03.577Z";
const TURN: &str = "turn-1";

fn context() -> NormalizeCtx {
    let runtime_id = ids::runtime_id("codex", "~/.codex");
    let session_id = ids::session_id(&runtime_id, "thread-1");
    let mut ctx = NormalizeCtx::new(runtime_id, session_id);
    ctx.agent_version = Some(CURRENT_WRITER_VERSION.to_owned());
    ctx.state = CodexAdapter.init_state();
    ctx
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

fn run(ctx: &mut NormalizeCtx, lines: &[Vec<u8>]) -> Vec<IngestOp> {
    let mut ops = Vec::new();
    for line in lines {
        ops.extend(CodexAdapter.ingest_line(ctx, "rollout", line).ops);
    }
    ops
}

fn meta(id: &str, extra: Value) -> Value {
    let mut meta = json!({
        "id": id, "timestamp": STAMP, "cwd": "/fixture", "originator": "codex_exec",
        "cli_version": CURRENT_WRITER_VERSION, "source": "cli", "model_provider": "openai",
    });
    if let (Value::Object(fields), Value::Object(extra)) = (&mut meta, extra) {
        fields.extend(extra);
    }
    meta
}

fn header() -> Vec<u8> {
    line(0, "session_meta", meta("thread-1", json!({})))
}

fn started(ordinal: u64, turn: &str) -> Vec<u8> {
    line(
        ordinal,
        "event_msg",
        json!({"type": "task_started", "turn_id": turn, "started_at": 1, "model_context_window": 1000,
               "collaboration_mode_kind": "default"}),
    )
}

fn turn_context(ordinal: u64, turn: &str) -> Vec<u8> {
    line(
        ordinal,
        "turn_context",
        json!({"turn_id": turn, "cwd": "/fixture", "model": "gpt-5.5"}),
    )
}

fn prompt(ordinal: u64, text: &str) -> Vec<u8> {
    line(
        ordinal,
        "response_item",
        json!({"type": "message", "id": format!("item-{ordinal}"), "role": "user",
               "content": [{"type": "input_text", "text": text}]}),
    )
}

fn reasoning(ordinal: u64) -> Vec<u8> {
    line(
        ordinal,
        "response_item",
        json!({"type": "reasoning", "id": format!("rs-{ordinal}"),
               "summary": [{"type": "summary_text", "text": "Looking."}]}),
    )
}

fn call(ordinal: u64) -> Vec<u8> {
    line(
        ordinal,
        "response_item",
        json!({"type": "function_call", "name": "shell", "call_id": format!("call-{ordinal}"),
               "arguments": "{\"command\":[\"true\"]}"}),
    )
}

fn reply(ordinal: u64, text: &str) -> Vec<u8> {
    line(
        ordinal,
        "response_item",
        json!({"type": "message", "id": format!("msg-{ordinal}"), "role": "assistant",
               "content": [{"type": "output_text", "text": text}]}),
    )
}

fn complete(ordinal: u64, turn: &str) -> Vec<u8> {
    line(
        ordinal,
        "event_msg",
        json!({"type": "task_complete", "turn_id": turn, "started_at": 1, "completed_at": 2,
               "duration_ms": 1000, "time_to_first_token_ms": 10, "last_agent_message": "Done."}),
    )
}

fn aborted(ordinal: u64, reason: &str) -> Vec<u8> {
    line(
        ordinal,
        "event_msg",
        json!({"type": "turn_aborted", "reason": reason}),
    )
}

fn messages(ops: &[IngestOp]) -> Vec<&TimelineEntry> {
    ops.iter()
        .filter_map(|op| match op {
            IngestOp::Message(row) => Some(&**row),
            _ => None,
        })
        .collect()
}

fn ends(ops: &[IngestOp]) -> Vec<(&TimelineEntry, TurnEndOutcome, Option<String>)> {
    messages(ops)
        .into_iter()
        .filter_map(|row| match &row.body {
            TimelineBody::Notice {
                notice: Notice::TurnEnded { outcome, reason },
            } => Some((row, *outcome, reason.clone())),
            _ => None,
        })
        .collect()
}

fn native(id: &str, kind: GroupKind) -> TimelineGroup {
    TimelineGroup {
        id: id.to_owned(),
        kind,
        derivation: GroupDerivation::Native,
    }
}

#[test]
fn one_turns_rows_share_its_agent_cycle_and_its_prompt_opens_it() {
    let mut ctx = context();
    let ops = run(
        &mut ctx,
        &[
            header(),
            started(1, TURN),
            turn_context(2, TURN),
            prompt(3, "Run it."),
            reasoning(4),
            call(5),
            reply(6, "Done."),
            complete(7, TURN),
        ],
    );
    let rows = messages(&ops);
    let groups: Vec<(&str, &TimelineGroup)> = rows
        .iter()
        .map(|row| {
            let kind = match row.body {
                TimelineBody::User { .. } => "user",
                TimelineBody::Thinking { .. } => "thinking",
                TimelineBody::ToolUse { .. } => "tool_use",
                TimelineBody::Agent { .. } => "agent",
                TimelineBody::Notice { .. } => "notice",
                _ => "other",
            };
            (kind, &row.group)
        })
        .collect();
    assert_eq!(
        groups,
        [
            ("user", &native("item-3", GroupKind::HumanTurn)),
            ("thinking", &native(TURN, GroupKind::AgentCycle)),
            ("tool_use", &native(TURN, GroupKind::AgentCycle)),
            ("agent", &native(TURN, GroupKind::AgentCycle)),
            ("notice", &native("turn-1#turn-end", GroupKind::SystemCycle)),
        ]
    );
    let ends = ends(&ops);
    assert_eq!(ends.len(), 1);
    let (end, outcome, reason) = &ends[0];
    assert_eq!(
        (*outcome, reason.as_deref()),
        (TurnEndOutcome::Finished, None)
    );
    assert_eq!(
        end.timeline_id,
        ids::timeline_id(&ctx.session_id, "turn-1#turn-end")
    );
    assert!(rows.iter().all(|row| row.ordinal <= end.ordinal));
    assert!(end.validate().is_ok());

    // The turn closed: a row after it, before the next turn, is its own.
    let after = run(&mut ctx, &[reply(8, "An afterthought.")]);
    assert_eq!(
        messages(&after)[0].group.derivation,
        GroupDerivation::Synthetic
    );
}

#[test]
fn rows_before_any_turn_id_keep_their_own_group() {
    let mut ctx = context();
    let ops = run(&mut ctx, &[header(), prompt(1, "Before any turn.")]);
    let row = messages(&ops)[0];
    assert_eq!(row.group.derivation, GroupDerivation::Synthetic);
    assert_eq!(row.group.kind, GroupKind::Synthetic);
}

#[test]
fn a_turn_context_alone_opens_the_turn() {
    let mut ctx = context();
    let ops = run(
        &mut ctx,
        &[header(), turn_context(1, TURN), reply(2, "Answer.")],
    );
    assert_eq!(messages(&ops)[0].group, native(TURN, GroupKind::AgentCycle));
}

#[test]
fn an_aborted_turn_stops_with_no_reason_for_an_interruption_and_keeps_any_other() {
    for (reason, said) in [
        ("interrupted", None),
        ("replaced", Some("replaced")),
        ("  ", None),
    ] {
        let mut ctx = context();
        let ops = run(
            &mut ctx,
            &[
                header(),
                started(1, TURN),
                prompt(2, "Go."),
                aborted(3, reason),
            ],
        );
        let ends = ends(&ops);
        assert_eq!(ends.len(), 1, "{reason}");
        let (end, outcome, kept) = &ends[0];
        assert_eq!(*outcome, TurnEndOutcome::Stopped, "{reason}");
        assert_eq!(kept.as_deref(), said, "{reason}");
        // `turn_aborted` names no turn: the open one is the turn it ends.
        assert_eq!(end.group.id, "turn-1#turn-end", "{reason}");
    }
}

#[test]
fn a_checkpoint_inside_a_turn_restores_it() {
    let lines = [
        header(),
        started(1, TURN),
        turn_context(2, TURN),
        prompt(3, "Run it."),
        reply(4, "Done."),
        complete(5, TURN),
    ];
    let mut whole = context();
    let one_shot = run(&mut whole, &lines);

    for split in 1..lines.len() {
        let mut before = context();
        let mut ops = run(&mut before, &lines[..split]);
        let checkpoint = CodexAdapter
            .checkpoint_state(before.state.as_deref())
            .unwrap()
            .expect("codex checkpoint");
        let mut after = context();
        after.next_ordinal = before.next_ordinal;
        after.state = CodexAdapter.restore_state(Some(&checkpoint)).unwrap();
        ops.extend(run(&mut after, &lines[split..]));
        assert_eq!(ops, one_shot, "split at {split}");
    }
}

#[test]
fn a_ledger_only_review_and_another_threads_shared_history_project_no_turn() {
    // An approval review's records stay in the ledger: no row, no end.
    let mut ctx = context();
    let review = line(
        0,
        "session_meta",
        meta(
            "thread-1",
            json!({"source": {"subagent": {"other": "guardian"}}, "parent_thread_id": "parent"}),
        ),
    );
    let ops = run(
        &mut ctx,
        &[
            review,
            started(1, TURN),
            prompt(2, "Review."),
            reply(3, "Fine."),
            complete(4, TURN),
        ],
    );
    assert!(messages(&ops).is_empty(), "{ops:#?}");

    // An attached thread's file holds another thread's history after its own
    // header: none of that thread's records projects, its turn's end neither.
    let mut ctx = context();
    let own = line(
        0,
        "session_meta",
        meta(
            "thread-1",
            json!({"history_base": {"thread_id": "thread-0"}, "attached_thread": true}),
        ),
    );
    let other = line(1, "session_meta", meta("thread-0", json!({})));
    let ops = run(
        &mut ctx,
        &[
            own,
            other,
            started(2, TURN),
            prompt(3, "Elsewhere."),
            reply(4, "Not ours."),
            complete(5, TURN),
        ],
    );
    assert!(messages(&ops).is_empty(), "{ops:#?}");
}
