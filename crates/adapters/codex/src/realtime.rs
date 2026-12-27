//! A voice call in a rollout: a person talks to the thread, and a realtime
//! voice answers.
//!
//! The voice answers small talk by itself and hands the thread what needs
//! work. The thread works on it as on a typed prompt, and the voice says what
//! came of it (`groundtruth/codex/groundtruth.json`, stream `rollout`, the
//! `realtime-items` facet).
//!
//! * `realtime_item` records the call: `realtime_session_started`, a
//!   `transcript_segment` for each spoken line, `realtime_session_closed`. The
//!   spoken lines are the conversation: the person's are prompts and the
//!   voice's are replies.
//! * A hand-over is a user-role message, one `<realtime_delegation>` element
//!   with the order and what was said since the last one. The end of a call
//!   writes one more, with what was said last. Both are written for the model,
//!   so neither is a person's message (`normalize::injected_context`). Most
//!   often they repeat a spoken line. Where a rollout stops at a call's last
//!   words, its last line can stand nowhere else, and is then in the ledger
//!   alone.
//! * `task_started.turn_attribution.turn_trigger` names what opened a turn:
//!   `realtime` a hand-over, `user` a typed prompt.
//!
//! What the thread writes in a turn a hand-over opened is what the voice
//! speaks from. While the call stands the spoken line is the answer, and the
//! text is part of the work: a `thinking` row. What a voice can't say (code, a
//! table, an image, a link, a page) stays a reply. Once the call has closed
//! nobody speaks it, and it is the answer. A typed prompt's answer always is
//! one, also when the voice speaks of it, and also when the prompt joined a turn
//! that a hand-over opened: a turn that runs takes what is typed.

use rosetta_adapter_support::adapter::{LineStatus, NormalizeCtx};
use rosetta_core::IngestOp;
use rosetta_core::rows::{MessageKind, Ms};
use serde_json::Value;

use crate::normalize::{CodexState, row, undeclared};
use crate::raw::rollout::{EventMsg, RealtimeItem, ResponseItem};
use crate::spec;

/// `task_started`: keep the turn's id when a hand-over opened it.
pub(crate) fn turn_started(state: &mut CodexState, event: &EventMsg) {
    let trigger = event
        .turn_attribution
        .as_ref()
        .and_then(|attribution| attribution.get("turn_trigger"))
        .and_then(Value::as_str);
    state.voice_turn = match trigger {
        Some("realtime") => event.turn_id.clone(),
        _ => None,
    };
}

/// A user-role message that is no hand-over. Codex labels a person's words
/// `user.` and its own context otherwise. Once a person has typed into the open
/// turn, what it writes answers them.
pub(crate) fn typed(state: &mut CodexState, item: &ResponseItem) {
    let marks = item.internal_chat_message_metadata_passthrough.as_ref();
    let labels = marks
        .and_then(|marks| marks.get("content_item_kinds"))
        .and_then(Value::as_array);
    let of_a_person = |label: &Value| label.as_str().is_some_and(|l| l.starts_with("user."));
    if labels.is_some_and(|labels| labels.iter().any(of_a_person)) {
        state.voice_turn = None;
    }
}

/// Whether the voice speaks `text`, which the thread writes now: a call stands,
/// a hand-over opened the open turn, nobody has typed into it, and a voice can
/// say it.
pub(crate) fn speaks(state: &CodexState, text: Option<&str>) -> bool {
    state.voice_call.is_some()
        && state.turn.is_some()
        && state.turn == state.voice_turn
        && text.is_some_and(sayable)
}

/// Whether a voice can say `text`: it holds no fenced block, no image, no link
/// and no table, which its line of dashes tells. Prose with `inline code` can
/// be said.
fn sayable(text: &str) -> bool {
    let of_dashes = |line: &str| line.contains('|') && line.chars().all(|c| "|:- \t".contains(c));
    let to_be_seen = ["```", "~~~", "](", "http://", "https://"];
    !to_be_seen.iter().any(|mark| text.contains(mark)) && !text.lines().any(of_dashes)
}

/// What the person said first, in the words a voice call handed over. Codex
/// titles a thread that begins with a call with the whole element.
pub(crate) fn first_said(element: &str) -> Option<&str> {
    let (_, said) = element.split_once("<transcript_delta>")?;
    let (said, _) = said.split_once("</transcript_delta>")?;
    said.lines().find_map(|line| line.strip_prefix("user: "))
}

/// One record of a call.
pub(crate) fn item(
    ctx: &mut NormalizeCtx,
    state: &mut CodexState,
    stream_id: &str,
    item: &RealtimeItem,
    discriminator: &str,
    ts: Option<Ms>,
    ops: &mut Vec<IngestOp>,
) -> LineStatus {
    match item.item_type.as_str() {
        "realtime_session_started" => state.voice_call = Some(item.realtime_session_id.clone()),
        // By its id: a close that comes late does not end the next call.
        "realtime_session_closed" => {
            state
                .voice_call
                .take_if(|call| *call == item.realtime_session_id);
        }
        "transcript_segment" => spoken(ctx, item, discriminator, ts, ops),
        other => {
            return undeclared(
                ctx,
                stream_id,
                spec::declared_realtime_items().contains(other),
                &format!("realtime_item/{other}"),
                ts,
                ops,
            );
        }
    }
    LineStatus::Parsed
}

/// A spoken line, without the space the voice begins it with.
fn spoken(
    ctx: &mut NormalizeCtx,
    item: &RealtimeItem,
    discriminator: &str,
    ts: Option<Ms>,
    ops: &mut Vec<IngestOp>,
) {
    let text = item.text.as_deref().unwrap_or_default().trim();
    if text.is_empty() {
        return;
    }
    let kind = match item.role.as_deref() {
        Some("user") => MessageKind::User,
        Some("assistant") => MessageKind::Agent,
        _ => MessageKind::System,
    };
    let mut row = row(ctx, discriminator, kind, ts);
    row.uuid = Some(item.id.clone());
    row.subtype = Some("realtime_transcript".to_owned());
    row.content = Some(text.to_owned());
    IngestOp::push_message(ops, row);
}
