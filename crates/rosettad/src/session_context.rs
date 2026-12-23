//! What a session's context window holds, for `/api/sessions/{id}/context`.
//!
//! The session's own record is found by name in its agent's root and read
//! where it lies, read-only, when somebody asks. A transcript is begun at its
//! last line that fills the window anew, which is looked for from the end,
//! and gone on with from where the last read ended: a long session costs its
//! first ask what follows that line, and the next one what is new. Between
//! two asks memory keeps the fold and where it had read to, for the sessions
//! asked last. Nothing here writes, and no line is kept, answered or logged.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rosetta_adapter_support::AgentAdapter;
use rosetta_adapter_support::adapter::{InputCandidate, InputEncoding, InputSource};
use rosetta_adapter_support::context::{
    ContextAnswer, ContextFold, ContextRecord, ContextSource, DatabaseContext, LINE_HEAD,
    TranscriptContext,
};
use rosetta_capture::tailer::FileIdentity;
use rosetta_capture::{
    Bounds, InPlaceOutcome, MAX_RAW_RECORD_BYTES, open_in_place_bounded, walk_pruned,
};
use rosetta_pipeline::expand_data_root;
use rosetta_protocol::{ContextUnavailable, SessionContextResponse};
use rosetta_server::SessionContextProbe;

/// How many sessions' folds are kept: more than a person looks at in one
/// sitting. One that is asked again after it was let go begins again.
const KEPT_SESSIONS: usize = 32;

const CHUNK: usize = 1024 * 1024;

/// A person waits for the answer, so a database another program holds locked
/// is given up on after about two seconds.
const DATABASE_BOUNDS: Bounds = Bounds {
    busy_timeout: Duration::from_secs(1),
    stalls: 1,
    pause: Duration::from_millis(50),
};

/// A compressed transcript is decoded before any of it can be read, and one
/// that takes longer than this is given up on. An agent compresses only those
/// it no longer writes to.
const DECODING: Duration = Duration::from_secs(2);

/// Agent kind, the identity string of its root, and its own id for the
/// session.
type SessionKey = (String, String, String);

/// Where a transcript was read to, and what came of it.
struct Kept {
    stamp: String,
    identity: FileIdentity,
    /// Where the next line begins.
    next: u64,
    fold: Box<dyn ContextFold>,
}

/// A session's slot is locked for the length of its read, so callers that ask
/// together share one.
type Slot = Arc<Mutex<Option<Kept>>>;

pub(crate) struct SessionContexts {
    adapters: Vec<&'static dyn AgentAdapter>,
    home: PathBuf,
    /// The sessions asked last, the newest at the end.
    kept: Mutex<Vec<(SessionKey, Slot)>>,
}

impl SessionContexts {
    pub(crate) fn new(adapters: Vec<&'static dyn AgentAdapter>, home: PathBuf) -> Self {
        Self {
            adapters,
            home,
            kept: Mutex::default(),
        }
    }

    fn read(&self, kind: &str, data_root: &str, session: &str) -> ContextAnswer {
        let (adapter, source) = self
            .adapters
            .iter()
            .find(|adapter| adapter.kind() == kind)
            .and_then(|adapter| Some((*adapter, adapter.context_source()?)))
            .ok_or(ContextUnavailable::Unsupported)?;
        let root = expand_data_root(data_root, &self.home);
        let path = record_of(adapter, source, &root, session)?;
        match &source.record {
            ContextRecord::Database(context) => database(&root.join(path), context),
            ContextRecord::Transcript(context) => {
                let input = match adapter.transcript_location(&path) {
                    Some(location) => location.source,
                    None => InputSource::single(vec![InputCandidate {
                        path,
                        encoding: InputEncoding::Plain,
                    }]),
                };
                let slot = self.slot((kind.to_owned(), data_root.to_owned(), session.to_owned()));
                let mut kept = slot.lock().expect("session context poisoned");
                transcript(&root, &input, context, DECODING, &mut kept)
            }
        }
    }

    fn slot(&self, key: SessionKey) -> Slot {
        let mut kept = self.kept.lock().expect("session contexts poisoned");
        let slot = match kept.iter().position(|(of, _)| *of == key) {
            Some(at) => kept.remove(at).1,
            None => Slot::default(),
        };
        kept.push((key, slot.clone()));
        if kept.len() > KEPT_SESSIONS {
            kept.remove(0);
        }
        slot
    }
}

impl SessionContextProbe for SessionContexts {
    fn context(
        &self,
        kind: &str,
        data_root: &str,
        native_session_id: &str,
    ) -> SessionContextResponse {
        match self.read(kind, data_root, native_session_id) {
            Ok(reading) => SessionContextResponse::Read { reading },
            Err(reason) => SessionContextResponse::Unavailable {
                reason,
                retryable: reason != ContextUnavailable::Unsupported,
            },
        }
    }
}

fn unreadable<E>(_: E) -> ContextUnavailable {
    ContextUnavailable::Unreadable
}

/// The session's own record below its agent's root, from the names alone. Of
/// several it is the newest: an agent that takes a session back to an earlier
/// point goes on in a file of its own.
fn record_of(
    adapter: &dyn AgentAdapter,
    source: &ContextSource,
    root: &Path,
    session: &str,
) -> Result<String, ContextUnavailable> {
    let layout = adapter.layout();
    walk_pruned(
        root,
        usize::MAX,
        |folder| layout.may_claim_below(folder, |_| true),
        |path| (source.session_of)(path).is_some_and(|owner| owner == session),
    )
    .map_err(unreadable)?
    .files
    .into_iter()
    .max_by_key(|file| file.modified_ms)
    .map(|file| file.relative_path)
    .ok_or(ContextUnavailable::Missing)
}

fn database(path: &Path, context: &DatabaseContext) -> ContextAnswer {
    // The agent makes the file a moment before it first writes to it, and a
    // lock of ours in that moment can make its write fail.
    if path.metadata().is_ok_and(|file| file.len() == 0) {
        return Err(ContextUnavailable::Uncounted);
    }
    let InPlaceOutcome::Ready(reader) =
        open_in_place_bounded(path, DATABASE_BOUNDS).map_err(unreadable)?
    else {
        return Err(ContextUnavailable::Missing);
    };
    let rows = reader
        .read(|rows| rows.query_rows(context.sql, None))
        .map_err(unreadable)?
        .ok_or(ContextUnavailable::Unreadable)?;
    (context.read)(&rows)
}

fn transcript(
    root: &Path,
    input: &InputSource,
    context: &TranscriptContext,
    decoding: Duration,
    kept: &mut Option<Kept>,
) -> ContextAnswer {
    // Opening a compressed transcript decodes all of it.
    if let Some(kept) = kept
        && input.stamp(root).map_err(unreadable)?.as_ref() == Some(&kept.stamp)
    {
        return kept.fold.answer();
    }
    let began = Instant::now();
    let opened = input
        .open(root, || began.elapsed() >= decoding)
        .map_err(unreadable)?
        .ok_or(ContextUnavailable::Missing)?;
    let mut file = opened.file;
    let length = file.metadata().map_err(unreadable)?.len();
    // Another file, or one that is shorter than what was read of it, begins
    // again.
    let before = kept
        .take()
        .filter(|kept| kept.identity == opened.identity && kept.next <= length);
    let from = before.as_ref().map_or(0, |kept| kept.next);
    let filled = last_fill(&mut file, from..length, context.fills).map_err(unreadable)?;
    let (mut fold, next) = match (filled, before) {
        (Some(at), _) => ((context.fold)(root), at),
        (None, Some(kept)) => (kept.fold, kept.next),
        (None, None) => ((context.fold)(root), 0),
    };
    let next = whole_lines(file, next, MAX_RAW_RECORD_BYTES, fold.as_mut())?;
    let kept = kept.insert(Kept {
        stamp: opened.stamp,
        identity: opened.identity,
        next,
        fold,
    });
    kept.fold.answer()
}

/// Shows `fold` every whole line of `file` from `next` on, and answers where
/// the one after them begins.
fn whole_lines(
    mut file: File,
    mut next: u64,
    longest: usize,
    fold: &mut dyn ContextFold,
) -> Result<u64, ContextUnavailable> {
    file.seek(SeekFrom::Start(next)).map_err(unreadable)?;
    let mut lines = BufReader::with_capacity(CHUNK, file);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = lines
            .by_ref()
            .take(longest as u64)
            .read_until(b'\n', &mut line)
            .map_err(unreadable)?;
        if line.pop() == Some(b'\n') {
            next += read as u64;
            fold.line(&line);
        } else if read == longest {
            // No record is as long, and what stands after it is out of reach.
            return Err(ContextUnavailable::Unreadable);
        } else {
            // The agent is still writing this one: it waits for the next read.
            return Ok(next);
        }
    }
}

/// Where the last whole line of `range` that `fills` the window anew begins.
/// `range` begins with a line, and is read from its end.
fn last_fill(
    file: &mut File,
    range: Range<u64>,
    fills: fn(&[u8]) -> bool,
) -> io::Result<Option<u64>> {
    let mut chunk = Vec::new();
    // Whether the line that ends at the last newline seen is whole: what
    // stands after the very last one is not.
    let mut whole = false;
    let mut end = range.end;
    while end > range.start {
        let start = end.saturating_sub(CHUNK as u64).max(range.start);
        // A line that begins at the chunk's end shows its head too.
        let stop = (end + LINE_HEAD as u64).min(range.end);
        chunk.resize((stop - start) as usize, 0);
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut chunk)?;
        let head = |at: usize| {
            let head = &chunk[at..chunk.len().min(at + LINE_HEAD)];
            head.split(|byte| *byte == b'\n').next().unwrap_or(head)
        };
        for newline in (0..(end - start) as usize).rev() {
            if chunk[newline] != b'\n' {
                continue;
            }
            if whole && fills(head(newline + 1)) {
                return Ok(Some(start + newline as u64 + 1));
            }
            whole = true;
        }
        if start == range.start && whole && fills(head(0)) {
            return Ok(Some(start));
        }
        end = start;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use rosetta_capture::FrameCompressor;
    use rosetta_core::context::{ContextPart, ContextReading};
    use tempfile::TempDir;

    use super::*;

    const NAME: &str = "record.jsonl";

    /// Adds up the numbers it is shown, from the last `fill` on.
    #[derive(Default)]
    struct Sum {
        sum: u64,
        lines: u64,
    }

    impl ContextFold for Sum {
        fn line(&mut self, line: &[u8]) {
            self.lines += 1;
            match std::str::from_utf8(line).unwrap() {
                "fill" => self.sum = 0,
                number => self.sum += number.trim().parse::<u64>().unwrap(),
            }
        }

        fn answer(&self) -> ContextAnswer {
            Ok(reading(self.sum, self.lines))
        }
    }

    fn reading(used_tokens: u64, window_tokens: u64) -> ContextReading {
        ContextReading {
            used_tokens,
            window_tokens,
            compacts_at_tokens: None,
            parts: Vec::<ContextPart>::new(),
        }
    }

    const SUMS: TranscriptContext = TranscriptContext {
        fills: |head| head == b"fill",
        fold: |_| Box::new(Sum::default()),
    };

    struct Record {
        root: TempDir,
        input: InputSource,
        kept: Option<Kept>,
    }

    impl Record {
        fn new(text: &str) -> Self {
            let root = TempDir::new().unwrap();
            std::fs::write(root.path().join(NAME), text).unwrap();
            Self {
                root,
                input: InputSource::single(vec![InputCandidate {
                    path: NAME.to_owned(),
                    encoding: InputEncoding::Plain,
                }]),
                kept: None,
            }
        }

        fn path(&self) -> PathBuf {
            self.root.path().join(NAME)
        }

        fn add(&self, text: &str) {
            let mut file = File::options().append(true).open(self.path()).unwrap();
            file.write_all(text.as_bytes()).unwrap();
        }

        /// The sum, and how many lines this record's fold was shown.
        fn ask(&mut self) -> (u64, u64) {
            let root = self.root.path();
            let answer = transcript(root, &self.input, &SUMS, DECODING, &mut self.kept).unwrap();
            (answer.used_tokens, answer.window_tokens)
        }
    }

    #[test]
    fn a_first_read_begins_at_the_last_line_that_fills_the_window() {
        let mut record = Record::new("1\nfill\n2\nfill\n3\n4\n");
        assert_eq!(record.ask(), (7, 3));
        assert_eq!(Record::new("1\n2\n").ask(), (3, 2), "nothing fills it");
        assert_eq!(Record::new("fill\n2\n").ask(), (2, 2), "the first line");
        assert_eq!(Record::new("").ask(), (0, 0));
    }

    #[test]
    fn the_last_fill_is_found_wherever_the_chunks_end() {
        // Lines of 64 bytes, so a chunk ends between two of them; one more
        // byte in front shifts every chunk's end into a line.
        let filler = format!("{:>63}\n", 1);
        let after = 2 * CHUNK / filler.len() + 7;
        for before in ["", "1", "11111", &filler[..62]] {
            for around in [after - 1, after, after + 1, CHUNK / filler.len(), 0] {
                let mut text = format!("{before}1\nfill\n");
                text.push_str(&filler.repeat(3));
                text.push_str("fill\n");
                text.push_str(&filler.repeat(around));
                let mut record = Record::new(&text);
                let around = around as u64;
                assert_eq!(record.ask(), (around, around + 1), "{}", before.len());
            }
        }
    }

    #[test]
    fn the_next_read_is_shown_only_what_is_new() {
        let mut record = Record::new("fill\n1\n");
        assert_eq!(record.ask(), (1, 2));
        assert_eq!(record.ask(), (1, 2), "nothing is new");
        record.add("2\n3\n");
        assert_eq!(record.ask(), (6, 4));
        // The window filled anew in the meantime: what stands before that is
        // never read.
        record.add("4\nfill\n5\n");
        assert_eq!(record.ask(), (5, 2));
    }

    #[test]
    fn a_line_that_is_not_whole_waits_for_the_next_read() {
        let mut record = Record::new("fill\n1\nfill");
        assert_eq!(record.ask(), (1, 2), "a fill that is not whole is none");
        record.add("\n2");
        assert_eq!(record.ask(), (0, 1));
        record.add("0\n");
        assert_eq!(record.ask(), (20, 2));
    }

    #[test]
    fn a_line_longer_than_any_record_is_not_one_that_waits() {
        let record = Record::new("1\n22\n333");
        let read = |longest| {
            let file = File::open(record.path()).unwrap();
            whole_lines(file, 0, longest, &mut Sum::default())
        };
        assert_eq!(read(4), Ok(5), "it may still end");
        assert_eq!(read(3), Err(ContextUnavailable::Unreadable));
    }

    #[test]
    fn a_file_that_shrank_or_was_replaced_begins_again() {
        let mut record = Record::new("1\n2\n3\n");
        assert_eq!(record.ask(), (6, 3));
        std::fs::write(record.path(), "7\n").unwrap();
        assert_eq!(record.ask(), (7, 1));
        // A new file of the same name, longer than what was read of the old.
        let other = record.root.path().join("other");
        std::fs::write(&other, "8\n8\n8\n8\n").unwrap();
        std::fs::rename(&other, record.path()).unwrap();
        assert_eq!(record.ask(), (32, 4));
        std::fs::rename(record.path(), &other).unwrap();
        let root = record.root.path();
        assert_eq!(
            transcript(root, &record.input, &SUMS, DECODING, &mut record.kept),
            Err(ContextUnavailable::Missing)
        );
    }

    #[test]
    fn a_compressed_transcript_is_read_and_not_waited_for_long() {
        let mut record = Record::new("");
        let frame = FrameCompressor::new(1).unwrap().frame(b"1\nfill\n2\n3\n");
        std::fs::write(record.path(), frame.unwrap()).unwrap();
        record.input.segments[0].candidates[0].encoding = InputEncoding::Zstd;
        let ask = |decoding| {
            let root = record.root.path();
            transcript(root, &record.input, &SUMS, decoding, &mut None)
        };
        assert_eq!(ask(DECODING), Ok(reading(5, 3)));
        assert_eq!(ask(Duration::ZERO), Err(ContextUnavailable::Unreadable));
    }

    #[test]
    fn a_database_is_read_beside_its_writer_and_never_waited_for_long() {
        const CONTEXT: DatabaseContext = DatabaseContext {
            sql: "SELECT used FROM calls ORDER BY rowid",
            read: |rows| match rows.last() {
                Some(row) => Ok(reading(
                    serde_json::from_str::<serde_json::Value>(row).unwrap()["used"]
                        .as_u64()
                        .unwrap(),
                    rows.len() as u64,
                )),
                None => Err(ContextUnavailable::Uncounted),
            },
        };
        let root = TempDir::new().unwrap();
        let path = root.path().join("session.db");
        assert_eq!(
            database(&path, &CONTEXT),
            Err(ContextUnavailable::Missing),
            "and nothing is created"
        );
        assert!(!path.exists());
        File::create(&path).unwrap();
        assert_eq!(
            database(&path, &CONTEXT),
            Err(ContextUnavailable::Uncounted),
            "its writer has not begun"
        );
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE other (n INTEGER)")
            .unwrap();
        assert_eq!(
            database(&path, &CONTEXT),
            Err(ContextUnavailable::Unreadable),
            "a database of another kind"
        );
        writer
            .execute_batch("CREATE TABLE calls (used INTEGER)")
            .unwrap();
        assert_eq!(
            database(&path, &CONTEXT),
            Err(ContextUnavailable::Uncounted)
        );
        writer
            .execute_batch("INSERT INTO calls VALUES (3), (9)")
            .unwrap();
        assert_eq!(database(&path, &CONTEXT), Ok(reading(9, 2)));
        writer
            .execute_batch("PRAGMA journal_mode = DELETE; BEGIN EXCLUSIVE")
            .unwrap();
        assert_eq!(
            database(&path, &CONTEXT),
            Err(ContextUnavailable::Unreadable),
            "its writer holds it alone"
        );
    }
}
