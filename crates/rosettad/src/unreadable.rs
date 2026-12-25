//! What a person is told of the files a runtime could not read.
//!
//! A pass counts such a file and goes on without it, so nothing but these
//! lines says which file it was and what the system answered.

use rosetta_pipeline::{MetaReport, StreamReport, UnreadableFile, distinct_unreadable};

/// Lines past this many files say only how many more there are.
const NAMED: usize = 5;

/// One line for each of the first few of `files`, by path and with the
/// system's error, and one for the rest.
fn notes<'f>(name: &str, files: impl IntoIterator<Item = &'f UnreadableFile>) -> Vec<String> {
    let mut distinct: Vec<&UnreadableFile> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for file in files {
        if seen.insert(file.file.as_str()) {
            distinct.push(file);
        }
    }
    let mut notes: Vec<String> = distinct
        .iter()
        .take(NAMED)
        .map(|file| format!("{name}: cannot read {file}; left as it is until it can be read"))
        .collect();
    if distinct.len() > NAMED {
        notes.push(format!(
            "{name}: cannot read {} more files",
            distinct.len() - NAMED
        ));
    }
    notes
}

/// Name on stderr the files `files` holds.
pub(crate) fn say<'f>(name: &str, files: impl IntoIterator<Item = &'f UnreadableFile>) {
    for note in notes(name, files) {
        eprintln!("{note}");
    }
}

/// The files a build's two phases could not read. Both may have met one.
pub(crate) fn of<'r>(
    meta: &'r MetaReport,
    stream: &'r StreamReport,
) -> impl Iterator<Item = &'r UnreadableFile> {
    meta.unreadable.iter().chain(&stream.unreadable)
}

/// The strict gate's failure for them, if there are any.
pub(crate) fn failure(name: &str, meta: &MetaReport, stream: &StreamReport) -> Option<String> {
    let files = distinct_unreadable(of(meta, stream));
    (files > 0).then(|| format!("{name} could not read {files} files"))
}

/// Keep `files`, met by a later check or inventory of a runtime, for the gate
/// at the end of its build: each file once, however often it is met.
pub(crate) fn hold(stream: &mut StreamReport, files: Vec<UnreadableFile>) {
    for file in files {
        if !stream.unreadable.iter().any(|held| held.file == file.file) {
            stream.files_unreadable += 1;
            stream.unreadable.push(file);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, operation: &str) -> UnreadableFile {
        UnreadableFile {
            relative_path: name.to_string(),
            file: format!("/root/{name}"),
            reason: format!("{operation}: Permission denied (os error 13)"),
        }
    }

    #[test]
    fn the_first_few_files_are_named_and_the_rest_counted() {
        let meta = MetaReport {
            unreadable: vec![file("a", "opening")],
            ..MetaReport::default()
        };
        let mut stream = StreamReport::default();
        hold(
            &mut stream,
            vec![file("a", "reading"), file("b", "opening")],
        );
        hold(&mut stream, vec![file("b", "opening")]);
        assert_eq!(stream.files_unreadable, 2);
        assert_eq!(
            notes("codex", of(&meta, &stream)),
            [
                "codex: cannot read /root/a (opening: Permission denied (os error 13)); \
                 left as it is until it can be read",
                "codex: cannot read /root/b (opening: Permission denied (os error 13)); \
                 left as it is until it can be read",
            ]
        );
        assert_eq!(
            failure("codex", &meta, &stream).as_deref(),
            Some("codex could not read 2 files")
        );
        assert_eq!(
            failure("codex", &MetaReport::default(), &StreamReport::default()),
            None
        );

        let many: Vec<_> = (0..8).map(|n| file(&n.to_string(), "opening")).collect();
        let lines = notes("codex", &many);
        assert_eq!(lines.len(), 6);
        assert_eq!(lines[5], "codex: cannot read 3 more files");
    }
}
