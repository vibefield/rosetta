//! A conversation read by turns: the shapes of the turn read and its bounds.
//!
//! A turn runs from an opener (a `user` row, or a row whose group is a
//! `human_turn` or a `parent_invocation`) to the row before the next opener;
//! rows before a session's first opener form one turn with no prompt. Its key
//! is the opener's `timeline_id` (a prompt-less first turn: its first row's),
//! stable across pages and live changes.
//!
//! A turn carries its prompt and its parts whole, in ordinal order: each reply,
//! each request (a question or a permission request), each compaction, and
//! one `run` for every stretch of anything else between them (tools,
//! thinking, collaboration, other notices), drawn as its digest. A
//! `turn_ended` notice is never a part: it is the turn's outcome. The counts of
//! a turn cover its whole range even when parts were left out, so a turn of
//! 2,000 rows costs the same to send closed as a turn of 2.
//!
//! Nothing here is stored: the read folds the canonical `message` rows at read
//! time (`query`). These are the shapes it answers with; the protocol serves
//! them as they are.

use rosetta_core::rows::Ms;
use rosetta_core::timeline::AttachmentRef;
use rosetta_core::{TimelineEntry, ToolActionKind};
use serde::{Deserialize, Serialize};

/// At most this many parts are sent per turn, the newest kept; the rest are
/// counted in [`ConversationTurn::parts_omitted`].
pub const TURN_PARTS_MAX: usize = 64;
/// At most this many media are sent per run; the rest are counted in
/// [`TurnRun::media_omitted`].
pub const RUN_MEDIA_MAX: usize = 16;
/// A turn's outline preview is at most this many bytes of its prompt, cut on a
/// character boundary.
pub const TURN_PREVIEW_MAX_BYTES: usize = 160;

/// One turn of a session: its prompt, its parts and the digest of the whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ConversationTurn {
    /// The opener's `timeline_id`; a prompt-less first turn: its first row's.
    pub key: String,
    pub session_id: String,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub first_ordinal: i64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub last_ordinal: i64,
    /// The opener's row; `None` for the rows before a session's first opener.
    pub prompt: Option<TimelineEntry>,
    /// In ordinal order; at most [`TURN_PARTS_MAX`], the newest kept.
    pub parts: Vec<TurnPart>,
    /// How many of the turn's oldest parts were left out of `parts`.
    pub parts_omitted: u32,
    /// Tool-use rows of the whole turn.
    pub tools: u32,
    /// Of those, the calls whose tool namespace is `mcp`, by server, sorted by
    /// server.
    pub mcp: Vec<McpCalls>,
    /// Tool-use rows of the whole turn by their canonical kind.
    pub kinds: Vec<KindCount>,
    pub thoughts: u32,
    /// Tools that failed, were denied or timed out, and runtime-error notices.
    pub failed: u32,
    /// Tools still pending or running.
    pub running: u32,
    /// The earliest and latest activity of the turn's rows (each row's own
    /// activity bounds, else its time).
    pub first_at: Option<Ms>,
    pub last_at: Option<Ms>,
    pub outcome: TurnOutcome,
}

/// One part of a turn. Rows are whole; a run is its digest, opened in place by
/// reading the turn's rows over its range. A reader skips a `kind` it does not
/// know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum TurnPart {
    /// An agent row.
    Reply { row: Box<TimelineEntry> },
    /// A question tool row, or a `permission_requested` notice.
    Request { row: Box<TimelineEntry> },
    /// The compaction summary row, or its notice when no summary follows.
    Compaction { row: Box<TimelineEntry> },
    /// A maximal stretch of every other row between the parts around it.
    Run { run: TurnRun },
}

/// The digest of one run of a turn: what lay between its rows' parts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct TurnRun {
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub first_ordinal: i64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub last_ordinal: i64,
    pub first_at: Option<Ms>,
    pub last_at: Option<Ms>,
    pub tools: u32,
    pub mcp: Vec<McpCalls>,
    pub kinds: Vec<KindCount>,
    pub thoughts: u32,
    pub failed: u32,
    pub running: u32,
    /// The media the run's tool rows presented; at most [`RUN_MEDIA_MAX`].
    pub media: Vec<TurnMedia>,
    pub media_omitted: u32,
}

/// Calls to one MCP server: a tool row whose namespace is `mcp`, by its
/// provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct McpCalls {
    pub server: String,
    pub calls: u32,
}

/// Tool rows of one canonical kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct KindCount {
    pub kind: ToolActionKind,
    pub count: u32,
}

/// One medium a run's tool row presented, by the row that holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct TurnMedia {
    pub timeline_id: String,
    pub attachment: AttachmentRef,
}

/// How a turn stands: from its last `turn_ended` notice when it has one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct TurnOutcome {
    pub state: TurnState,
    /// The end's own words, for a failed or stopped turn that gave some.
    pub reason: Option<String>,
    /// When the end was recorded.
    pub at: Option<Ms>,
}

/// `finished`, `failed`, `stopped`: the turn's last recorded end says so.
/// Without one: `open` while the turn is the session's newest; `cut_off` when
/// a later turn of the session has a recorded end; otherwise `unknown` (an
/// agent that records no ends). A reader reads a state it does not know as
/// `unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum TurnState {
    Finished,
    Failed,
    Stopped,
    CutOff,
    Open,
    Unknown,
}

/// One turn in a session's outline: its range, its bounds and a preview of
/// its prompt, for jumping between prompts and for a windowed list's length.
/// A turn's place in the outline is its position in the list; it is never on
/// the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct TurnMark {
    pub key: String,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub first_ordinal: i64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub last_ordinal: i64,
    pub first_at: Option<Ms>,
    pub last_at: Option<Ms>,
    /// At most [`TURN_PREVIEW_MAX_BYTES`] of the prompt, cut on a character
    /// boundary; `None` for a turn with no prompt text.
    pub preview: Option<String>,
    pub state: TurnState,
    /// Media presented in the whole turn.
    pub media: u32,
}

mod query;
// The read's functions live in `query`; the allowance covers the moment it
// exports none.
#[allow(unused_imports)]
pub use query::*;

#[cfg(test)]
mod tests {
    use rosetta_core::timeline::{
        AttachmentKind, AttachmentSource, CanonicalText, CorrelationDerivation, GroupDerivation,
        GroupKind, Notice, Provenance, TimelineBody, TimelineGroup, ToolInteraction,
    };
    use rosetta_core::{ProjectionAsset, TokenSnapshot};
    use serde_json::json;

    use super::*;

    fn row(timeline_id: &str, ordinal: i64, kind: GroupKind, body: TimelineBody) -> TimelineEntry {
        TimelineEntry {
            timeline_id: timeline_id.into(),
            session_id: "s1".into(),
            ordinal,
            group: TimelineGroup {
                id: "g1".into(),
                kind,
                derivation: GroupDerivation::Native,
            },
            response: None,
            block_index: None,
            native_id: None,
            parent_native_id: None,
            at: Some(1_000 + ordinal),
            model: None,
            effort: None,
            body,
            parent_tool_native_id: None,
            usage: TokenSnapshot::default(),
            cost: None,
            provenance: Provenance {
                agent_version: None,
                src_cursor: None,
                src_offset: None,
            },
        }
    }

    fn text(value: &str) -> Option<CanonicalText> {
        Some(CanonicalText::inline(value).unwrap())
    }

    fn picture() -> AttachmentRef {
        let asset = ProjectionAsset::new("image/png", b"\x89PNG\r\n\x1a\nturn".to_vec()).unwrap();
        AttachmentRef::new(
            "image-0",
            AttachmentKind::Image,
            AttachmentSource::Asset {
                asset: asset.reference(),
            },
        )
    }

    /// One part of each kind, the wire names of every field, and the rows
    /// carried whole as the timeline serves them.
    #[test]
    fn a_turn_serializes_with_the_wire_names_and_one_part_of_each_kind() {
        let prompt = row(
            "t-41",
            812,
            GroupKind::HumanTurn,
            TimelineBody::User {
                text: text("Add the notes tool"),
                attachments: vec![],
            },
        );
        let question = row(
            "t-42",
            814,
            GroupKind::AgentCycle,
            TimelineBody::ToolUse {
                tool: Box::new(ToolInteraction::unknown(
                    "toolu_q",
                    CorrelationDerivation::NativeId,
                    "ask",
                )),
            },
        );
        let summary = row(
            "t-43",
            820,
            GroupKind::SystemCycle,
            TimelineBody::Notice {
                notice: Notice::Compaction { reason: None },
            },
        );
        let reply = row(
            "t-44",
            846,
            GroupKind::AgentCycle,
            TimelineBody::Agent {
                text: text("Done."),
                attachments: vec![],
                citations: vec![],
            },
        );
        let turn = ConversationTurn {
            key: "t-41".into(),
            session_id: "s1".into(),
            first_ordinal: 812,
            last_ordinal: 847,
            prompt: Some(prompt.clone()),
            parts: vec![
                TurnPart::Request {
                    row: Box::new(question.clone()),
                },
                TurnPart::Compaction {
                    row: Box::new(summary.clone()),
                },
                TurnPart::Run {
                    run: TurnRun {
                        first_ordinal: 821,
                        last_ordinal: 845,
                        first_at: Some(1_764_099_960_000),
                        last_at: Some(1_764_099_990_000),
                        tools: 9,
                        mcp: vec![McpCalls {
                            server: "notes".into(),
                            calls: 2,
                        }],
                        kinds: vec![
                            KindCount {
                                kind: ToolActionKind::FileChange,
                                count: 2,
                            },
                            KindCount {
                                kind: ToolActionKind::Shell,
                                count: 5,
                            },
                        ],
                        thoughts: 3,
                        failed: 1,
                        running: 0,
                        media: vec![TurnMedia {
                            timeline_id: "t-45".into(),
                            attachment: picture(),
                        }],
                        media_omitted: 4,
                    },
                },
                TurnPart::Reply {
                    row: Box::new(reply.clone()),
                },
            ],
            parts_omitted: 1,
            tools: 10,
            mcp: vec![McpCalls {
                server: "notes".into(),
                calls: 2,
            }],
            kinds: vec![KindCount {
                kind: ToolActionKind::Question,
                count: 1,
            }],
            thoughts: 3,
            failed: 1,
            running: 0,
            first_at: Some(1_764_099_950_000),
            last_at: Some(1_764_100_000_000),
            outcome: TurnOutcome {
                state: TurnState::CutOff,
                reason: None,
                at: None,
            },
        };
        let entry = |row: &TimelineEntry| serde_json::to_value(row).unwrap();
        let expected = json!({
            "key": "t-41",
            "session_id": "s1",
            "first_ordinal": 812,
            "last_ordinal": 847,
            "prompt": entry(&prompt),
            "parts": [
                {"kind": "request", "row": entry(&question)},
                {"kind": "compaction", "row": entry(&summary)},
                {"kind": "run", "run": {
                    "first_ordinal": 821,
                    "last_ordinal": 845,
                    "first_at": 1_764_099_960_000_i64,
                    "last_at": 1_764_099_990_000_i64,
                    "tools": 9,
                    "mcp": [{"server": "notes", "calls": 2}],
                    "kinds": [
                        {"kind": "file_change", "count": 2},
                        {"kind": "shell", "count": 5},
                    ],
                    "thoughts": 3,
                    "failed": 1,
                    "running": 0,
                    "media": [{"timeline_id": "t-45", "attachment": serde_json::to_value(picture()).unwrap()}],
                    "media_omitted": 4,
                }},
                {"kind": "reply", "row": entry(&reply)},
            ],
            "parts_omitted": 1,
            "tools": 10,
            "mcp": [{"server": "notes", "calls": 2}],
            "kinds": [{"kind": "question", "count": 1}],
            "thoughts": 3,
            "failed": 1,
            "running": 0,
            "first_at": 1_764_099_950_000_i64,
            "last_at": 1_764_100_000_000_i64,
            "outcome": {"state": "cut_off", "reason": null, "at": null},
        });
        let wire = serde_json::to_value(&turn).unwrap();
        assert_eq!(wire, expected);
        assert_eq!(
            serde_json::from_value::<ConversationTurn>(wire).unwrap(),
            turn
        );
    }

    #[test]
    fn turn_states_and_marks_use_the_wire_vocabulary() {
        let states = [
            (TurnState::Finished, "finished"),
            (TurnState::Failed, "failed"),
            (TurnState::Stopped, "stopped"),
            (TurnState::CutOff, "cut_off"),
            (TurnState::Open, "open"),
            (TurnState::Unknown, "unknown"),
        ];
        for (state, word) in states {
            assert_eq!(serde_json::to_value(state).unwrap(), json!(word));
            assert_eq!(
                serde_json::from_value::<TurnState>(json!(word)).unwrap(),
                state
            );
        }

        let mark = TurnMark {
            key: "t-41".into(),
            first_ordinal: 812,
            last_ordinal: 847,
            first_at: Some(1_764_099_950_000),
            last_at: None,
            preview: Some("Add the notes tool".into()),
            state: TurnState::Open,
            media: 2,
        };
        let wire = serde_json::to_value(&mark).unwrap();
        assert_eq!(
            wire,
            json!({
                "key": "t-41", "first_ordinal": 812, "last_ordinal": 847,
                "first_at": 1_764_099_950_000_i64, "last_at": null,
                "preview": "Add the notes tool", "state": "open", "media": 2,
            })
        );
        assert_eq!(serde_json::from_value::<TurnMark>(wire).unwrap(), mark);
        assert_eq!(
            (TURN_PARTS_MAX, RUN_MEDIA_MAX, TURN_PREVIEW_MAX_BYTES),
            (64, 16, 160)
        );
    }
}
