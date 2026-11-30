//! Each append's own account, read from the live path in this process.
//!
//! The daemon prints its counters (`--profile`) at a stage's end, never per
//! append, so a slow append cannot be told apart from outside. Here the same
//! runner the daemon runs ([`LiveRunner`]) takes over the projection and raw
//! ledger the daemon built, once the daemon has stopped, with an instrument
//! of its own read before and after each append: how long the watcher's hint
//! took to map and how many sources it nominated, how long the stream took,
//! and, inside the stream, the raw ledger's durable sync, which is said apart
//! from the rest.
//!
//! It is the daemon's live loop less three things it cannot reach from here:
//! the hub's absorb of each commit, the search sidecar's acknowledgement and
//! the HTTP read. A black-box append less the same append here is theirs; the
//! watcher's own delay is in both.
//!
//! The projection is a write-ahead-logged SQLite file, so only a checkpoint
//! writes the file itself: an append during which the file changed is one
//! whose commit carried a checkpoint of the log, and the note says those
//! apart.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use rosetta_adapter_claude_code::ClaudeCodeAdapter;
use rosetta_bench_corpus::claude_code::append_assistant_line;
use rosetta_capture::{Ledger, NotifyEvents, SourceWake};
use rosetta_core::ids;
use rosetta_pipeline::{
    IngestOptions, Instrument, InstrumentSnapshot, LiveOptions, LiveRunner, Metric,
};
use rosetta_store::{Store, queries};

use super::budgets::{APPEND_READABLE_P99, nearest_rank};
use super::corpus::Home;

/// One append, as the live path accounts for it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Account {
    /// From the write's end until the row is committed.
    pub wall_ms: f64,
    pub hint_ms: f64,
    /// Sources the hints nominated, summed over hints.
    pub nominated: u64,
    pub hints: u64,
    pub stream_ms: f64,
    /// The raw ledger's durable sync, inside the stream.
    pub sync_ms: f64,
    pub syncs: u64,
    pub commit_ms: f64,
    pub poll_ms: f64,
    /// The projection file itself was written: a checkpoint of its log.
    pub checkpointed: bool,
}

impl Account {
    fn of(delta: &InstrumentSnapshot, wall: Duration, hints: u64, checkpointed: bool) -> Self {
        let ms = |metric| delta.get(metric) as f64 / 1e6;
        Self {
            wall_ms: wall.as_secs_f64() * 1_000.0,
            hint_ms: ms(Metric::LiveHintNanos),
            nominated: delta.get(Metric::LiveHintSources),
            hints,
            stream_ms: ms(Metric::LiveStreamNanos),
            sync_ms: ms(Metric::LedgerSyncNanos),
            syncs: delta.get(Metric::LedgerSyncs),
            commit_ms: ms(Metric::SqliteCommitNanos),
            poll_ms: ms(Metric::LivePollNanos),
            checkpointed,
        }
    }

    /// What is left once the hint's mapping and the stream are taken out: the
    /// watcher's delay, the runner's other passes, and the tick's wait.
    fn rest_ms(&self) -> f64 {
        (self.wall_ms - self.hint_ms - self.stream_ms - self.poll_ms).max(0.0)
    }
}

/// A conversation an append goes to: its role in the notes, its session id
/// and its transcript.
pub struct Aim<'a> {
    pub role: &'static str,
    pub native: &'a str,
    pub id: &'a str,
    pub path: &'a Path,
}

/// `appends` appends to `aims`, 50 ms apart, each accounted for, over the
/// stopped daemon's projection under `home`. The leg's name leads every note;
/// `ceiling` is how long one append may take before it is called lost.
pub fn appends(
    leg: &str,
    home: &Home,
    aims: &[Aim<'_>],
    appends: usize,
    ceiling: Duration,
    nonce: &str,
) -> Result<Vec<Account>, String> {
    let instrument = Instrument::new();
    let mut store =
        Store::open(&home.db).map_err(|error| format!("opening the projection: {error}"))?;
    let runtime_id = ids::runtime_id("claude-code", "~/.claude");
    let runtime = queries::runtime(store.conn(), &runtime_id)
        .map_err(|error| error.to_string())?
        .ok_or("the projection holds no Claude Code runtime")?;
    let root = home.claude();
    // The daemon's own ledger for this runtime (`<db>.ledger/<kind>` for a
    // root under the home), so what is appended here is in its record too.
    let ledger = Ledger::open(&home.db.with_extension("ledger").join("claude-code"))
        .map_err(|error| format!("opening the raw ledger: {error}"))?;
    let wake = SourceWake::default();
    let events = NotifyEvents::watch_with_wake(&root, &wake)
        .map_err(|error| format!("watching the root: {error}"))?;
    let live = LiveOptions::default();
    let adapter = ClaudeCodeAdapter;
    let mut runner = LiveRunner::start_with_ledger(
        &adapter,
        runtime,
        root,
        Box::new(events),
        &mut store,
        IngestOptions::default(),
        live.clone(),
        Some(ledger),
        &instrument,
    )
    .map_err(|error| format!("starting the live runner: {error}"))?;
    runner
        .catch_up(&mut store, &instrument)
        .map_err(|error| format!("the runner's catch-up: {error}"))?;

    let mut accounts = Vec::with_capacity(appends);
    let mut more = false;
    for n in 0..appends {
        let aim = &aims[n % aims.len()];
        let token = format!("budget-account-{n}-{nonce}");
        let started = Instant::now();
        let before = instrument.snapshot();
        let events_before = runner.report().events;
        let file_before = FileMark::of(&home.db);
        append_assistant_line(aim.path, &token).map_err(|error| error.to_string())?;
        let wrote = Instant::now();
        loop {
            if !more {
                wake.wait(live.tick);
            }
            more = runner
                .tick_ready(&mut store, &instrument)
                .map_err(|error| format!("a live tick: {error}"))?;
            if holds(&store, aim.id, &token)? {
                break;
            }
            if wrote.elapsed() > ceiling {
                return Err(format!("append {n} to {} was never committed", aim.native));
            }
        }
        let wall = wrote.elapsed();
        let delta = instrument.snapshot().delta_since(&before);
        let checkpointed = FileMark::of(&home.db).file_written_since(&file_before);
        accounts.push(Account::of(
            &delta,
            wall,
            runner.report().events - events_before,
            checkpointed,
        ));
        if let Some(rest) = Duration::from_millis(50).checked_sub(started.elapsed()) {
            std::thread::sleep(rest);
        }
    }
    note(leg, &accounts, aims);
    Ok(accounts)
}

/// The projection file as one moment finds it: when and to what length the
/// file itself was last written, and its write-ahead log's length. In WAL
/// mode only a checkpoint writes the file, so two marks that differ in it
/// have a checkpoint between them. The log's length is its high-water mark,
/// not the frames left to fold: SQLite starts the log over without
/// shortening it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileMark {
    pub file: Option<(u64, SystemTime)>,
    pub log: Option<u64>,
}

impl FileMark {
    pub fn of(db: &Path) -> Self {
        let file = std::fs::metadata(db)
            .ok()
            .and_then(|meta| Some((meta.len(), meta.modified().ok()?)));
        let log = std::fs::metadata(log_of(db)).ok().map(|meta| meta.len());
        Self { file, log }
    }

    /// The file itself was written between `before` and this mark.
    pub fn file_written_since(&self, before: &Self) -> bool {
        self.file != before.file
    }
}

/// `<db>-wal`, SQLite's name for a database's write-ahead log.
fn log_of(db: &Path) -> PathBuf {
    let mut name = OsString::from(db.as_os_str());
    name.push("-wal");
    PathBuf::from(name)
}

/// The session's newest rows hold `token`.
fn holds(store: &Store, session: &str, token: &str) -> Result<bool, String> {
    let rows = queries::timeline_page(store.conn(), session, None, 5)
        .map_err(|error| error.to_string())?;
    Ok(rows
        .iter()
        .any(|row| serde_json::to_string(row).is_ok_and(|text| text.contains(token))))
}

/// The accounts on stderr: their spread, the sync said apart, and each
/// append over the budget's limit with its parts.
fn note(leg: &str, accounts: &[Account], aims: &[Aim<'_>]) {
    if accounts.is_empty() {
        return;
    }
    let spread = |pick: fn(&Account) -> f64| {
        let values: Vec<f64> = accounts.iter().map(pick).collect();
        format!(
            "p50 {:.1}, p90 {:.1}, p99 {:.1}, max {:.1}",
            nearest_rank(&values, 50),
            nearest_rank(&values, 90),
            nearest_rank(&values, 99),
            nearest_rank(&values, 100)
        )
    };
    eprintln!(
        "# {leg}: in process, each append's own account (the daemon's live loop less the hub, the \
         search acknowledgement and the HTTP read), {} appends:",
        accounts.len()
    );
    eprintln!("# {leg}:   committed {} ms", spread(|a| a.wall_ms));
    eprintln!(
        "# {leg}:   committed less the raw ledger's sync {} ms",
        spread(|a| (a.wall_ms - a.sync_ms).max(0.0))
    );
    eprintln!(
        "# {leg}:   the raw ledger's sync {} ms",
        spread(|a| a.sync_ms)
    );
    eprintln!("# {leg}:   the stream {} ms", spread(|a| a.stream_ms));
    eprintln!("# {leg}:   the hint's mapping {} ms", spread(|a| a.hint_ms));
    eprintln!(
        "# {leg}:   sources nominated per append {}",
        spread(|a| a.nominated as f64)
    );
    eprintln!(
        "# {leg}:   the rest (the watcher's delay, the runner's other passes, the tick) {} ms",
        spread(Account::rest_ms)
    );
    let (checkpointed, plain): (Vec<&Account>, Vec<&Account>) =
        accounts.iter().partition(|account| account.checkpointed);
    let commits = |group: &[&Account]| {
        let values: Vec<f64> = group.iter().map(|account| account.commit_ms).collect();
        if values.is_empty() {
            "none".to_owned()
        } else {
            format!(
                "commit p50 {:.1}, max {:.1} ms, committed max {:.1} ms",
                nearest_rank(&values, 50),
                nearest_rank(&values, 100),
                group
                    .iter()
                    .map(|account| account.wall_ms)
                    .fold(0.0, f64::max)
            )
        }
    };
    eprintln!(
        "# {leg}:   {} append(s) wrote the projection file, a checkpoint of its log inside the \
         commit: {}; the other {}: {}",
        checkpointed.len(),
        commits(&checkpointed),
        plain.len(),
        commits(&plain)
    );
    let limit = APPEND_READABLE_P99.limit_ms as f64;
    let slow: Vec<String> = accounts
        .iter()
        .enumerate()
        .filter(|(_, account)| account.wall_ms > limit)
        .map(|(n, a)| {
            let aim = &aims[n % aims.len()];
            format!(
                "#{n} {:.1} ms ({} {}): hint {:.1} ms over {} hint(s) nominating {}, stream {:.1} ms of which \
                 sync {:.1} ms ({} sync(s)) and commit {:.1} ms{}, poll {:.1} ms, rest {:.1} ms",
                a.wall_ms,
                aim.role,
                &aim.native[..aim.native.len().min(8)],
                a.hint_ms,
                a.hints,
                a.nominated,
                a.stream_ms,
                a.sync_ms,
                a.syncs,
                a.commit_ms,
                if a.checkpointed {
                    " (a checkpoint)"
                } else {
                    ""
                },
                a.poll_ms,
                a.rest_ms()
            )
        })
        .collect();
    eprintln!(
        "# {leg}:   {} over {limit} ms{}",
        slow.len(),
        if slow.is_empty() {
            String::new()
        } else {
            format!(": {}", slow.join("; "))
        }
    );
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn a_mark_tells_a_write_of_the_file_from_a_write_of_its_log() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("rosetta.db");
        assert_eq!(log_of(&db), dir.path().join("rosetta.db-wal"));
        let none = FileMark::of(&db);
        assert_eq!(
            none,
            FileMark {
                file: None,
                log: None
            }
        );
        std::fs::write(&db, b"page").unwrap();
        let first = FileMark::of(&db);
        assert!(first.file_written_since(&none));
        assert_eq!(first.log, None);
        // The log grows and the file is left alone: no checkpoint.
        std::fs::write(log_of(&db), b"frames").unwrap();
        let logged = FileMark::of(&db);
        assert!(!logged.file_written_since(&first));
        assert_eq!(logged.log, Some(6));
        // The file itself is written: a checkpoint.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&db)
            .unwrap()
            .write_all(b" folded")
            .unwrap();
        assert!(FileMark::of(&db).file_written_since(&logged));
    }
}
