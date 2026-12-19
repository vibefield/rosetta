//! Whether agents still hold the sessions a daemon has read.
//!
//! A daemon keeps every session it read, whether or not the agent that wrote
//! it still has it: an agent clears its own old sessions, a person deletes
//! one, and an index can be opened on a machine the agent never ran on. An
//! agent can continue a session only from its own copy, so a host asks here
//! before it offers that.
//!
//! Route (bearer only; a session grant is refused):
//! `GET /api/session-sources?session_id=a,b` answers a
//! [`SessionSourcesResponse`].

use serde::{Deserialize, Serialize};

/// One session's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SessionSource {
    /// The canonical session id that was asked.
    pub session_id: String,
    /// Whether the session's own transcript is in its agent's root on this
    /// machine now, under a name of that agent's: plain, compressed or
    /// archived. `true`: it is. `false`: every transcript in the root was
    /// named and none is this session's (a root that does not exist holds
    /// none). `null`: the daemon cannot say, because the agent keeps its
    /// sessions as rows of a shared database, a name in the root did not say
    /// whose it is, the root could not be walked whole, or no walk can be
    /// made here. Treat `null` as unknown, never as absent.
    pub present: Option<bool>,
}

/// `GET /api/session-sources`: one row per asked session the daemon holds, in
/// the order asked. A session it does not hold is left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SessionSourcesResponse {
    pub sources: Vec<SessionSource>,
}
