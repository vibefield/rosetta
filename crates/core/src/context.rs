//! What a session's context window held at its model's last request, part by
//! part. Every agent divides its window in its own way; a reader folds that
//! into the five parts below, keeps the agent's own names, and closes on the
//! model's own count.
//!
//! Names, paths and numbers alone: no text of a prompt, a reply, a tool's
//! result or a file. A program the agent started could have written any of
//! them, so they are shown and nothing acts on them.

use serde::{Deserialize, Serialize};

/// The parts, in the order a window is filled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum ContextPartId {
    System,
    Mcp,
    Skills,
    Instructions,
    Conversation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum ContextEntryKind {
    /// A piece the agent divides its window by.
    Section,
    /// An MCP server.
    Server,
    /// The skills of one source.
    Skills,
    /// A file of instructions.
    File,
}

/// Whose the skills or the file are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum ContextScope {
    Agent,
    User,
    Project,
    Plugin,
    Managed,
}

/// Why a server lends nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum ContextServerState {
    Pending,
    Failed,
    NeedsAuth,
    Disabled,
}

/// A server's tool, or a source's skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ContextItem {
    pub name: String,
    /// Absent: the agent gives no figure for it alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub tokens: Option<u64>,
    /// What it does, in its author's own line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub about: Option<String>,
    /// A skill's own file, by its absolute path. Absent: it is a tool, or
    /// nobody says where the skill lies. Nobody looked whether a file stands
    /// there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub path: Option<String>,
}

/// One thing in a part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ContextEntry {
    pub kind: ContextEntryKind,
    /// A section's id (`builtin-tools`, `system-prompt`, `tool-results`, …), a
    /// server's or a plugin's own name, a file's absolute path. Skills of no
    /// plugin are named by their `scope`.
    pub name: String,
    /// Absent: the agent does not say, or it is a section or a server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub scope: Option<ContextScope>,
    /// Absent: the agent gives no figure for it alone, or it is held back and
    /// only its name is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub tokens: Option<u64>,
    /// Absent: the server is connected, or the agent does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub state: Option<ContextServerState>,
    /// A server's tools, a source's skills. Absent: the agent names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub holds: Option<Vec<ContextItem>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ContextPart {
    pub id: ContextPartId,
    /// Absent: the agent gives no figure for the part alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub tokens: Option<u64>,
    /// How many servers, skills or files, where the agent counts them and
    /// names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub count: Option<u32>,
    /// Empty beside no `tokens` and no `count`: the part holds nothing.
    pub entries: Vec<ContextEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ContextReading {
    /// What the model counted at its last request. Where every part has a
    /// figure, they add up to it.
    pub used_tokens: u64,
    pub window_tokens: u64,
    /// Where the agent makes room by itself. Absent: it waits until the
    /// window is full, or does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub compacts_at_tokens: Option<u64>,
    /// Each part once, in the order of [`ContextPartId`].
    pub parts: Vec<ContextPart>,
}

/// Why nobody can say what a session's window holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum ContextUnavailable {
    /// The daemon reads no window from this agent's records, or this session's
    /// are from before they told its parts.
    Unsupported,
    /// The agent's root holds no record of the session.
    Missing,
    /// The record holds no count by the model yet.
    Uncounted,
    /// The record is there and could not be read.
    Unreadable,
}
