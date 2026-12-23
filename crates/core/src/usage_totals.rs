//! Agent-reported cumulative usage, independent of request-level accounting.

use serde::{Deserialize, Serialize};

use crate::Ms;

/// One reading of a counter that runs over a session and everything beneath
/// it. Never an additive sample: the store holds it against the requests
/// recorded in the same span and adds only what those don't hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionUsageTotals {
    pub session_id: String,
    /// When the counter started. With the session, it says which counter this
    /// is: a later reading of the same one includes the earlier.
    pub since: Ms,
    /// When the counter was read: its figures cover requests up to here.
    pub ts: Ms,
    pub models: Vec<ModelUsageTotal>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsageTotal {
    pub model: String,
    pub input: i64,
    /// Includes thinking, unlike TokenSnapshot::output.
    pub output: i64,
    pub thinking: Option<i64>,
    pub cache_read: i64,
    /// All cache writes; the cumulative source may not retain their TTLs.
    pub cache_write: i64,
    pub web_searches: i64,
    /// The agent's estimate, never provider-billed money. Without one, what
    /// the reading adds is priced from the catalog.
    pub estimated_pico_usd: Option<i64>,
    /// What the provider charged for all of it, when it says.
    pub billed_pico_usd: Option<i64>,
    /// How many of the requests nothing else records, when the agent says:
    /// their average prompt picks the catalog's price tier.
    pub own_requests: Option<i64>,
}
