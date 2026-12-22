//! What sessions used and what it cost at list prices (docs/ARCHITECTURE.md
//! §4.1.3): the shapes of the one spend read. The protocol serves them as they
//! are.
//!
//! A part and its whole come from the same usage records, so steps, models,
//! members and kinds each add up to the figure above them, in tokens and in
//! dollars. Dollars are exact pico-USD until they are written here in
//! micro-USD.

use rosetta_core::rows::Ms;
use serde::{Deserialize, Serialize};

mod read;
mod worked;

pub use read::{SpendAsk, roots_with_usage, session_spend};

/// Subagents with a member of their own; the rest are one member together. A
/// session can have thousands.
pub const MAX_SUBAGENTS: usize = 40;

/// Tokens by the six kinds that never overlap. A kind the agent never reports
/// is 0.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SpendTokens {
    /// Prompt tokens neither read from a cache nor written to one.
    pub input: i64,
    pub cache_write: i64,
    /// Prompt tokens written to a cache for an hour.
    pub cache_write_1h: i64,
    pub cache_read: i64,
    /// Without thinking.
    pub output: i64,
    pub thinking: i64,
}

/// What a session, or a part of it, used.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SpendFigure {
    pub tokens: SpendTokens,
    /// At list prices. Absent: it used tokens and none of them has a price,
    /// which is never $0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub cost_micro_usd: Option<i64>,
    /// Asked with `split=kind`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub by_kind: Option<SpendKinds>,
    /// Tokens the prices do not cover. Above 0, the cost is "at least".
    pub unpriced_tokens: i64,
    /// Replies whose output was never recorded. Above 0, both the tokens and
    /// the cost are "at least".
    pub unrecorded_output: i64,
}

/// A figure by kind. The kinds add up to it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SpendKinds {
    pub input: SpendKind,
    /// Both lifetimes of cache write.
    pub cache_write: SpendKind,
    pub cache_read: SpendKind,
    /// Thinking included.
    pub output: SpendKind,
    /// Dollars that belong to no token kind: web searches, per-request fees,
    /// and what an agent's own saved total adds, which it gives as one amount.
    /// It holds no tokens.
    pub other: SpendKind,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SpendKind {
    pub tokens: i64,
    /// Absent: none of these tokens has a price of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub cost_micro_usd: Option<i64>,
}

/// One model's part of the window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SpendModel {
    /// The model as the agent recorded it, `unknown` when it named none.
    pub model: String,
    #[serde(flatten)]
    pub figure: SpendFigure,
}

/// The root's own part of the window, one subagent's, or the rest of the
/// subagents' together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SpendMember {
    /// Absent where `others` stands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub id: Option<String>,
    pub root: bool,
    /// How many subagents this last member holds together: those after the
    /// [`MAX_SUBAGENTS`] that each have a member of their own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub others: Option<u32>,
    /// What a subagent is called: its type in Claude Code (`Explore`), or its
    /// name. Absent on the root, and where nothing names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub kind: Option<String>,
    /// The model that used the most of its tokens in the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub model: Option<String>,
    /// Its own working time in the window, asked with `worked=true`. Members
    /// work side by side, so these do not add up to the session's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub worked_ms: Option<Ms>,
    #[serde(flatten)]
    pub figure: SpendFigure,
    /// Asked with `step_ms`, oldest first. The members' steps add up to the
    /// session's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub steps: Option<Vec<SpendStep>>,
}

/// What one step of the window holds. A step with nothing in it is left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SpendStep {
    /// Where the step begins, a whole multiple of `step_ms`. The first can
    /// begin before the window; it holds only what the window does.
    pub at_ms: Ms,
    /// All six kinds together.
    pub tokens: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub cost_micro_usd: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub by_kind: Option<SpendKinds>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub worked_ms: Option<Ms>,
}

/// One root session and its subagents: its whole life, and what of it fell in
/// the window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SpendSession {
    pub id: String,
    /// The agent's kind: `claude-code`, `codex`, …
    pub runtime: String,
    /// Its first and last recorded activity, its subagents' included. Absent
    /// while it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub first_ms: Option<Ms>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub last_ms: Option<Ms>,
    /// Its whole life, whatever the window.
    pub total: SpendFigure,
    /// The window's part. `models`, `members` and `steps` each add up to it.
    pub window: SpendFigure,
    /// Costliest first.
    pub models: Vec<SpendModel>,
    /// Asked with `members=true`: the root, then the subagents with anything in
    /// the window, costliest first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub members: Option<Vec<SpendMember>>,
    /// Asked with `worked=true`: how long the root or any subagent was in a
    /// turn inside the window. Turns that overlap count once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub worked_ms: Option<Ms>,
    /// Asked with `step_ms`, oldest first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub steps: Option<Vec<SpendStep>>,
}
