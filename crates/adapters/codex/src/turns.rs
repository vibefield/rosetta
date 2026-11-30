//! Rows grouped by turn, and a turn's end, from the turn records Codex writes.
//!
//! Codex opens each turn with `event_msg/task_started {turn_id}`, repeats the
//! id on the turn's `turn_context`, and closes it with
//! `event_msg/task_complete {turn_id}` or, when the turn was cut short,
//! `event_msg/turn_aborted {reason}` (`groundtruth/codex/groundtruth.json`,
//! stream `rollout`, the `event-msg` facet).
//!
//! * While a turn is open, every row a record projects joins it: a user's
//!   prompt opens it, as group `{id: <its own item id>, kind: human_turn}`,
//!   and every other row is `{id: <turn_id>, kind: agent_cycle}`. A row
//!   projected before any turn id keeps the group it had (one of its own).
//! * `task_complete` ends the turn **finished**, and `turn_aborted` ends it
//!   **stopped**: with no reason when Codex says `interrupted` (a person's
//!   stop), else with the reason Codex gave, bounded. Each is one `system` row,
//!   [`Notice::TurnEnded`], keyed by the turn's id, and closes the turn.
//!
//! Codex writes no record of a failed turn that rosetta has evidence for, so
//! no Codex turn ends `failed`.

use rosetta_adapter_support::adapter::NormalizeCtx;
use rosetta_core::rows::{Ms, TokenSnapshot};
use rosetta_core::timeline::{
    FAILURE_SUMMARY_MAX_BYTES, GroupDerivation, GroupKind, Notice, Provenance, TimelineBody,
    TimelineEntry, TimelineGroup, TurnEndOutcome,
};
use rosetta_core::{IngestOp, ids};
use serde_json::Value;

use crate::normalize::CodexState;
use crate::raw::rollout::EventMsg;

/// The reason `turn_aborted` gives when a person stopped the turn.
const INTERRUPTED: &str = "interrupted";

/// A turn opens: `task_started` or the turn's `turn_context` names it.
pub(crate) fn open(state: &mut CodexState, turn_id: Option<&str>) {
    if let Some(turn_id) = turn_id.filter(|id| !id.is_empty()) {
        state.turn = Some(turn_id.to_owned());
    }
}

/// `task_complete` or `turn_aborted`: the turn's end, one `system` row after
/// the turn's rows, and the turn closes.
pub(crate) fn end(
    ctx: &mut NormalizeCtx,
    state: &mut CodexState,
    event: &EventMsg,
    record_discriminator: Option<&str>,
    ts: Option<Ms>,
    ops: &mut Vec<IngestOp>,
) {
    let (outcome, reason) = if event.event_type == "turn_aborted" {
        let reason = event
            .reason
            .as_ref()
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|reason| !reason.is_empty() && *reason != INTERRUPTED)
            .map(|reason| utf8_prefix(reason, FAILURE_SUMMARY_MAX_BYTES).to_owned());
        (TurnEndOutcome::Stopped, reason)
    } else {
        (TurnEndOutcome::Finished, None)
    };
    // `turn_aborted` names no turn in the writer's schema: the open one is
    // the turn it cut short.
    let key = event
        .turn_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .or(state.turn.as_deref())
        .or(record_discriminator)
        .map(|id| format!("{id}#turn-end"));
    state.turn = None;
    let Some(discriminator) = key else {
        return;
    };
    let entry = TimelineEntry {
        timeline_id: ids::timeline_id(&ctx.session_id, &discriminator),
        session_id: ctx.session_id.clone(),
        ordinal: ctx.take_ordinal(),
        group: TimelineGroup {
            id: discriminator,
            kind: GroupKind::SystemCycle,
            derivation: GroupDerivation::Native,
        },
        response: None,
        block_index: None,
        native_id: None,
        parent_native_id: None,
        at: ts,
        model: None,
        effort: None,
        body: TimelineBody::Notice {
            notice: Notice::TurnEnded { outcome, reason },
        },
        parent_tool_native_id: None,
        usage: TokenSnapshot::default(),
        cost: None,
        provenance: Provenance {
            agent_version: ctx.agent_version.clone(),
            src_cursor: ctx.src_cursor,
            src_offset: ctx.src_offset,
        },
    };
    if entry.validate().is_ok() {
        ops.push(IngestOp::Message(Box::new(entry)));
    }
}

/// Put the rows one record projected into the open turn. Only a row no
/// projection grouped (core's one-row fallback) is moved, so a turn's end and
/// a row projected before any turn id keep their own.
pub(crate) fn group_rows(
    state: &CodexState,
    record_discriminator: Option<&str>,
    ops: &mut [IngestOp],
) {
    let Some(turn_id) = state.turn.as_deref() else {
        return;
    };
    for op in ops {
        let IngestOp::Message(entry) = op else {
            continue;
        };
        if entry.group.derivation != GroupDerivation::Synthetic {
            continue;
        }
        entry.group = if matches!(entry.body, TimelineBody::User { .. }) {
            TimelineGroup {
                id: entry
                    .native_id
                    .clone()
                    .or_else(|| record_discriminator.map(str::to_owned))
                    .unwrap_or_else(|| entry.timeline_id.clone()),
                kind: GroupKind::HumanTurn,
                derivation: GroupDerivation::Native,
            }
        } else {
            TimelineGroup {
                id: turn_id.to_owned(),
                kind: GroupKind::AgentCycle,
                derivation: GroupDerivation::Native,
            }
        };
    }
}

fn utf8_prefix(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}
