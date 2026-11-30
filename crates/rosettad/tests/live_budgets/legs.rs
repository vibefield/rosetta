//! One leg: a history imported, then the four measurements on it.
//!
//! 1. **The first import**, stopped at its first `milestone:` line and
//!    resumed. With `children_every`, the import holds no child session and a
//!    warm daemon then takes in one subagent transcript per that many
//!    conversations: a projection whose statistics say no session has a
//!    parent while the table holds children.
//! 2. **Appends** to ten known conversations (the newest, the largest and
//!    eight picked by the seed), 50 ms apart, each timed from its write to the
//!    first timeline read that holds it, polled every 2 ms.
//! 3. **Restarts.** One stopped at its ready line, while it still walks its
//!    roots. One measured: a line appended to the newest known conversation
//!    at the ready line, timed until it is readable, with the warm start's
//!    admissions, phase and stage times. One stopped inside its inventory
//!    skim, placed by the measured one's stage lines. One stopped as soon as
//!    its line is readable.
//! 4. **Added roots.** A restart that enrolls a five-conversation root, timed
//!    from its ready line until every conversation of it is listed; then one
//!    that enrolls a second, stopped when its first reading is announced.
//!
//! Every SIGINT is timed (the six named in [`STOPS`] are recorded and judged),
//! and before each the phase the status said is read. A timed leg judges every
//! budget and fails once at the end with every miss. An untimed leg judges no
//! time: each wait's ceiling means "broken", never "slow", and it asserts what
//! holds whatever the machine: an append reaches the store by the watcher, a
//! warm start over an unchanged inventory admits nothing, an added root is
//! listed, and every SIGINT ends the daemon with status 0.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rosetta_bench_corpus::claude_code::{add_subagents, append_assistant_line};
use rosetta_core::ids;
use serde_json::Value;

use super::account::{self, Aim, FileMark};
use super::budgets::{
    ADDED_ROOT_LISTED, APPEND_READABLE_P99, BudgetRecord, RESTART_APPEND_READABLE,
    RESTART_KNOWN_SESSION_READABLE, Recorder, STOP_HONOURED, StopRecord, WarmStartRecord,
    nearest_rank,
};
use super::corpus::{self, Home, Work};
use super::daemon::{self as serve, Daemon, Stopped, counters_moved};

/// Where a leg's history comes from.
pub enum History {
    /// `bench-corpus gen claude-code --sessions S --lines L --seed N`.
    Generated {
        sessions: u64,
        lines: u64,
        seed: u64,
    },
    /// A `bench-corpus snapshot` output, cloned.
    Snapshot(PathBuf),
}

pub struct Leg {
    /// The leg's name in every record.
    pub name: &'static str,
    pub history: History,
    /// The kinds the enrollment consents to.
    pub kinds: &'static [&'static str],
    /// After the first import, one subagent per this many conversations,
    /// taken in by a warm daemon.
    pub children_every: Option<usize>,
    /// How many appends the append measurement makes.
    pub appends: usize,
    /// Picks the append targets and seeds the added roots.
    pub seed: u64,
    /// Judge the budgets (a release build), or only what holds anywhere.
    pub timed: bool,
}

/// The six stops a leg records, in the order it sends them. A leg that could
/// not send one records that as a miss.
pub const STOPS: [&str; 6] = [
    "first-import",
    "quiet-live",
    "warm-ready",
    "warm-skim",
    "restart-readable",
    "added-root-reading",
];

/// How long each kind of wait may take before the leg calls it broken.
struct Ceilings {
    /// An import, or a warm daemon taking in what was added.
    import: Duration,
    /// A ready line, a settle, a line the daemon owes.
    wait: Duration,
    /// A restart's line readable, an added root listed, one append readable.
    measure: Duration,
    /// A SIGINT, before the SIGKILL.
    stop: Duration,
}

impl Ceilings {
    fn of(leg: &Leg) -> Self {
        if leg.timed {
            Self {
                import: Duration::from_secs(30 * 60),
                wait: Duration::from_secs(10 * 60),
                measure: Duration::from_secs(120),
                stop: Duration::from_secs(15),
            }
        } else {
            Self {
                import: Duration::from_secs(60),
                wait: Duration::from_secs(60),
                measure: Duration::from_secs(60),
                stop: Duration::from_secs(30),
            }
        }
    }
}

/// An appended line found readable.
struct Found {
    /// When the read that held it returned.
    at: Instant,
    /// How long that one read took.
    read_ms: f64,
}

/// A conversation the leg appends to.
#[derive(Debug, Clone)]
struct Target {
    /// `newest`, `largest` or `picked`, for the notes.
    role: &'static str,
    native: String,
    id: String,
    path: PathBuf,
}

struct Run<'a> {
    leg: &'a Leg,
    home: Home,
    ceilings: Ceilings,
    recorder: Recorder,
    stops: Vec<StopRecord>,
    nonce: String,
    tokens: usize,
    /// The daemon's own memory at each point the leg reads it.
    footprints: Vec<String>,
}

/// Run `leg` and return its recorder: a timed leg's caller fails it once with
/// every miss ([`Recorder::finish`]).
pub fn run(leg: &Leg) -> Recorder {
    super::budgets::begin();
    let work = Work::from_env();
    let dir = work.leg(leg.name);
    eprintln!("# {}: {}", leg.name, dir.display());
    if serve::is_control() {
        eprintln!(
            "# {}: the daemon under test is {}, a control",
            leg.name,
            serve::binary().display()
        );
    }
    let home = match &leg.history {
        History::Generated {
            sessions,
            lines,
            seed,
        } => Home::generated(&dir, *sessions, *lines, *seed),
        History::Snapshot(snapshot) => Home::cloned(&dir, snapshot),
    };
    let nonce = format!(
        "{:x}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos())
    );
    let mut run = Run {
        leg,
        home,
        ceilings: Ceilings::of(leg),
        recorder: Recorder::default(),
        stops: Vec::new(),
        nonce,
        tokens: 0,
        footprints: Vec::new(),
    };
    run.all();
    run.recorder
}

impl Run<'_> {
    fn all(&mut self) {
        let native = self.home.enrollment("enroll", self.leg.kinds, &[]);

        // 1. The first import, stopped at its first milestone, then resumed.
        let mut daemon = self.start(&native);
        let milestone = daemon.wait_line(0, self.ceilings.import, |line| {
            !line.stderr && line.text.starts_with("milestone:")
        });
        if milestone.is_none() {
            self.broken(&daemon, "the first import printed no milestone");
        }
        self.stop(&mut daemon, Some("first-import"));
        let mut daemon = self.start(&native);
        self.settle(&mut daemon, self.leg.kinds.len(), "the first import");
        if let Some(every) = self.leg.children_every {
            self.stop(&mut daemon, None);
            let claude = self.home.claude();
            let made = add_subagents(&claude, every, self.leg.seed).expect("adding subagents");
            let children = corpus::subagents(&claude);
            assert_eq!(children.len(), made, "the subagents on disk");
            eprintln!("# {}: {made} subagent transcripts added", self.leg.name);
            daemon = self.start(&native);
            self.wait_listed(&mut daemon, &children, self.ceilings.import)
                .unwrap_or_else(|| {
                    self.broken(&daemon, "the warm daemon never listed the children")
                });
            self.settle(&mut daemon, self.leg.kinds.len(), "taking in the children");
        }

        // 2. Appends to known conversations.
        self.footprint(daemon.status(), "after the import settled");
        let targets = self.targets(&mut daemon);
        let newest = targets[0].clone();
        self.appends(&mut daemon, &targets);
        self.footprint(daemon.status(), "live after the appends");
        self.stop(&mut daemon, Some("quiet-live"));
        eprintln!(
            "# {}: {}",
            self.leg.name,
            corpus::parent_statistic(&self.home.db)
        );

        // 3. Restarts.
        let mut daemon = self.start(&native);
        self.stop(&mut daemon, Some("warm-ready"));
        let skimming = self.measured_restart(&native, &newest);
        // A SIGINT at the ready line lands while the daemon still walks its
        // roots, before the inventory skim. This one is sent a third of the
        // way into the time the measured restart spent before its catch-up
        // (or halfway through its skim, when the daemon prints that stage),
        // so it lands in the inventory however long that takes here.
        match skimming {
            Some(delay) => {
                let mut daemon = self.start(&native);
                let ready = daemon.ready_at.expect("started");
                if let Some(rest) = (ready + delay).checked_duration_since(Instant::now()) {
                    std::thread::sleep(rest);
                }
                let caught_up = !daemon.stages("live-catch-up").is_empty();
                eprintln!(
                    "# {}: the warm-skim stop is sent {:.1} ms after the ready line; the restart had {} \
                     printed its catch-up",
                    self.leg.name,
                    delay.as_secs_f64() * 1_000.0,
                    if caught_up { "already" } else { "not yet" }
                );
                self.stop(&mut daemon, Some("warm-skim"));
            }
            None => {
                // Not sent is not honoured: a timed leg records it, and an
                // untimed one stops here.
                let what = "the warm-skim stop cannot be placed black-box: the measured restart \
                            printed no warm-skim and no live-catch-up stage line";
                if self.leg.timed {
                    self.recorder.miss(what.to_owned());
                } else {
                    panic!("{}: broken: {what}", self.leg.name);
                }
            }
        }
        let mut daemon = self.start(&native);
        let token = self.token("restart-stop");
        self.append(&newest, &token);
        if self.readable(&mut daemon, &newest, &token).is_none() {
            self.miss_or_break(
                &daemon,
                "a line appended at the second measured restart was never readable",
            );
        }
        self.stop(&mut daemon, Some("restart-readable"));

        // 4. Added roots.
        let (extra, extra_natives) = self.home.extra_root("extra", 5, self.leg.seed + 1);
        let added = self
            .home
            .enrollment("enroll-added", self.leg.kinds, &[(&extra, "extra")]);
        let mut daemon = self.start(&added);
        let ready = daemon.ready_at.expect("started");
        match self.wait_listed(&mut daemon, &extra_natives, self.ceilings.measure) {
            Some(listed) => {
                let ms = listed.saturating_duration_since(ready).as_secs_f64() * 1_000.0;
                self.recorder
                    .budget(BudgetRecord::new(ADDED_ROOT_LISTED, self.leg.name, ms, 1));
            }
            None => {
                self.miss_or_break(&daemon, "the added root was never listed");
                self.recorder.budget(BudgetRecord::new(
                    ADDED_ROOT_LISTED,
                    self.leg.name,
                    self.ceilings.measure.as_secs_f64() * 1_000.0,
                    1,
                ));
            }
        }
        self.settle(&mut daemon, self.leg.kinds.len() + 1, "the added root");
        self.footprint(daemon.status(), "with the added root");
        self.stop(&mut daemon, None);

        let (second, _) = self.home.extra_root("extra-2", 5, self.leg.seed + 2);
        let both = self.home.enrollment(
            "enroll-added-2",
            self.leg.kinds,
            &[(&extra, "extra"), (&second, "extra-2")],
        );
        let mut daemon = self.start(&both);
        let reading = daemon.wait_line(0, self.ceilings.wait, |line| {
            !line.stderr && line.text.ends_with(": first reading on a warm start")
        });
        if reading.is_some() {
            self.stop(&mut daemon, Some("added-root-reading"));
        } else {
            self.miss_or_break(
                &daemon,
                "the second added root's first reading was never announced",
            );
            self.stop(&mut daemon, None);
        }

        // Every stop, judged together.
        let worst = self
            .stops
            .iter()
            .map(StopRecord::charged_ms)
            .fold(0.0, f64::max);
        let samples = self.stops.len();
        let mut record = BudgetRecord::new(STOP_HONOURED, self.leg.name, worst, samples);
        // A stop that did not end cleanly fails the budget whatever its time.
        record.pass &= self.stops.iter().all(|stop| stop.pass);
        self.recorder.budget(record);
        let named: Vec<&str> = self.stops.iter().map(|stop| stop.at).collect();
        if named != STOPS {
            // A stop that was never sent was never judged: a miss of its own,
            // beside whichever miss kept it from being sent.
            let what = format!("stops sent {named:?} of {STOPS:?}");
            if self.leg.timed {
                self.recorder.miss(what);
            } else {
                panic!("{}: {what}", self.leg.name);
            }
        }

        // The cursor table's plans, once the measured restart's catch-up
        // has read the table: read before it, they would warm the very
        // pages that catch-up reads.
        let runtime = ids::runtime_id("claude-code", "~/.claude");
        for line in corpus::cursor_plans(&self.home.db, &runtime) {
            eprintln!("# {}: the cursor table: {line}", self.leg.name);
        }
        eprintln!(
            "# {}: the daemon's own footprint: {}",
            self.leg.name,
            self.footprints.join(" · ")
        );

        // Each append's own account, in this process, once the daemon is
        // stopped: this build's live path over the projection the daemon
        // built, so not over a control's.
        if serve::is_control() {
            eprintln!(
                "# {}: no account in process: the daemon under test is a control",
                self.leg.name
            );
        } else {
            self.account(&targets);
        }

        // Budget 5 rides every timed leg, on its own history.
        if self.leg.timed {
            super::turns::measure(
                super::turns::LEG,
                &self.home.dir.join(super::turns::LEG),
                true,
                &mut self.recorder,
            );
        }
    }

    /// The measured restart: one line appended to the newest known
    /// conversation at the ready line, timed until it is readable. Returns
    /// when, after the ready line, a stop lands in the inventory skim: the
    /// middle of the `warm-skim` stages when the daemon prints them, else a
    /// third of the time before its first catch-up began.
    fn measured_restart(&mut self, enroll: &Path, newest: &Target) -> Option<Duration> {
        let mut daemon = self.start(enroll);
        let token = self.token("restart");
        let wrote = self.append(newest, &token);
        let phase_at_ready = daemon.phase();
        let ms = match self.readable(&mut daemon, newest, &token) {
            Some(found) => {
                eprintln!(
                    "# {}: the read that found the measured restart's line took {:.1} ms",
                    self.leg.name, found.read_ms
                );
                found.at.saturating_duration_since(wrote).as_secs_f64() * 1_000.0
            }
            None => {
                self.miss_or_break(
                    &daemon,
                    "a line appended at the measured restart was never readable",
                );
                self.ceilings.measure.as_secs_f64() * 1_000.0
            }
        };
        for budget in [RESTART_APPEND_READABLE, RESTART_KNOWN_SESSION_READABLE] {
            self.recorder
                .budget(BudgetRecord::new(budget, self.leg.name, ms, 1));
        }

        // The warm start's own account, once every runtime has reported its
        // catch-up (its first tick) and then one tick more, so the tick that
        // carried the line has reported too. A stage the daemon does not
        // print is recorded null, never counted as 0.
        let runtimes = self.leg.kinds.len();
        let ticks = |status: &Value| -> u64 {
            runtime_rows(status)
                .iter()
                .map(|row| row["ticks"].as_u64().unwrap_or(0))
                .min()
                .unwrap_or(0)
        };
        let first = self.wait_status(&mut daemon, "the first tick", |status| {
            runtime_rows(status).len() >= runtimes && ticks(status) >= 1
        });
        let past = ticks(&first);
        let settled = self.wait_status(&mut daemon, "a tick past the line", |status| {
            ticks(status) > past
        });
        let admissions: u64 = runtime_rows(&settled)
            .iter()
            .map(|row| row["admissions"].as_u64().unwrap_or(0))
            .sum();
        let sum = |stages: &[(Instant, f64)]| {
            (!stages.is_empty()).then(|| stages.iter().map(|(_, wall)| wall).sum::<f64>())
        };
        let catch_up = daemon.stages("live-catch-up");
        let record = WarmStartRecord::new(
            self.leg.name,
            admissions,
            phase_at_ready,
            sum(&daemon.stages("warm-tail")),
            sum(&daemon.stages("warm-skim")),
            sum(&catch_up),
        );
        self.recorder.warm_start(record);
        self.footprint(
            Some(settled),
            "at the measured restart, a tick past its line",
        );
        // Where each stage's time went, as the daemon counted it.
        for stage in ["warm-tail", "warm-skim", "live-catch-up"] {
            for (agent, wall, report) in daemon.stage_reports(stage) {
                eprintln!(
                    "# {}: the measured restart's {stage} ({agent}) took {wall:.1} ms: {}",
                    self.leg.name,
                    counters_moved(&report)
                );
            }
        }
        // Where the restart's time went, as far as the daemon says: the last
        // catch-up's line arrives when the runners start to tick.
        if let (Some(ready), Some((ended, _))) =
            (daemon.ready_at, catch_up.iter().max_by_key(|(at, _)| *at))
        {
            eprintln!(
                "# {}: the measured restart's line was readable {ms:.1} ms after its write; the \
                 catch-up ended {:.1} ms after the ready line",
                self.leg.name,
                ended.saturating_duration_since(ready).as_secs_f64() * 1_000.0
            );
        }
        if !self.leg.timed {
            assert_eq!(
                admissions,
                0,
                "a warm start over an unchanged inventory with one append admitted:\n{}",
                daemon.tail(40)
            );
        }
        let skimming = daemon.ready_at.and_then(|ready| {
            let since = |at: &Instant| at.saturating_duration_since(ready);
            let wall = |ms: &f64| Duration::from_secs_f64(ms / 1_000.0);
            let skims = daemon.stages("warm-skim");
            if skims.is_empty() {
                let first = catch_up.iter().min_by_key(|(at, _)| *at)?;
                Some(since(&first.0).saturating_sub(wall(&first.1)) / 3)
            } else {
                let start = skims
                    .iter()
                    .map(|(at, ms)| since(at).saturating_sub(wall(ms)))
                    .min()?;
                let end = skims.iter().map(|(at, _)| since(at)).max()?;
                Some(start + end.saturating_sub(start) / 2)
            }
        });
        self.stop(&mut daemon, None);
        skimming
    }

    /// The daemon's own memory, as the status it answered says it.
    fn footprint(&mut self, status: Option<Value>, at: &str) {
        let said = status
            .and_then(|status| status["daemon"]["memory"]["footprint_bytes"].as_f64())
            .map_or("unknown".to_owned(), |bytes| {
                format!("{:.1} MiB", bytes / 1_048_576.0)
            });
        self.footprints.push(format!("{said} {at}"));
    }

    /// The appends again, each accounted for by the live path in this
    /// process. An untimed leg holds that every append was committed and that
    /// its hints nominated its source.
    fn account(&mut self, targets: &[Target]) {
        let aims: Vec<Aim<'_>> = targets
            .iter()
            .map(|target| Aim {
                role: target.role,
                native: &target.native,
                id: &target.id,
                path: &target.path,
            })
            .collect();
        match account::appends(
            self.leg.name,
            &self.home,
            &aims,
            self.leg.appends,
            self.ceilings.measure,
            &self.nonce,
        ) {
            Ok(accounts) => {
                if !self.leg.timed {
                    assert!(
                        accounts.iter().all(|account| account.nominated >= 1),
                        "an append's hints nominated no source: {accounts:?}"
                    );
                }
            }
            Err(what) if self.leg.timed => self.recorder.miss(format!("the account: {what}")),
            Err(what) => panic!("{}: the account: {what}", self.leg.name),
        }
    }

    /// Ten conversations the daemon knows: the newest it lists, the largest
    /// on disk, and eight more picked by the seed. The newest is first.
    fn targets(&self, daemon: &mut Daemon) -> Vec<Target> {
        let files = corpus::transcripts(&self.home.claude());
        let runtime = ids::runtime_id("claude-code", "~/.claude");
        let listed = daemon
            .get_json("/api/sessions?limit=500")
            .unwrap_or_else(|| self.broken(daemon, "the session list did not answer"));
        let newest = listed["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|session| session["runtime_id"] == runtime.as_str())
            .filter_map(|session| session["native_session_id"].as_str())
            .find(|native| files.contains_key(*native))
            .map(str::to_owned)
            .unwrap_or_else(|| self.broken(daemon, "no conversation of the history is listed"));
        let largest = files
            .iter()
            .max_by(|a, b| a.1.bytes.cmp(&b.1.bytes).then(b.0.cmp(a.0)))
            .map(|(native, _)| native.clone())
            .expect("a history");
        let mut picked = vec![newest.clone()];
        if largest != newest {
            picked.push(largest.clone());
        }
        let natives: Vec<&String> = files.keys().collect();
        let mut state = self.leg.seed;
        let wanted = 10.min(natives.len());
        while picked.len() < wanted {
            let native = natives[(splitmix(&mut state) % natives.len() as u64) as usize];
            if !picked.contains(native) {
                picked.push(native.clone());
            }
        }
        let query = picked.join(",");
        let found = daemon
            .get_json(&format!("/api/sessions?native_session_id={query}"))
            .unwrap_or_else(|| self.broken(daemon, "the native-id lookup did not answer"));
        picked
            .iter()
            .map(|native| {
                let id = found["sessions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|session| {
                        session["native_session_id"] == native.as_str()
                            && session["runtime_id"] == runtime.as_str()
                    })
                    .and_then(|session| session["id"].as_str())
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.broken(daemon, &format!("{native} is not listed")));
                let path = files[native].path.clone();
                corpus::writable(&path);
                let role = if *native == newest {
                    "newest"
                } else if *native == largest {
                    "largest"
                } else {
                    "picked"
                };
                Target {
                    role,
                    native: native.clone(),
                    id,
                    path,
                }
            })
            .collect()
    }

    /// The append measurement on a settled daemon.
    fn appends(&mut self, daemon: &mut Daemon, targets: &[Target]) {
        let runtime = ids::runtime_id("claude-code", "~/.claude");
        let mut samples = Vec::with_capacity(self.leg.appends);
        let mut carried_alone = 0;
        // The stat polls the status had reported before each append, read
        // outside the timed window, to say which slow appends had one beside.
        let mut polls_before = Vec::with_capacity(self.leg.appends + 1);
        // How long the read that found each append took: the part of each
        // sample that is the timeline read itself.
        let mut reads = Vec::with_capacity(self.leg.appends);
        // The projection file as each write finds it (and once more after
        // the last append) and as the read that found the append leaves it.
        // Only a checkpoint of the log writes the file, so these say whether
        // one ran inside an append's timed window, or after its row was
        // readable and before the next write.
        let mut marks_before = Vec::with_capacity(self.leg.appends + 1);
        let mut marks_found = Vec::with_capacity(self.leg.appends);
        for n in 0..self.leg.appends {
            let target = &targets[n % targets.len()];
            let (events, polls) = self.counters(daemon, &runtime);
            polls_before.push(polls);
            let token = self.token("append");
            let started = Instant::now();
            marks_before.push(FileMark::of(&self.home.db));
            let wrote = self.append(target, &token);
            match self.readable(daemon, target, &token) {
                Some(found) => {
                    marks_found.push(FileMark::of(&self.home.db));
                    samples.push(found.at.saturating_duration_since(wrote).as_secs_f64() * 1_000.0);
                    reads.push(found.read_ms);
                }
                None => {
                    marks_found.push(FileMark::of(&self.home.db));
                    self.miss_or_break(
                        daemon,
                        &format!("append {n} to {} was never readable", target.native),
                    );
                    samples.push(self.ceilings.measure.as_secs_f64() * 1_000.0);
                }
            }
            if !self.leg.timed {
                // The watcher's event is counted when its tick drains it,
                // which may report just after the row is readable.
                let after = self.wait_status(daemon, "the append's watcher event", |status| {
                    runtime_counter(status, &runtime, "events") > events
                });
                if runtime_counter(&after, &runtime, "polls") == polls {
                    carried_alone += 1;
                }
            }
            let spacing = Duration::from_millis(50);
            if let Some(rest) = spacing.checked_sub(started.elapsed()) {
                std::thread::sleep(rest);
            }
        }
        if !self.leg.timed {
            // A stat poll every 30 s may land beside an append by chance, so
            // the rule is that the watcher carried appends with no poll at
            // all, not that no poll ever ran.
            assert!(
                carried_alone > 0,
                "every append waited for a stat poll: the watcher carried none of {}",
                self.leg.appends
            );
        }
        polls_before.push(self.counters(daemon, &runtime).1);
        marks_before.push(FileMark::of(&self.home.db));
        self.append_note(&samples, &polls_before, targets);
        for line in written_lines(self.leg.name, &samples, &marks_before, &marks_found) {
            eprintln!("{line}");
        }
        if !reads.is_empty() {
            eprintln!(
                "# {}: the read that found each append took p50 {:.1}, p90 {:.1}, max {:.1} ms",
                self.leg.name,
                nearest_rank(&reads, 50),
                nearest_rank(&reads, 90),
                nearest_rank(&reads, 100)
            );
        }
        let p99 = nearest_rank(&samples, 99);
        self.recorder.budget(BudgetRecord::new(
            APPEND_READABLE_P99,
            self.leg.name,
            p99,
            samples.len(),
        ));
    }

    /// The appends' spread on stderr, and each one over the limit: its
    /// target, and whether a stat poll was reported beside it (between the
    /// reads before it and before the next append).
    fn append_note(&self, samples: &[f64], polls_before: &[u64], targets: &[Target]) {
        let limit = APPEND_READABLE_P99.limit_ms as f64;
        let slow: Vec<String> = samples
            .iter()
            .enumerate()
            .filter(|(_, ms)| **ms > limit)
            .map(|(n, ms)| {
                let target = &targets[n % targets.len()];
                let polled = polls_before[n + 1] > polls_before[n];
                format!(
                    "#{n} {ms:.1} ms ({} {}{})",
                    target.role,
                    &target.native[..target.native.len().min(8)],
                    if polled {
                        ", a stat poll beside it"
                    } else {
                        ""
                    }
                )
            })
            .collect();
        eprintln!(
            "# {}: appends p50 {:.1}, p90 {:.1}, p99 {:.1}, max {:.1} ms; {} over {limit} ms{}; {} stat polls reported \
             during the appends",
            self.leg.name,
            nearest_rank(samples, 50),
            nearest_rank(samples, 90),
            nearest_rank(samples, 99),
            nearest_rank(samples, 100),
            slow.len(),
            if slow.is_empty() {
                String::new()
            } else {
                format!(": {}", slow.join(", "))
            },
            polls_before.last().unwrap_or(&0) - polls_before.first().unwrap_or(&0),
        );
    }

    fn counters(&self, daemon: &mut Daemon, runtime: &str) -> (u64, u64) {
        let status = self.wait_status(daemon, "the runtime's counters", |status| {
            runtime_row(status, ONE_STORE, runtime).is_some()
        });
        (
            runtime_counter(&status, runtime, "events"),
            runtime_counter(&status, runtime, "polls"),
        )
    }

    /// A token no file holds yet.
    fn token(&mut self, what: &str) -> String {
        self.tokens += 1;
        format!("budget-{what}-{}-{}", self.tokens, self.nonce)
    }

    /// Append `token` to the target's transcript; the moment the write ended.
    fn append(&self, target: &Target, token: &str) -> Instant {
        append_assistant_line(&target.path, token).expect("appending to a transcript");
        Instant::now()
    }

    /// Poll the target's newest rows every 2 ms until one holds `token`: the
    /// moment the read that held it returned, and how long that read took.
    fn readable(&self, daemon: &mut Daemon, target: &Target, token: &str) -> Option<Found> {
        let path = format!("/api/sessions/{}/timeline?limit=5", target.id);
        let deadline = Instant::now() + self.ceilings.measure;
        loop {
            let asked = Instant::now();
            if let Some((200, body)) = daemon.get(&path)
                && body.contains(token)
            {
                let at = Instant::now();
                return Some(Found {
                    at,
                    read_ms: at.saturating_duration_since(asked).as_secs_f64() * 1_000.0,
                });
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Wait, polling every 2 ms, until every native id is listed: the moment
    /// the list that held them all returned.
    fn wait_listed(
        &self,
        daemon: &mut Daemon,
        natives: &[String],
        ceiling: Duration,
    ) -> Option<Instant> {
        let deadline = Instant::now() + ceiling;
        let mut left: BTreeSet<String> = natives.iter().cloned().collect();
        loop {
            let batch: Vec<String> = left.iter().take(50).cloned().collect();
            if batch.is_empty() {
                return Some(Instant::now());
            }
            let path = format!("/api/sessions?native_session_id={}", batch.join(","));
            if let Some(found) = daemon.get_json(&path) {
                for session in found["sessions"].as_array().into_iter().flatten() {
                    if let Some(native) = session["native_session_id"].as_str() {
                        left.remove(native);
                    }
                }
                if left.is_empty() {
                    return Some(Instant::now());
                }
                if batch.iter().any(|native| !left.contains(native)) {
                    continue;
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Wait until the daemon is live, published, searchable, and every one of
    /// `runtimes` runtimes has ticked past its catch-up.
    fn settle(&self, daemon: &mut Daemon, runtimes: usize, what: &str) {
        if !daemon.settle(runtimes, self.ceilings.import) {
            self.broken(daemon, &format!("{what} never settled"));
        }
    }

    /// Poll the status every 20 ms until `holds`; the status that held.
    fn wait_status(
        &self,
        daemon: &mut Daemon,
        what: &str,
        holds: impl Fn(&Value) -> bool,
    ) -> Value {
        let deadline = Instant::now() + self.ceilings.wait;
        loop {
            if let Some(status) = daemon.status()
                && holds(&status)
            {
                return status;
            }
            if Instant::now() >= deadline {
                self.broken(daemon, &format!("waiting for {what}"));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Start a serve and wait for its ready line.
    fn start(&self, enroll: &Path) -> Daemon {
        let mut daemon = Daemon::start(&self.home.home, &self.home.db, enroll);
        if daemon.wait_ready(self.ceilings.wait).is_none() {
            self.broken(&daemon, "serve never printed its ready line");
        }
        daemon
    }

    /// Read the phase, SIGINT, and time the exit. A named stop is recorded;
    /// every stop must end the daemon cleanly.
    fn stop(&mut self, daemon: &mut Daemon, at: Option<&'static str>) {
        let phase = daemon.phase();
        // The projection's write-ahead log as the stop finds it, and after:
        // the last connection to close folds what it holds into the file.
        let log = self.home.db.with_extension("db-wal");
        let log_len = || std::fs::metadata(&log).map(|meta| meta.len()).ok();
        let before = log_len();
        let stopped: Stopped = daemon.interrupt(self.ceilings.stop);
        if let Some(at) = at {
            let mib = |len: Option<u64>| {
                len.map_or("none".to_owned(), |len| {
                    format!("{:.1} MiB", len as f64 / 1_048_576.0)
                })
            };
            eprintln!(
                "# {}: the stop {at} took {:.1} ms; the projection's log was {} before it, {} after",
                self.leg.name,
                stopped.exit_ms,
                mib(before),
                mib(log_len())
            );
        }
        if let Some(at) = at {
            let record = StopRecord::new(
                self.leg.name,
                at,
                phase.clone(),
                stopped.exit_ms,
                stopped.barrier_ms,
                stopped.clean,
            );
            self.stops.push(self.recorder.stop(record));
        }
        if !stopped.clean {
            let what = format!(
                "the stop {} (phase {}) did not end the daemon cleanly: {:?} after {:.0} ms",
                at.unwrap_or("between measurements"),
                phase.as_deref().unwrap_or("unknown"),
                stopped.status,
                stopped.exit_ms
            );
            if self.leg.timed {
                self.recorder.miss(what);
            } else {
                panic!("{what}:\n{}", daemon.tail(40));
            }
        }
    }

    /// A timed leg records the miss and goes on; an untimed one stops here.
    fn miss_or_break(&mut self, daemon: &Daemon, what: &str) {
        if self.leg.timed {
            self.recorder.miss(what.to_owned());
        } else {
            self.broken(daemon, what);
        }
    }

    /// The leg cannot go on: fail with what it measured so far.
    fn broken(&self, daemon: &Daemon, what: &str) -> ! {
        panic!(
            "{}: broken: {what}\nmisses so far: {:?}\nlast lines:\n{}",
            self.leg.name,
            self.recorder.misses,
            daemon.tail(40)
        );
    }
}

/// Which appends wrote the projection file, a checkpoint of its log:
/// inside the timed window (between the write and the read that found
/// the row), or after it (before the next write). Each append over the
/// limit is said either way, with the log's length before and after it.
fn written_lines(
    leg: &str,
    samples: &[f64],
    before: &[FileMark],
    found: &[FileMark],
) -> Vec<String> {
    let mut lines = Vec::new();
    let inside = |n: usize| found[n].file_written_since(&before[n]);
    let after = |n: usize| before[n + 1].file_written_since(&found[n]);
    let list = |hit: &dyn Fn(usize) -> bool| -> Vec<String> {
        (0..samples.len())
            .filter(|n| hit(*n))
            .map(|n| format!("#{n} {:.1} ms", samples[n]))
            .collect()
    };
    let spread = |values: Vec<f64>| {
        if values.is_empty() {
            "none".to_owned()
        } else {
            format!(
                "p50 {:.1}, max {:.1} ms",
                nearest_rank(&values, 50),
                nearest_rank(&values, 100)
            )
        }
    };
    let within = list(&inside);
    let later = list(&after);
    lines.push(format!(
        "# {leg}: {} append(s) wrote the projection file (a checkpoint of its log) between \
         the write and the read that found the row{}; {} more after that read, before the \
         next write{}; the appends that wrote it {}, the others {}",
        within.len(),
        if within.is_empty() {
            String::new()
        } else {
            format!(": {}", within.join(", "))
        },
        later.len(),
        if later.is_empty() {
            String::new()
        } else {
            format!(": {}", later.join(", "))
        },
        spread(
            (0..samples.len())
                .filter(|n| inside(*n))
                .map(|n| samples[n])
                .collect()
        ),
        spread(
            (0..samples.len())
                .filter(|n| !inside(*n))
                .map(|n| samples[n])
                .collect()
        ),
    ));
    let limit = APPEND_READABLE_P99.limit_ms as f64;
    let mib = |len: Option<u64>| {
        len.map_or("none".to_owned(), |len| {
            format!("{:.1} MiB", len as f64 / 1_048_576.0)
        })
    };
    let slow: Vec<String> = (0..samples.len())
        .filter(|n| samples[*n] > limit)
        .map(|n| {
            format!(
                "#{n} {:.1} ms ({}{}, its log {} before, {} when found)",
                samples[n],
                if inside(n) {
                    "the file was written"
                } else {
                    "the file was not written"
                },
                if after(n) {
                    "; written after it was found"
                } else {
                    ""
                },
                mib(before[n].log),
                mib(found[n].log)
            )
        })
        .collect();
    if !slow.is_empty() {
        lines.push(format!(
            "# {leg}: the appends over {limit} ms and the projection file: {}",
            slow.join("; ")
        ));
    }
    lines
}

/// The status's live runtime rows.
fn runtime_rows(status: &Value) -> Vec<Value> {
    status["daemon"]["runtimes"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// The store the leg's rows carry: a daemon of one store tags no row with its
/// store, and a daemon of several tags each (`RuntimeIngestStatus::store`).
/// Every enrollment the leg writes is format 1, one store.
const ONE_STORE: Option<&str> = None;

/// The status row of one runtime of one store: rows are keyed by (store,
/// runtime id), since one runtime id appears once per store that reads it.
fn runtime_row(status: &Value, store: Option<&str>, runtime: &str) -> Option<Value> {
    runtime_rows(status)
        .into_iter()
        .find(|row| row["runtime_id"] == runtime && row["store"].as_str() == store)
}

fn runtime_counter(status: &Value, runtime: &str, counter: &str) -> u64 {
    runtime_row(status, ONE_STORE, runtime)
        .and_then(|row| row[counter].as_u64())
        .unwrap_or(0)
}

/// splitmix64: the seed's next number.
fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_slow_append_says_whether_the_projection_file_was_written() {
        let at = |secs: u64| UNIX_EPOCH + Duration::from_secs(secs);
        let mark = |len: u64, secs: u64, log: u64| FileMark {
            file: Some((len, at(secs))),
            log: Some(log),
        };
        // #0 fast, nothing written; #1 slow, written inside; #2 slow, not
        // written inside but after it was found.
        let samples = [40.0, 190.6, 138.2];
        let before = [
            mark(10, 1, 4 << 20),
            mark(10, 1, 4 << 20),
            mark(12, 2, 4 << 20),
            mark(14, 3, 4 << 20),
        ];
        let found = [
            mark(10, 1, 4 << 20),
            mark(12, 2, 4 << 20),
            mark(12, 2, 4 << 20),
        ];
        let lines = written_lines("l", &samples, &before, &found);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].starts_with(
                "# l: 1 append(s) wrote the projection file (a checkpoint of its log) between the \
                 write and the read that found the row: #1 190.6 ms; 1 more after that read, \
                 before the next write: #2 138.2 ms;"
            ),
            "{}",
            lines[0]
        );
        assert!(
            lines[1].contains("#1 190.6 ms (the file was written, its log 4.0 MiB before")
                && lines[1]
                    .contains("#2 138.2 ms (the file was not written; written after it was found"),
            "{}",
            lines[1]
        );
        // Nothing slow: no second line.
        assert_eq!(
            written_lines("l", &[40.0], &before[..2], &found[..1]).len(),
            1
        );
    }

    #[test]
    fn a_runtime_row_is_keyed_by_store_and_runtime() {
        let status = json!({"daemon": {"runtimes": [
            {"runtime_id": "r1", "store": "work", "events": 9},
            {"runtime_id": "r2", "events": 7},
            {"runtime_id": "r1", "events": 4},
        ]}});
        assert_eq!(runtime_counter(&status, "r1", "events"), 4);
        assert_eq!(
            runtime_row(&status, Some("work"), "r1").unwrap()["events"],
            9
        );
        assert!(runtime_row(&status, Some("work"), "r2").is_none());
        assert!(runtime_row(&status, Some("other"), "r1").is_none());
    }
}
