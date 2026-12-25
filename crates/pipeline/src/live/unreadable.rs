//! The files a live runner could not read, and when it tries them again.
//!
//! A hint or movement brings a source back as it brings any other. That is
//! not enough here: a file made readable changes neither its size nor its
//! modification time, so where the watcher did not say so no poll would ever
//! nominate it. Each poll therefore tries the first byte of the files that
//! gave none, which costs one open each and reads nothing else. A file that
//! gives it and fails all the same (a bad sector, a database whose folder
//! refuses SQLite's log) is tried again when it moves or is gone, on a hint,
//! at the next start, and once every [`TRY_AFTER_POLLS`] polls.
//!
//! Where some folders or sessions are left out, one such file can keep
//! sessions waiting that no roster entry stands for any more
//! ([`AdmissionSources::is_waited_for`]), and one that other transcripts
//! continue may be read by no plan. A try is then a whole inventory, the only
//! pass that makes use of it.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;

use rosetta_adapter_support::AgentAdapter;
use rosetta_capture::input::InputSource;

use super::LiveRunner;
use super::hints::{map_hint, physical_snapshot_path, snapshot_alias};
use crate::UnreadableFile;
use crate::meta::{AdmissionSources, SessionFile};

/// How many polls apart a file that opens and cannot be read is tried again
/// while nothing says that it changed: a try can cost an inventory. At the
/// daemon's own poll interval that is every ten minutes.
const TRY_AFTER_POLLS: u32 = 20;

/// By the path a hint names each by: a transcript's rostered path, or the
/// database or document its members are read from.
#[derive(Debug, Default)]
pub(super) struct Unreadable {
    held: BTreeMap<String, Held>,
    /// The entries nobody has been told of yet.
    unsaid: Vec<UnreadableFile>,
}

#[derive(Debug)]
struct Held {
    /// The file that failed, as it was opened: a database's log, or a file a
    /// transcript continues, is not the path the entry goes by.
    file: String,
    /// It does not give its first byte either.
    shut: bool,
    /// What stood at its path when it was last tried. While that is no file
    /// there is nothing to try.
    tried: Stands,
    /// Only the audit's full read failed. What an ordinary pass reads of the
    /// file is fine, so one that succeeds does not end the entry.
    audit_only: bool,
    /// The size and modification time a poll saw since the failure.
    seen: Option<(u64, i64)>,
    /// The polls since the last try.
    quiet_polls: u32,
}

/// The path an entry about `hinted` goes by.
fn entry(adapter: &dyn AgentAdapter, hinted: &str) -> String {
    snapshot_alias(adapter, hinted)
        .or_else(|| {
            adapter
                .transcript_location(hinted)
                .map(|location| location.logical_path)
        })
        .unwrap_or_else(|| hinted.to_owned())
}

/// Whether `file` still cannot be opened and read at its start. One that is
/// gone is not shut: the ordinary passes know what to do with it.
fn is_shut(file: &str) -> bool {
    let first = std::fs::File::open(file).and_then(|mut file| file.read(&mut [0_u8]));
    first.is_err_and(|error| error.kind() != std::io::ErrorKind::NotFound)
}

/// What a walk makes of a path. It names files alone, so the other two are
/// gone for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stands {
    File,
    /// A folder or a link, or its folder is none any more.
    NoFile,
    Nothing,
}

impl Stands {
    fn at(file: &str) -> Self {
        match std::fs::symlink_metadata(file) {
            Ok(there) if !there.is_file() => Self::NoFile,
            Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => Self::NoFile,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::Nothing,
            _ => Self::File,
        }
    }
}

impl Held {
    /// Whether the plan of `file` reads this one, held as `path`. A roster
    /// entry has the path its session was first read from, which may be a
    /// branch that no longer stands: its plan says what it reads.
    fn is_read_by(
        &self,
        file: &SessionFile,
        path: &str,
        adapter: &dyn AgentAdapter,
        root: &Path,
    ) -> bool {
        let Some(input) = &file.input else {
            return physical_snapshot_path(file).unwrap_or(&file.relative_path) == path;
        };
        let physical = Path::new(&self.file).strip_prefix(root).ok();
        let mut candidates = input.segments.iter().flat_map(|part| &part.candidates);
        candidates.any(|candidate| {
            Some(Path::new(&candidate.path)) == physical || entry(adapter, &candidate.path) == path
        })
    }

    /// Whether a pass of `file` reads this one to its end: it goes by the
    /// same path, or is the open end of its plan. Of a transcript its plan
    /// only continues it reads no more than the head.
    fn is_ended_by(
        &self,
        file: &SessionFile,
        path: &str,
        adapter: &dyn AgentAdapter,
        root: &Path,
    ) -> bool {
        let is_last = |input: &InputSource| {
            let last = input.segments.last().into_iter();
            last.flat_map(|part| &part.candidates)
                .any(|candidate| entry(adapter, &candidate.path) == path)
        };
        self.is_read_by(file, path, adapter, root)
            && (file.relative_path == path || file.input.as_ref().is_none_or(is_last))
    }
}

impl Unreadable {
    fn note(&mut self, file: UnreadableFile, said: bool, audit: bool) {
        let shut = is_shut(&file.file);
        let audit_only = audit && !shut;
        // What is not there gave no such error: it went after the read.
        let tried = match Stands::at(&file.file) {
            Stands::Nothing => Stands::File,
            stands => stands,
        };
        if let Some(held) = self.held.get_mut(&file.relative_path) {
            held.file = file.file;
            held.shut = shut;
            held.audit_only &= audit_only;
            // This was a try, whoever made it.
            held.tried = tried;
            held.quiet_polls = 0;
            return;
        }
        self.held.insert(
            file.relative_path.clone(),
            Held {
                file: file.file.clone(),
                shut,
                tried,
                audit_only,
                seen: None,
                quiet_polls: 0,
            },
        );
        if !said {
            self.unsaid.push(file);
        }
    }

    /// An inventory read the head of every file it rosters. What it could not
    /// read is held; an entry that its roster does not read and that is not
    /// among those is gone, or was read and is not used. One with a folder or
    /// a link in its place was not judged: no walk names those.
    pub(super) fn inventoried(
        &mut self,
        adapter: &dyn AgentAdapter,
        root: &Path,
        sources: &AdmissionSources,
        roster: &[SessionFile],
        said: bool,
    ) {
        if !self.held.is_empty() {
            let failed: BTreeSet<&str> = sources
                .unreadable()
                .map(|file| file.relative_path.as_str())
                .collect();
            self.held.retain(|path, held| {
                failed.contains(path.as_str())
                    || Stands::at(&held.file) == Stands::NoFile
                    || roster
                        .iter()
                        .any(|file| held.is_read_by(file, path, adapter, root))
            });
        }
        self.met(sources.unreadable().cloned(), said);
    }

    /// A pass or a check could not read `files`.
    pub(super) fn met(&mut self, files: impl IntoIterator<Item = UnreadableFile>, said: bool) {
        for file in files {
            self.note(file, said, false);
        }
    }

    /// `files` of `roster` were streamed, and `failed` among them could not
    /// be read. What the others read to its end is readable again, and so is
    /// what they only continue where no entry of the roster ends with it.
    /// One whose plan read nothing waits for an inventory to plan it, and so
    /// does a file that sessions wait for.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn streamed(
        &mut self,
        adapter: &dyn AgentAdapter,
        root: &Path,
        sources: &AdmissionSources,
        roster: &[SessionFile],
        files: &[SessionFile],
        failed: Vec<UnreadableFile>,
        audit: bool,
    ) {
        if !self.held.is_empty() {
            let failed: BTreeSet<&str> = failed
                .iter()
                .map(|file| file.relative_path.as_str())
                .collect();
            let read = |file: &&SessionFile| {
                let unread = file.input.as_ref().is_some_and(InputSource::is_unread);
                let path = physical_snapshot_path(file).unwrap_or(&file.relative_path);
                !unread && !failed.contains(path)
            };
            self.held.retain(|path, held| {
                let ends = |file: &SessionFile| held.is_ended_by(file, path, adapter, root);
                (held.audit_only && !audit)
                    || sources.is_waited_for(path)
                    || !files.iter().filter(read).any(|file| {
                        ends(file)
                            || (held.is_read_by(file, path, adapter, root)
                                && !roster.iter().any(ends))
                    })
            });
        }
        for file in failed {
            self.note(file, false, audit);
        }
    }

    /// Whether a hint of `hinted` is about a file that still cannot be
    /// opened. Acting on one would read nothing of it, and where no roster
    /// entry covers the file it would cost an inventory per write.
    pub(super) fn still_shut(&mut self, adapter: &dyn AgentAdapter, hinted: &str) -> bool {
        if self.held.is_empty() {
            return false;
        }
        let Some(held) = self.held.get_mut(&entry(adapter, hinted)) else {
            return false;
        };
        held.shut = held.shut && is_shut(&held.file);
        held.shut || (held.tried == Stands::NoFile && Stands::at(&held.file) == Stands::NoFile)
    }

    /// What a poll's sighting of `path` says of a file held here, `None` for
    /// any other: whether it is owed a try. It is owed one at the first
    /// sighting after the failure, each time it moves, and now and then
    /// without having moved, since what refused the read may be gone. One
    /// only the audit's full read failed on reads fine otherwise, so that
    /// last try is not for it: its next audit is ([`Unreadable::audits`]).
    /// The log of a shut database is no more news than the database.
    pub(super) fn sighted(
        &mut self,
        adapter: &dyn AgentAdapter,
        path: &str,
        stats: (u64, i64),
    ) -> Option<bool> {
        if self.held.is_empty() {
            return None;
        }
        let Some(held) = self.held.get_mut(path) else {
            let beside = self.held.get(&entry(adapter, path));
            return beside.is_some_and(|held| held.shut).then_some(false);
        };
        if held.shut || held.tried == Stands::NoFile {
            return Some(false);
        }
        held.quiet_polls += 1;
        let moved = held.seen.replace(stats) != Some(stats);
        if held.audit_only {
            return Some(moved);
        }
        let owed = moved || held.quiet_polls >= TRY_AFTER_POLLS;
        if owed {
            held.quiet_polls = 0;
        }
        Some(owed)
    }

    /// Whether the rotating audit may pick `path`. A file it cannot read
    /// stays at the head of the rotation, where no other file would have a
    /// turn, so a file held here is passed over; one that only an audit
    /// failed on gets another once in a while.
    pub(super) fn audits(&self, adapter: &dyn AgentAdapter, path: &str) -> bool {
        self.held.is_empty()
            || self
                .held
                .get(&entry(adapter, path))
                .is_none_or(|held| held.audit_only && held.quiet_polls >= TRY_AFTER_POLLS)
    }

    /// The entries to try now, which no sighting will say: a file that gives
    /// its first byte again, or one that something else stands for, or
    /// nothing, or that is back. An entry can also go by the path of a branch
    /// that is gone, while the file that failed is another: where the walk of
    /// this poll named (`walked`) that file alone, its polls are counted here.
    fn due(
        &mut self,
        adapter: &dyn AgentAdapter,
        root: &Path,
        walked: &BTreeSet<String>,
    ) -> Vec<String> {
        let is_walked = |file: &str| {
            let relative = Path::new(file).strip_prefix(root).ok();
            let relative = relative.and_then(Path::to_str);
            relative.is_some_and(|path| walked.contains(&entry(adapter, path)))
        };
        let mut due = Vec::new();
        for (path, held) in &mut self.held {
            let stands = Stands::at(&held.file);
            let moved = stands != held.tried;
            held.tried = stands;
            if stands != Stands::File {
                if moved {
                    held.shut = false;
                    due.push(path.clone());
                }
            } else if held.shut || moved {
                held.shut = is_shut(&held.file);
                if !held.shut {
                    due.push(path.clone());
                }
            } else if !walked.contains(path) && is_walked(&held.file) {
                held.quiet_polls += 1;
                if !held.audit_only && held.quiet_polls >= TRY_AFTER_POLLS {
                    held.quiet_polls = 0;
                    due.push(path.clone());
                }
            }
        }
        due
    }

    /// Whether `path`, as a hint or a walk names it, is a file held here.
    pub(super) fn holds(&self, adapter: &dyn AgentAdapter, path: &str) -> bool {
        !self.held.is_empty() && self.held.contains_key(&entry(adapter, path))
    }
}

impl LiveRunner<'_> {
    /// The files this runner could not read and has not named here before,
    /// each once until it has been read again.
    pub fn take_unreadable(&mut self) -> Vec<UnreadableFile> {
        std::mem::take(&mut self.unreadable.unsaid)
    }

    /// Whether `path`, as a hint or a walk names it, is a file held here that
    /// only an inventory makes use of once it can be read: sessions wait for
    /// it, or no plan of the roster reads it.
    pub(super) fn needs_inventory(&self, path: &str) -> bool {
        if self.unreadable.held.is_empty() {
            return false;
        }
        let path = entry(self.adapter, path);
        self.unreadable
            .held
            .get(&path)
            .is_some_and(|held| self.is_out_of_plan(&path, held))
    }

    fn is_out_of_plan(&self, path: &str, held: &Held) -> bool {
        self.admission_sources.is_waited_for(path)
            || !self
                .files
                .iter()
                .any(|file| held.is_read_by(file, path, self.adapter, &self.root))
    }

    /// Whether `path` is of a session that waits for another file, which
    /// nobody could read yet. That one has its own tries, and what is written
    /// here changes nothing for as long as it stays as it is, so it asks for
    /// no inventory: the agent may go on writing all the while. A file no
    /// pass has read is not known to be of that session, whatever its name.
    pub(super) fn waits_for_a_file(&self, path: &str) -> bool {
        !self.unreadable.held.is_empty() && {
            let path = entry(self.adapter, path);
            !self.unreadable.held.contains_key(&path) && self.admission_sources.is_of_waiting(&path)
        }
    }

    /// Nominate the held files that are due ([`Unreadable::due`]): the
    /// sources the roster holds of each, or an admission where it reads none
    /// or where sessions wait.
    pub(super) fn nominate_due(
        &mut self,
        walked: &BTreeSet<String>,
        changed: &mut BTreeSet<String>,
        needs_admission: &mut bool,
    ) {
        for path in self.unreadable.due(self.adapter, &self.root, walked) {
            let mapping = map_hint(self.adapter, &self.files, &path);
            changed.extend(mapping.nominated);
            *needs_admission |= mapping.needs_admission || self.needs_inventory(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use rosetta_adapter_claude_code::ClaudeCodeAdapter;
    use rosetta_adapter_support::{FileDiscipline, FileFormat, StreamDriver};
    use rosetta_capture::input::{InputCandidate, InputEncoding, InputSegment};

    use super::*;

    const PATH: &str = "a.jsonl";

    fn planned(input: Option<InputSource>) -> SessionFile {
        SessionFile {
            input,
            ledger_only: false,
            relative_path: PATH.into(),
            stream_id: "transcript".into(),
            file_format: FileFormat::Jsonl,
            discipline: FileDiscipline::AppendOnly,
            driver: StreamDriver::JsonLines,
            session_id: "session".into(),
            native_session_id: "native".into(),
            size: 0,
            modified_ms: 0,
            agent_version: None,
            source_missing: false,
            tree_parent: None,
            cut_len: None,
            cut_modified_ms: None,
        }
    }

    /// A file that opens, gives its first byte and fails further in. A pass
    /// through a plan that reads nothing of it proves nothing of it, so it
    /// stays held: it is named once, and tried when it is first seen, when it
    /// moves and once in a while, not at every poll.
    #[test]
    fn only_a_pass_that_read_a_file_says_it_can_be_read() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join(PATH);
        std::fs::write(&file, b"{}\n").unwrap();
        let mut unreadable = Unreadable::default();
        let failed = || UnreadableFile {
            relative_path: PATH.into(),
            file: file.display().to_string(),
            reason: "reading: a bad sector".into(),
        };
        unreadable.met([failed()], false);
        assert_eq!(std::mem::take(&mut unreadable.unsaid).len(), 1);

        let whole = InputSource::single(vec![InputCandidate {
            path: PATH.into(),
            encoding: InputEncoding::Plain,
        }]);
        let unbound = InputSource {
            segments: Vec::new(),
            ..whole.clone()
        };
        let stats = (3, 1);
        assert_eq!(
            unreadable.sighted(&ClaudeCodeAdapter, PATH, stats),
            Some(true)
        );
        for _ in 0..2 {
            for input in [whole.clone().into_unread(), unbound.clone()] {
                unreadable.streamed(
                    &ClaudeCodeAdapter,
                    dir.path(),
                    &AdmissionSources::default(),
                    &[],
                    &[planned(Some(input))],
                    Vec::new(),
                    false,
                );
            }
            // The inventory of each try meets it again.
            unreadable.met([failed()], false);
            for _ in 1..TRY_AFTER_POLLS {
                assert_eq!(
                    unreadable.sighted(&ClaudeCodeAdapter, PATH, stats),
                    Some(false)
                );
            }
            assert_eq!(
                unreadable.sighted(&ClaudeCodeAdapter, PATH, stats),
                Some(true)
            );
        }
        assert_eq!(
            unreadable.sighted(&ClaudeCodeAdapter, PATH, (4, 1)),
            Some(true)
        );
        assert!(unreadable.unsaid.is_empty());

        unreadable.streamed(
            &ClaudeCodeAdapter,
            dir.path(),
            &AdmissionSources::default(),
            &[],
            &[planned(Some(whole))],
            Vec::new(),
            false,
        );
        assert_eq!(unreadable.sighted(&ClaudeCodeAdapter, PATH, stats), None);
    }

    /// Only the audit reads a file whole. One it failed on is passed over, so
    /// that the others have a turn, and has its own again after a while: what
    /// an ordinary pass reads of it does not answer for the rest.
    #[test]
    fn a_file_an_audit_could_not_read_is_audited_again_after_a_while() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join(PATH);
        std::fs::write(&file, b"{}\n").unwrap();
        let failed = UnreadableFile {
            relative_path: PATH.into(),
            file: file.display().to_string(),
            reason: "verifying: a bad sector".into(),
        };
        let mut unreadable = Unreadable::default();
        let files = [planned(None)];
        let streamed = |unreadable: &mut Unreadable, failed: Vec<UnreadableFile>, audit| {
            let sources = AdmissionSources::default();
            let root = dir.path();
            unreadable.streamed(
                &ClaudeCodeAdapter,
                root,
                &sources,
                &files,
                &files,
                failed,
                audit,
            );
        };
        assert!(unreadable.audits(&ClaudeCodeAdapter, PATH));
        for _ in 0..2 {
            streamed(&mut unreadable, vec![failed.clone()], true);
            for poll in 1..=TRY_AFTER_POLLS {
                assert!(!unreadable.audits(&ClaudeCodeAdapter, PATH));
                // It is written all the while, and read as far as it grew.
                let stats = (u64::from(poll), 1);
                let owed = unreadable.sighted(&ClaudeCodeAdapter, PATH, stats);
                assert_eq!(owed, Some(true));
                streamed(&mut unreadable, Vec::new(), false);
            }
            assert!(unreadable.audits(&ClaudeCodeAdapter, PATH));
        }
        assert_eq!(unreadable.unsaid.len(), 1);
        streamed(&mut unreadable, Vec::new(), true);
        assert!(unreadable.held.is_empty());
    }

    /// `fork` continues the head of `base`, where the sector is good. Its
    /// passes say nothing of the rest, unless nothing else reads the base.
    #[test]
    fn a_pass_that_reads_the_head_of_a_file_does_not_answer_for_the_rest() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join(PATH);
        std::fs::write(&file, b"{}\n").unwrap();
        let part = |path: &str, end| InputSegment {
            candidates: vec![InputCandidate {
                path: path.into(),
                encoding: InputEncoding::Plain,
            }],
            start: 0,
            end,
            header_hash: None,
            end_record_index: None,
        };
        let reading = |path: &str, segments| SessionFile {
            relative_path: path.into(),
            ..planned(Some(InputSource {
                prefix: Vec::new(),
                segments,
            }))
        };
        let base = reading(PATH, vec![part(PATH, None)]);
        // The thread goes by the path it was first read from.
        let moved = reading("first.jsonl", vec![part(PATH, None)]);
        let fork = reading(
            "fork.jsonl",
            vec![part(PATH, Some(1)), part("fork.jsonl", None)],
        );
        for (roster, streamed, held) in [
            (vec![&base, &fork], &fork, true),
            (vec![&moved, &fork], &fork, true),
            (vec![&base, &fork], &base, false),
            (vec![&moved, &fork], &moved, false),
            (vec![&fork], &fork, false),
        ] {
            let mut unreadable = Unreadable::default();
            unreadable.met(
                [UnreadableFile {
                    relative_path: PATH.into(),
                    file: file.display().to_string(),
                    reason: "reading: a bad sector".into(),
                }],
                false,
            );
            let roster: Vec<SessionFile> = roster.into_iter().cloned().collect();
            unreadable.streamed(
                &ClaudeCodeAdapter,
                dir.path(),
                &AdmissionSources::default(),
                &roster,
                std::slice::from_ref(streamed),
                Vec::new(),
                false,
            );
            let paths: Vec<&str> = roster.iter().map(|f| f.relative_path.as_str()).collect();
            assert_eq!(
                unreadable.held.contains_key(PATH),
                held,
                "{} of {paths:?}",
                streamed.relative_path
            );
        }
    }

    /// The entry goes by the path of a branch that was deleted, and the file
    /// that failed is the branch the thread moved to. No walk names the entry,
    /// and it is tried now and then like any other while the walk names that
    /// file. One whose file is gone too is tried once.
    #[test]
    fn an_entry_that_no_walk_names_is_tried_once_in_a_while() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("next.jsonl");
        std::fs::write(&file, b"{}\n").unwrap();
        let mut unreadable = Unreadable::default();
        unreadable.met(
            [UnreadableFile {
                relative_path: PATH.into(),
                file: file.display().to_string(),
                reason: "reading: a bad sector".into(),
            }],
            false,
        );
        let walked = BTreeSet::from(["next.jsonl".to_owned()]);
        let due = |unreadable: &mut Unreadable, walked: &BTreeSet<String>, polls: u32| {
            let due = |_| unreadable.due(&ClaudeCodeAdapter, dir.path(), walked).len();
            (0..polls).map(due).sum::<usize>()
        };
        assert_eq!(due(&mut unreadable, &walked, TRY_AFTER_POLLS - 1), 0);
        assert_eq!(due(&mut unreadable, &walked, 1), 1);
        assert_eq!(due(&mut unreadable, &walked, 2 * TRY_AFTER_POLLS), 2);
        // What the walk names is tried where it is sighted, and what it names
        // by no path is out of its reach: a link stands for its folder.
        for walked in [vec![PATH, "next.jsonl"], Vec::new()] {
            let walked = walked.into_iter().map(str::to_owned).collect();
            assert_eq!(due(&mut unreadable, &walked, 2 * TRY_AFTER_POLLS), 0);
        }
        std::fs::remove_file(&file).unwrap();
        assert_eq!(due(&mut unreadable, &walked, 3 * TRY_AFTER_POLLS), 1);
    }

    /// A folder or a link stands for the file that failed: however long, and
    /// whatever is written beside it, there is nothing to try. The file that
    /// comes back is tried at once.
    #[cfg(unix)]
    #[test]
    fn what_a_folder_stands_for_is_not_tried_until_it_is_back() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("base.jsonl");
        std::fs::write(&file, b"{}\n").unwrap();
        for link in [false, true] {
            let mut unreadable = Unreadable::default();
            unreadable.met(
                [UnreadableFile {
                    relative_path: PATH.into(),
                    file: file.display().to_string(),
                    reason: "reading: a bad sector".into(),
                }],
                false,
            );
            let walked = BTreeSet::from([PATH.to_owned()]);
            let due = |unreadable: &mut Unreadable| {
                unreadable
                    .due(&ClaudeCodeAdapter, dir.path(), &walked)
                    .len()
            };
            std::fs::remove_file(&file).unwrap();
            if link {
                std::os::unix::fs::symlink("nowhere", &file).unwrap();
            } else {
                std::fs::create_dir(&file).unwrap();
            }
            assert_eq!(due(&mut unreadable), 1);
            for poll in 0..3 * TRY_AFTER_POLLS {
                assert_eq!(due(&mut unreadable), 0);
                let stats = (u64::from(poll), 1);
                let owed = unreadable.sighted(&ClaudeCodeAdapter, PATH, stats);
                assert_eq!(owed, Some(false));
                assert!(unreadable.still_shut(&ClaudeCodeAdapter, PATH));
            }
            if link {
                std::fs::remove_file(&file).unwrap();
            } else {
                std::fs::remove_dir(&file).unwrap();
            }
            std::fs::write(&file, b"{}\n").unwrap();
            assert!(!unreadable.still_shut(&ClaudeCodeAdapter, PATH));
            assert_eq!(due(&mut unreadable), 1);
            assert_eq!(due(&mut unreadable), 0);
        }
    }
}
