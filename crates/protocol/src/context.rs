//! What a session's context window holds, as the wire says it.
//!
//! A read grant for the session opens the route, as it opens the session's
//! text: `GET /api/sessions/{id}/context` answers a
//! [`SessionContextResponse`]. The daemon reads the agent's own record when it
//! is asked and keeps nothing of it in a store.

use serde::{Deserialize, Serialize};

pub use rosetta_core::context::{
    ContextEntry, ContextEntryKind, ContextItem, ContextPart, ContextPartId, ContextReading,
    ContextScope, ContextServerState, ContextUnavailable,
};

/// `GET /api/sessions/{id}/context`: the window by part, or why nobody can say.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum SessionContextResponse {
    Read {
        reading: ContextReading,
    },
    /// `retryable` false: there is no use in asking again. A reader that does
    /// not know the `reason` goes by it.
    Unavailable {
        reason: ContextUnavailable,
        retryable: bool,
    },
}
