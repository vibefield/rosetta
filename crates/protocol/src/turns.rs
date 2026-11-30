//! A conversation read by turns (`rosetta_store::turn_read`), on the wire.
//!
//! Three routes, each opened by a grant for its session:
//! `/api/sessions/{id}/turns` answers a [`TurnPage`],
//! `/api/sessions/{id}/turns/outline` a [`TurnOutline`], and
//! `/api/sessions/{id}/turns/{key}/rows` a [`crate::TimelinePage`] of one
//! turn's rows. The session socket's opt-in turns view
//! (`/ws/sessions/{id}?view=turns`) sends `turns_snapshot` and
//! `turn_changed` ([`crate::ServerFrame`]) between today's `hello`,
//! `caught_up`, `resync` and `error`. A client that does not ask for the view
//! gets today's frames byte for byte.
//!
//! Pages keep the exact-watermark rule: the next older page passes
//! `before = turns[0].first_ordinal` with the same `watermark`, and a watermark
//! that is not the session's current one answers
//! [`crate::ErrorCode::CursorExpired`], never a rebase.

use serde::{Deserialize, Serialize};

use crate::{ConversationTurn, TurnMark};

/// `GET /api/sessions/{id}/turns`: the newest turns before a point, oldest
/// first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct TurnPage {
    pub session_id: String,
    /// The projection generation the page was read at; the next page binds it.
    pub watermark: String,
    /// Oldest first.
    pub turns: Vec<ConversationTurn>,
    /// Older turns exist before `turns[0]`.
    pub more_before: bool,
    /// The session's rows are behind the cold admission barrier: its turns are
    /// not public yet, so an empty `turns` does not mean "no turns".
    pub withheld: bool,
}

/// `GET /api/sessions/{id}/turns/outline`: every turn of the session, oldest
/// first, as a mark.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct TurnOutline {
    pub session_id: String,
    pub watermark: String,
    pub turns: Vec<TurnMark>,
    /// As [`TurnPage::withheld`].
    pub withheld: bool,
}
