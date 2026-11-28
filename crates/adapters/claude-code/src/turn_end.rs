//! A turn's end, and the server an MCP call went to, from what Claude Code
//! already writes.
//!
//! Claude Code writes no record that says how a turn ended (its
//! `turn_duration` record carries only a duration). Three records say it
//! between them, and each becomes one `system` row, [`Notice::TurnEnded`],
//! placed after the rows of the turn it ends:
//!
//! * An assistant record whose `stop_reason` is terminal (`end_turn`,
//!   `max_tokens`, `stop_sequence`, `refusal`) ends its turn **finished**.
//!   `tool_use` and `pause_turn` go on, and a reason not named here is no end.
//!   One response may be persisted as several records. Its end is keyed by the
//!   response's id, so it is one row however many of the records carry the
//!   reason, and that row follows the last record that says so (a repeated
//!   timeline id is a last-writer update). A record of the `<synthetic>` model
//!   is no response (Claude writes "No response requested." that way after an
//!   interruption), so it ends nothing.
//! * The synthetic assistant record Claude writes in place of a reply when the
//!   API call failed (`isApiErrorMessage`) ends its turn **failed**, with the
//!   record's own text, bounded, as the reason. It is no reply, so its text
//!   projects no agent row.
//! * The user record Claude writes when a person interrupts a turn, whose text
//!   begins `[Request interrupted by user` and which carries no `turnOrigin`,
//!   ends the turn **stopped**. It is no prompt, so it opens no turn. Tool
//!   results in the same record still fold onto their calls.
//!
//! A stop hook that sends the model on writes a later response, and with it a
//! later end: the last end inside a turn stands.
//!
//! MCP. Claude names a tool of an MCP server `mcp__<server>__<tool>`. Such a
//! call is no registered tool, so it projects as `unknown`; its `native` then
//! carries `namespace: "mcp"` and the server's name as `provider`, and keeps
//! its name as written, so a reader counts one server's calls apart by the
//! server's name alone.

use rosetta_core::IngestOp;
use rosetta_core::rows::{MessageRow, TokenSnapshot};
use rosetta_core::timeline::{
    FAILURE_SUMMARY_MAX_BYTES, GroupDerivation, GroupKind, Notice, Provenance, TimelineBody,
    TimelineEntry, TimelineGroup, TurnEndOutcome,
};

use crate::raw::transcript::{AssistantContentBlock, KnownAssistantBlock};
use crate::usage::SYNTHETIC_MODEL;

/// What a user record's text begins with when a person interrupted the turn:
/// `[Request interrupted by user]` and `[Request interrupted by user for tool
/// use]` both.
const INTERRUPTION_MARKER_PREFIX: &str = "[Request interrupted by user";

/// The stop reasons that end a turn: the model finished, ran out of room, hit
/// a stop sequence or refused.
const TERMINAL_STOP_REASONS: [&str; 4] = ["end_turn", "max_tokens", "stop_sequence", "refusal"];

/// The namespace an MCP server's call carries on its `native`.
pub(crate) const MCP_NAMESPACE: &str = "mcp";

/// What a tool name of an MCP server begins with.
const MCP_PREFIX: &str = "mcp__";

/// The discriminator of the end a record or a response writes.
pub(crate) fn discriminator(id: &str) -> String {
    format!("{id}#turn-end")
}

/// Whether an assistant record's response ends its turn finished.
pub(crate) fn finishes(stop_reason: Option<&str>, model: &str) -> bool {
    model != SYNTHETIC_MODEL
        && stop_reason.is_some_and(|reason| TERMINAL_STOP_REASONS.contains(&reason))
}

/// Whether a user record is the marker a person's interruption leaves.
pub(crate) fn is_interruption(turn_origin: Option<&str>, text: &str) -> bool {
    turn_origin.is_none() && text.trim_start().starts_with(INTERRUPTION_MARKER_PREFIX)
}

/// The reason an API error record gives: its text, at most
/// [`FAILURE_SUMMARY_MAX_BYTES`], or none when it holds no text.
pub(crate) fn failure_reason(content: &[AssistantContentBlock]) -> Option<String> {
    let mut text = String::new();
    for block in content {
        if let AssistantContentBlock::Known(KnownAssistantBlock::Text { text: part, .. }) = block {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(part);
        }
    }
    (!text.is_empty()).then(|| utf8_prefix(&text, FAILURE_SUMMARY_MAX_BYTES).to_owned())
}

/// The MCP server a tool name calls, when the name is `mcp__<server>__<tool>`
/// with a server that is not empty.
pub(crate) fn mcp_server(name: &str) -> Option<&str> {
    let (server, _tool) = name.strip_prefix(MCP_PREFIX)?.split_once("__")?;
    (!server.is_empty()).then_some(server)
}

/// One turn's end as a `system` row, made from the row the normalizer drew
/// for it (its ids, ordinal, time and provenance).
pub(crate) fn op(
    row: MessageRow,
    discriminator: &str,
    outcome: TurnEndOutcome,
    reason: Option<String>,
) -> Option<IngestOp> {
    let entry = TimelineEntry {
        timeline_id: row.timeline_id,
        session_id: row.session_id,
        ordinal: row.ordinal,
        group: TimelineGroup {
            id: discriminator.to_owned(),
            kind: GroupKind::SystemCycle,
            derivation: GroupDerivation::Native,
        },
        response: None,
        block_index: None,
        native_id: row.uuid,
        parent_native_id: row.parent_uuid,
        at: row.ts,
        model: None,
        effort: None,
        body: TimelineBody::Notice {
            notice: Notice::TurnEnded { outcome, reason },
        },
        parent_tool_native_id: None,
        usage: TokenSnapshot::default(),
        cost: None,
        provenance: Provenance {
            agent_version: row.agent_version,
            src_cursor: row.src_cursor,
            src_offset: row.src_offset,
        },
    };
    entry
        .validate()
        .is_ok()
        .then(|| IngestOp::Message(Box::new(entry)))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_terminal_stop_reason_finishes_and_a_synthetic_record_ends_nothing() {
        for reason in TERMINAL_STOP_REASONS {
            assert!(finishes(Some(reason), "claude-opus-5"), "{reason}");
            assert!(!finishes(Some(reason), SYNTHETIC_MODEL), "{reason}");
        }
        for reason in [None, Some("tool_use"), Some("pause_turn"), Some("")] {
            assert!(!finishes(reason, "claude-opus-5"), "{reason:?}");
        }
    }

    #[test]
    fn both_spellings_of_the_marker_are_an_interruption_without_a_turn_origin() {
        for text in [
            "[Request interrupted by user]",
            "  [Request interrupted by user for tool use]",
        ] {
            assert!(is_interruption(None, text), "{text}");
            assert!(!is_interruption(Some("hook"), text), "{text}");
        }
        assert!(!is_interruption(
            None,
            "Please [Request interrupted by user]"
        ));
        assert!(!is_interruption(None, ""));
    }

    #[test]
    fn an_mcp_name_gives_its_server_and_any_other_name_gives_none() {
        assert_eq!(mcp_server("mcp__notes__add"), Some("notes"));
        assert_eq!(mcp_server("mcp__notes__a__b"), Some("notes"));
        for name in [
            "mcp__x",
            "mcp____y",
            "Bash",
            "mcp_notes__add",
            "MCP__notes__add",
        ] {
            assert_eq!(mcp_server(name), None, "{name}");
        }
    }

    #[test]
    fn a_failure_reason_is_bounded_on_a_character_boundary() {
        let long = "é".repeat(FAILURE_SUMMARY_MAX_BYTES);
        let block: AssistantContentBlock =
            serde_json::from_value(serde_json::json!({"type": "text", "text": long})).unwrap();
        let reason = failure_reason(&[block]).unwrap();
        assert!(reason.len() <= FAILURE_SUMMARY_MAX_BYTES);
        assert!(reason.len() > FAILURE_SUMMARY_MAX_BYTES - 2);
        assert_eq!(failure_reason(&[]), None);
    }
}
