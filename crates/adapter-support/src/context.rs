//! Where an agent's own records say what a session's context window holds,
//! and what their bytes mean. The adapter names the record and folds it;
//! whoever asks opens the file, read-only, when somebody asks.

use std::path::Path;

use rosetta_core::context::{ContextReading, ContextUnavailable};

/// What a fold answers: the window by part, or why there is none to show.
pub type ContextAnswer = Result<ContextReading, ContextUnavailable>;

pub struct ContextSource {
    /// The native id of the session whose own record a path is, from its name
    /// alone (relative to the agent's root). `None`: it is no such record.
    pub session_of: fn(&str) -> Option<String>,
    pub record: ContextRecord,
}

pub enum ContextRecord {
    /// A file of lines the agent only adds to.
    Transcript(TranscriptContext),
    /// A database of the session's own.
    Database(DatabaseContext),
}

/// A transcript is read from its last line that fills the window anew, and
/// the next time from where the last read ended. A line that is not whole yet
/// waits for the next read.
pub struct TranscriptContext {
    /// Whether a line that begins so (at most its first [`LINE_HEAD`] bytes)
    /// fills the window anew, so that nothing before it is in there. A long
    /// file is searched for the last one from its end.
    pub fills: fn(&[u8]) -> bool,
    /// An empty window, of an agent that keeps its data in this folder.
    pub fold: fn(&Path) -> Box<dyn ContextFold>,
}

/// How much of a line [`TranscriptContext::fills`] is shown.
pub const LINE_HEAD: usize = 256;

/// Takes a transcript's lines, oldest first, and keeps figures and names, no
/// text of a conversation.
pub trait ContextFold: Send {
    fn line(&mut self, line: &[u8]);
    fn answer(&self) -> ContextAnswer;
}

/// A database is asked one statement each time, in place.
pub struct DatabaseContext {
    pub sql: &'static str,
    /// Gets the statement's rows in their order, each a JSON object by column
    /// name with a blob as `{"$base64": "…"}`, as every read of an agent's
    /// database gives them.
    pub read: fn(&[String]) -> ContextAnswer,
}
