//! `GET /api/spend` (ARCHITECTURE §4.1.3): what sessions used and what it cost
//! at list prices, in any window and in steps of it.

use serde::{Deserialize, Serialize};

pub use rosetta_store::spend::{
    SpendFigure, SpendKind, SpendKinds, SpendMember, SpendModel, SpendSession, SpendStep,
    SpendTokens,
};

use crate::Ms;

/// The prices every cost here was worked out with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SpendPrices {
    /// Their version, as `/api/pricing` names it. Another one: costs changed.
    pub name: String,
    /// When they last changed, `YYYY-MM-DD`.
    pub date: String,
}

/// One answer for the sessions that were asked, or for every root session
/// with activity or spend in the window, newest activity first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SpendResponse {
    pub as_of_ms: Ms,
    /// The window holds what happened from `since_ms` up to, and without,
    /// `until_ms`.
    pub since_ms: Ms,
    pub until_ms: Ms,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub step_ms: Option<Ms>,
    pub prices: SpendPrices,
    /// Not every session is here: there were more than one answer holds, or a
    /// store is still being built.
    pub truncated: bool,
    pub sessions: Vec<SpendSession>,
}
