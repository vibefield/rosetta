//! An agent's file this process could not read.
//!
//! Whose fault a failed read is, is [`CaptureError::unreadable_source`]'s to
//! say. A pass that meets such a file counts it apart from one that vanished,
//! keeps its name and the system's error for whoever prints the runtime's
//! lines, and goes on with every other source. Nothing of the file is lost by
//! it: its cursor stays at the last record read, its session keeps its rows,
//! and a later pass that can read it reads the rest.

use rosetta_capture::CaptureError;

/// One file a pass could not read, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableFile {
    /// The path under the runtime's root the pass knows the file by: a
    /// transcript's rostered path, or the document or database that holds a
    /// member. A transcript composed of several files goes by its own path
    /// here, whichever of them failed.
    pub relative_path: String,
    /// The file that failed, as it was opened.
    pub file: String,
    /// What was being done, and the system's own error.
    pub reason: String,
}

impl UnreadableFile {
    /// `None` when the error is no fault of one file: the caller fails its
    /// pass with it, as ever.
    pub(crate) fn of(relative_path: &str, error: &CaptureError) -> Option<Self> {
        let CaptureError::Io {
            operation,
            path,
            source,
        } = error
        else {
            return None;
        };
        error.unreadable_source().then(|| Self {
            relative_path: relative_path.to_owned(),
            file: path.clone(),
            reason: format!("{operation}: {source}"),
        })
    }
}

impl std::fmt::Display for UnreadableFile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} ({})", self.file, self.reason)
    }
}

/// How many distinct files `lists` name: the metadata phase and the stream
/// phase may both have met the same one.
pub fn distinct_unreadable<'a>(lists: impl IntoIterator<Item = &'a UnreadableFile>) -> usize {
    let files: std::collections::BTreeSet<&str> =
        lists.into_iter().map(|file| file.file.as_str()).collect();
    files.len()
}
