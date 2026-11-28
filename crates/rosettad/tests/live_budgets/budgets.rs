//! The budgets the live path is held to, and the record lines a leg prints.
//!
//! Each budget is a stable name and a limit. A leg prints one `budget` record
//! per budget it measures, one `warm-start` record for its measured restart,
//! and one `stop` record per stop it sends, one JSON object per line on
//! stdout (seen under `--nocapture`). A budget that is a count, not a time,
//! prints its limit and figure as `limit` and `measured`, never `_ms`. A figure
//! that is recorded and held to no budget prints a `figure` record, with no
//! limit and no `pass`. A leg that cannot run where it is asked prints one
//! `skip` record and passes. A
//! timed leg collects every miss and fails once at its end, listing them all,
//! so one red budget hides no other.

use serde::Serialize;

/// One budget: a stable name and its limit in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub name: &'static str,
    pub limit_ms: u64,
}

/// A line appended to a session the daemon is tailing is readable over HTTP:
/// the 99th percentile, by nearest rank, of the leg's appends.
pub const APPEND_READABLE_P99: Budget = Budget {
    name: "append-readable-p99",
    limit_ms: 100,
};

/// A line appended to the newest known session at a warm restart's ready
/// line is readable within this.
pub const RESTART_APPEND_READABLE: Budget = Budget {
    name: "restart-append-readable",
    limit_ms: 2_000,
};

/// The same measurement as [`RESTART_APPEND_READABLE`], held to the tighter
/// limit for a session the store already holds, on any size of history.
pub const RESTART_KNOWN_SESSION_READABLE: Budget = Budget {
    name: "restart-known-session-readable",
    limit_ms: 1_000,
};

/// A root added at a restart has every session listed within this of the
/// ready line.
pub const ADDED_ROOT_LISTED: Budget = Budget {
    name: "added-root-listed",
    limit_ms: 2_000,
};

/// A SIGINT ends the daemon within this, in every phase. A cold build's
/// reported sync of its staged ledger is recorded apart and not charged.
pub const STOP_HONOURED: Budget = Budget {
    name: "stop-honoured",
    limit_ms: 1_000,
};

/// A budget that is a count: a stable name and the most it allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CountBudget {
    pub name: &'static str,
    pub limit: u64,
}

/// A session of 10,000 rows opens at its end in one request of the read by
/// turns: the newest page holds its last prompt and last reply whole. A text
/// kept as a member would cost one request more to read whole.
pub const TURNS_OPEN_ONE_REQUEST: CountBudget = CountBudget {
    name: "turns-open-one-request",
    limit: 1,
};

/// Every budget a leg measures, in the order its records print.
pub const BUDGETS: [Budget; 5] = [
    APPEND_READABLE_P99,
    RESTART_APPEND_READABLE,
    RESTART_KNOWN_SESSION_READABLE,
    ADDED_ROOT_LISTED,
    STOP_HONOURED,
];

/// Milliseconds to one decimal, as every record prints them.
pub fn tenths(ms: f64) -> f64 {
    (ms * 10.0).round() / 10.0
}

/// The `percent`th percentile of `samples` by nearest rank: the smallest
/// sample at or above that share of them (the 99th of 1..=100 is 99).
pub fn nearest_rank(samples: &[f64], percent: usize) -> f64 {
    assert!(!samples.is_empty(), "a percentile needs samples");
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rank = (sorted.len() * percent).div_ceil(100);
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BudgetRecord {
    pub event: &'static str,
    pub budget: &'static str,
    pub leg: String,
    pub limit_ms: u64,
    pub measured_ms: f64,
    pub samples: usize,
    pub pass: bool,
}

impl BudgetRecord {
    /// A budget judged on `measured_ms`, the figure `samples` samples gave.
    pub fn new(budget: Budget, leg: &str, measured_ms: f64, samples: usize) -> Self {
        let measured_ms = tenths(measured_ms);
        Self {
            event: "budget",
            budget: budget.name,
            leg: leg.to_owned(),
            limit_ms: budget.limit_ms,
            measured_ms,
            samples,
            pass: measured_ms <= budget.limit_ms as f64,
        }
    }
}

/// What a measured warm restart did on its way to live. A stage the daemon
/// under test does not print is `null`, never 0.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WarmStartRecord {
    pub event: &'static str,
    pub leg: String,
    pub admissions: u64,
    pub phase_at_ready: Option<String>,
    pub tail_ms: Option<f64>,
    pub skim_ms: Option<f64>,
    pub catch_up_ms: Option<f64>,
}

impl WarmStartRecord {
    pub fn new(
        leg: &str,
        admissions: u64,
        phase_at_ready: Option<String>,
        tail_ms: Option<f64>,
        skim_ms: Option<f64>,
        catch_up_ms: Option<f64>,
    ) -> Self {
        Self {
            event: "warm-start",
            leg: leg.to_owned(),
            admissions,
            phase_at_ready,
            tail_ms: tail_ms.map(tenths),
            skim_ms: skim_ms.map(tenths),
            catch_up_ms: catch_up_ms.map(tenths),
        }
    }
}

/// One SIGINT: where in the leg it was sent, the phase the status said last
/// before it, how long the process took to exit, and the cold build's
/// reported barrier, which the budget does not charge.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StopRecord {
    pub event: &'static str,
    pub leg: String,
    pub at: &'static str,
    pub phase: Option<String>,
    pub exit_ms: f64,
    pub barrier_ms: Option<f64>,
    pub pass: bool,
}

impl StopRecord {
    /// `clean`: the process exited by itself with status 0.
    pub fn new(
        leg: &str,
        at: &'static str,
        phase: Option<String>,
        exit_ms: f64,
        barrier_ms: Option<f64>,
        clean: bool,
    ) -> Self {
        let exit_ms = tenths(exit_ms);
        let barrier_ms = barrier_ms.map(tenths);
        Self {
            event: "stop",
            leg: leg.to_owned(),
            at,
            phase,
            exit_ms,
            barrier_ms,
            pass: clean && Self::charged(exit_ms, barrier_ms) <= STOP_HONOURED.limit_ms as f64,
        }
    }

    /// The time the stop budget charges: the exit, less the reported barrier.
    pub fn charged(exit_ms: f64, barrier_ms: Option<f64>) -> f64 {
        (exit_ms - barrier_ms.unwrap_or(0.0)).max(0.0)
    }

    pub fn charged_ms(&self) -> f64 {
        Self::charged(self.exit_ms, self.barrier_ms)
    }
}

/// A count budget judged: `measured` requests against its limit, over
/// `samples` sessions, with the slowest request's time recorded and never
/// judged. `held` is false when a request did not hold what the budget names
/// whatever it cost.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CountRecord {
    pub event: &'static str,
    pub budget: &'static str,
    pub leg: String,
    pub limit: u64,
    pub measured: u64,
    pub samples: usize,
    pub request_ms: f64,
    pub pass: bool,
}

impl CountRecord {
    pub fn new(
        budget: CountBudget,
        leg: &str,
        measured: u64,
        samples: usize,
        request_ms: f64,
        held: bool,
    ) -> Self {
        Self {
            event: "budget",
            budget: budget.name,
            leg: leg.to_owned(),
            limit: budget.limit,
            measured,
            samples,
            request_ms: tenths(request_ms),
            pass: held && measured <= budget.limit,
        }
    }
}

/// A leg that cannot run here, and why: it passes, and says so.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SkipRecord {
    pub event: &'static str,
    pub leg: String,
    pub reason: String,
}

impl SkipRecord {
    pub fn new(leg: &str, reason: &str) -> Self {
        Self {
            event: "skip",
            leg: leg.to_owned(),
            reason: reason.to_owned(),
        }
    }
}

/// A figure recorded and held to no budget: it has no limit and no `pass`,
/// so a reader of the records never counts it as a budget met or missed.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FigureRecord {
    pub event: &'static str,
    pub figure: &'static str,
    pub leg: String,
    pub measured_ms: f64,
    pub samples: usize,
}

impl FigureRecord {
    pub fn new(figure: &'static str, leg: &str, measured_ms: f64, samples: usize) -> Self {
        Self {
            event: "figure",
            figure,
            leg: leg.to_owned(),
            measured_ms: tenths(measured_ms),
            samples,
        }
    }
}

/// End the line libtest leaves open (`test <name> ... `) before a leg's first
/// record, so every record is a line of its own under `--nocapture`.
pub fn begin() {
    println!();
}

/// One record as its line.
pub fn line<T: Serialize>(record: &T) -> String {
    serde_json::to_string(record).expect("a record serializes")
}

/// A leg's records and misses. Records print as they are made; a timed leg
/// asks [`Recorder::finish`] to fail once with every miss.
#[derive(Debug, Default)]
pub struct Recorder {
    pub misses: Vec<String>,
}

impl Recorder {
    pub fn budget(&mut self, record: BudgetRecord) -> BudgetRecord {
        println!("{}", line(&record));
        if !record.pass {
            self.misses.push(format!(
                "{} on {}: {} ms over {} samples, limit {} ms",
                record.budget, record.leg, record.measured_ms, record.samples, record.limit_ms
            ));
        }
        record
    }

    pub fn warm_start(&mut self, record: WarmStartRecord) -> WarmStartRecord {
        println!("{}", line(&record));
        record
    }

    pub fn stop(&mut self, record: StopRecord) -> StopRecord {
        println!("{}", line(&record));
        record
    }

    pub fn count(&mut self, record: CountRecord) -> CountRecord {
        println!("{}", line(&record));
        if !record.pass {
            self.misses.push(format!(
                "{} on {}: {} request(s) over {} samples, limit {}{}",
                record.budget,
                record.leg,
                record.measured,
                record.samples,
                record.limit,
                if record.measured <= record.limit {
                    ", and a request did not hold what the budget names"
                } else {
                    ""
                }
            ));
        }
        record
    }

    pub fn skip(&mut self, record: SkipRecord) -> SkipRecord {
        println!("{}", line(&record));
        record
    }

    /// A figure is printed and judged by nothing: it is never a miss.
    pub fn figure(&mut self, record: FigureRecord) -> FigureRecord {
        println!("{}", line(&record));
        record
    }

    /// Something the leg could not measure or that broke a rule outright.
    pub fn miss(&mut self, what: String) {
        eprintln!("# miss: {what}");
        self.misses.push(what);
    }

    /// Fail once, listing every miss.
    pub fn finish(self, leg: &str) {
        assert!(
            self.misses.is_empty(),
            "{leg}: {} budget miss(es):\n  {}",
            self.misses.len(),
            self.misses.join("\n  ")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_record_lines_are_exactly_these() {
        assert_eq!(
            line(&BudgetRecord::new(
                RESTART_APPEND_READABLE,
                "children-after-import-6000",
                912.43,
                1
            )),
            r#"{"event":"budget","budget":"restart-append-readable","leg":"children-after-import-6000","limit_ms":2000,"measured_ms":912.4,"samples":1,"pass":true}"#
        );
        assert_eq!(
            line(&WarmStartRecord::new(
                "no-child-30000",
                0,
                Some("live".into()),
                Some(18.0),
                Some(31.46),
                Some(412.0)
            )),
            r#"{"event":"warm-start","leg":"no-child-30000","admissions":0,"phase_at_ready":"live","tail_ms":18.0,"skim_ms":31.5,"catch_up_ms":412.0}"#
        );
        assert_eq!(
            line(&StopRecord::new(
                "no-child-30000",
                "warm-ready",
                Some("live".into()),
                14.21,
                None,
                true
            )),
            r#"{"event":"stop","leg":"no-child-30000","at":"warm-ready","phase":"live","exit_ms":14.2,"barrier_ms":null,"pass":true}"#
        );
        assert_eq!(
            line(&CountRecord::new(
                TURNS_OPEN_ONE_REQUEST,
                "turns-10000",
                1,
                2,
                12.34,
                true
            )),
            r#"{"event":"budget","budget":"turns-open-one-request","leg":"turns-10000","limit":1,"measured":1,"samples":2,"request_ms":12.3,"pass":true}"#
        );
        assert_eq!(
            line(&SkipRecord::new(
                "macbook-shape-v1",
                "ROSETTA_BUDGET_SNAPSHOT is not set"
            )),
            r#"{"event":"skip","leg":"macbook-shape-v1","reason":"ROSETTA_BUDGET_SNAPSHOT is not set"}"#
        );
        assert_eq!(
            line(&FigureRecord::new(
                "restart-append-readable",
                "codex-30000",
                7_398.04,
                1
            )),
            r#"{"event":"figure","figure":"restart-append-readable","leg":"codex-30000","measured_ms":7398.0,"samples":1}"#
        );
    }

    #[test]
    fn a_figure_is_never_a_miss() {
        let mut recorder = Recorder::default();
        recorder.figure(FigureRecord::new("restart-append-readable", "l", 1e6, 1));
        assert!(recorder.misses.is_empty(), "{:?}", recorder.misses);
    }

    #[test]
    fn a_count_passes_at_its_limit_and_only_when_held() {
        assert!(CountRecord::new(TURNS_OPEN_ONE_REQUEST, "l", 1, 2, 5.0, true).pass);
        assert!(!CountRecord::new(TURNS_OPEN_ONE_REQUEST, "l", 2, 2, 5.0, true).pass);
        assert!(!CountRecord::new(TURNS_OPEN_ONE_REQUEST, "l", 1, 2, 5.0, false).pass);
        let mut recorder = Recorder::default();
        recorder.count(CountRecord::new(
            TURNS_OPEN_ONE_REQUEST,
            "l",
            1,
            2,
            5.0,
            false,
        ));
        recorder.count(CountRecord::new(
            TURNS_OPEN_ONE_REQUEST,
            "l",
            3,
            2,
            5.0,
            true,
        ));
        recorder.count(CountRecord::new(
            TURNS_OPEN_ONE_REQUEST,
            "l",
            1,
            2,
            5.0,
            true,
        ));
        assert_eq!(recorder.misses.len(), 2, "{:?}", recorder.misses);
    }

    #[test]
    fn a_stage_the_daemon_does_not_print_is_null_never_zero() {
        assert_eq!(
            line(&WarmStartRecord::new(
                "leg",
                2,
                None,
                None,
                None,
                Some(0.04)
            )),
            r#"{"event":"warm-start","leg":"leg","admissions":2,"phase_at_ready":null,"tail_ms":null,"skim_ms":null,"catch_up_ms":0.0}"#
        );
    }

    #[test]
    fn a_budget_passes_at_its_limit_and_fails_above_it() {
        assert!(BudgetRecord::new(STOP_HONOURED, "l", 1_000.0, 5).pass);
        assert!(BudgetRecord::new(STOP_HONOURED, "l", 1_000.04, 5).pass);
        assert!(!BudgetRecord::new(STOP_HONOURED, "l", 1_000.06, 5).pass);
        assert!(!BudgetRecord::new(RESTART_KNOWN_SESSION_READABLE, "l", 1_500.0, 1).pass);
        assert!(BudgetRecord::new(RESTART_APPEND_READABLE, "l", 1_500.0, 1).pass);
    }

    #[test]
    fn a_stop_is_charged_its_exit_less_the_reported_barrier() {
        let synced = StopRecord::new("l", "first-import", None, 4_200.0, Some(3_900.0), true);
        assert_eq!(synced.charged_ms(), 300.0);
        assert!(synced.pass);
        assert!(!StopRecord::new("l", "first-import", None, 4_200.0, None, true).pass);
        assert!(!StopRecord::new("l", "quiet-live", None, 20.0, None, false).pass);
        assert_eq!(StopRecord::charged(10.0, Some(30.0)), 0.0);
    }

    #[test]
    fn the_p99_is_the_nearest_rank() {
        let hundred: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(nearest_rank(&hundred, 99), 99.0);
        assert_eq!(nearest_rank(&hundred, 50), 50.0);
        assert_eq!(nearest_rank(&hundred, 100), 100.0);
        // Order does not matter, and a single sample is every percentile.
        let mut reversed = hundred.clone();
        reversed.reverse();
        assert_eq!(nearest_rank(&reversed, 99), 99.0);
        assert_eq!(nearest_rank(&[42.0], 99), 42.0);
        // Ten samples: the 99th is the largest.
        let ten: Vec<f64> = (1..=10).map(f64::from).collect();
        assert_eq!(nearest_rank(&ten, 99), 10.0);
        assert_eq!(nearest_rank(&ten, 90), 9.0);
    }

    #[test]
    fn the_table_holds_the_five_budgets() {
        let names: Vec<(&str, u64)> = BUDGETS.iter().map(|b| (b.name, b.limit_ms)).collect();
        assert_eq!(
            names,
            [
                ("append-readable-p99", 100),
                ("restart-append-readable", 2_000),
                ("restart-known-session-readable", 1_000),
                ("added-root-listed", 2_000),
                ("stop-honoured", 1_000),
            ]
        );
    }
}
