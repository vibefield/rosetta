//! The live budgets: how soon an appended line is readable, a restart reads
//! again, an added root is listed, and a stop is honoured, measured on the
//! real binary over a synthetic history (`crates/bench-corpus`), never a
//! person's files.
//!
//! | Budget | Limit |
//! |---|---|
//! | `append-readable-p99`: a line appended to a tailed conversation is readable, p99 | 100 ms |
//! | `restart-append-readable`: a line appended at a warm restart's ready line is readable | 2,000 ms |
//! | `restart-known-session-readable`: the same line, for a conversation the store holds | 1,000 ms |
//! | `added-root-listed`: a root added at a restart has every conversation listed | 2,000 ms |
//! | `stop-honoured`: a SIGINT ends the daemon, in every phase (a cold build's reported ledger sync not charged) | 1,000 ms |
//! | `turns-open-one-request`: a session of 10,000 rows opens at its end in one request of the read by turns | 1 request |
//!
//! One test runs every leg at a small scale on every `cargo test`, and judges
//! no time: each wait's ceiling means broken, never slow. A second judges the
//! count of `turns-open-one-request` in any build, and records the request's
//! time without judging it. The timed legs are ignored, refuse a debug build,
//! run the count's leg too, and print their records under `--nocapture`; the
//! snapshot leg prints a `skip` record and passes when no snapshot is named:
//!
//! ```sh
//! cargo test -p rosettad --release --test live_budgets -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Knobs: `ROSETTA_BUDGET_WORK` (the work folder; a temporary one by
//! default), `ROSETTA_BUDGET_KEEP=1` (keep the temporary one),
//! `ROSETTA_BUDGET_SNAPSHOT` (a `bench-corpus snapshot --shape
//! macbook-shape-v1` output, for the snapshot leg), `ROSETTA_BUDGET_DAEMON`
//! (another rosettad build to serve the legs with, as a control).
//!
//! Beside the records, each leg says on stderr, in lines led by `# `, what the
//! daemon told it of where the time went: every counter a measured restart's
//! stages moved, the daemon's own memory, the cursor table's plans and
//! statistics, and each append's own account from the live path run in this
//! process ([`account`]), with the raw ledger's durable sync said apart.

#[path = "live_budgets/account.rs"]
mod account;
#[path = "live_budgets/budgets.rs"]
mod budgets;
#[path = "live_budgets/codex.rs"]
mod codex;
#[path = "live_budgets/corpus.rs"]
mod corpus;
#[path = "live_budgets/daemon.rs"]
mod daemon;
#[path = "live_budgets/legs.rs"]
mod legs;
#[path = "live_budgets/turns.rs"]
mod turns;

use budgets::{Recorder, SkipRecord};
use legs::{History, Leg};

const CLAUDE: &[&str] = &["claude-code"];

/// A timed leg: refused in a debug build, whose times mean nothing.
fn timed(leg: &Leg) {
    if cfg!(debug_assertions) {
        panic!("the timed budgets run with --release");
    }
    legs::run(leg).finish(leg.name);
}

/// Every leg at a small scale: 200 conversations imported with no child, 20
/// subagents taken in after, ten appends, every restart and both added roots.
#[test]
fn live_budgets_run_every_leg_at_small_scale() {
    let leg = Leg {
        name: "children-after-import-200",
        history: History::Generated {
            sessions: 200,
            lines: 6_000,
            seed: 61,
        },
        kinds: CLAUDE,
        children_every: Some(10),
        appends: 10,
        seed: 61,
        timed: false,
    };
    // Untimed: whatever the figures, the run passes when nothing broke.
    let _ = legs::run(&leg);
}

/// Budget 5 on every `cargo test`: two sessions of 10,000 rows, one whose
/// turns record their ends and one whose agent records none, each opened at
/// its end in one request. A count, so it is judged in any build.
#[test]
fn a_session_of_ten_thousand_rows_opens_at_its_end_in_one_request() {
    budgets::begin();
    let work = corpus::Work::from_env();
    let mut recorder = Recorder::default();
    turns::measure(turns::LEG, &work.leg(turns::LEG), false, &mut recorder);
    recorder.finish(turns::LEG);
}

/// Codex's restart figure at a small scale on every `cargo test`: a reply
/// appended to a rollout at a warm restart's ready line becomes readable.
#[test]
fn a_reply_appended_to_a_rollout_at_a_restart_is_readable() {
    budgets::begin();
    let work = corpus::Work::from_env();
    codex::measure("codex-20", &work.leg("codex-20"), 20, 600, 64, false);
}

/// Codex's restart figure on 30,000 rollouts: recorded, never judged.
#[test]
#[ignore = "release-only timed figure"]
fn codex_restart_on_a_history_of_rollouts() {
    if cfg!(debug_assertions) {
        panic!("the timed budgets run with --release");
    }
    budgets::begin();
    let work = corpus::Work::from_env();
    codex::measure(
        "codex-30000",
        &work.leg("codex-30000"),
        30_000,
        900_000,
        64,
        true,
    );
}

/// 30,000 conversations and no child session: a projection whose statistics
/// say the parent index holds one key.
#[test]
#[ignore = "release-only timed budget gate"]
fn budgets_on_a_history_with_no_child_session() {
    timed(&Leg {
        name: "no-child-30000",
        history: History::Generated {
            sessions: 30_000,
            lines: 900_000,
            seed: 61,
        },
        kinds: CLAUDE,
        children_every: None,
        appends: 100,
        seed: 61,
        timed: true,
    });
}

/// 6,000 conversations imported with no child, then 600 subagents taken in
/// by a warm daemon: children in the table, statistics that say none.
#[test]
#[ignore = "release-only timed budget gate"]
fn budgets_on_a_history_whose_children_arrived_after_its_first_import() {
    timed(&Leg {
        name: "children-after-import-6000",
        history: History::Generated {
            sessions: 6_000,
            lines: 180_000,
            seed: 60,
        },
        kinds: CLAUDE,
        children_every: Some(10),
        appends: 100,
        seed: 60,
        timed: true,
    });
}

/// The MacBook-shaped snapshot (`bench-corpus snapshot --shape
/// macbook-shape-v1 --out DIR`), named by `ROSETTA_BUDGET_SNAPSHOT`.
#[test]
#[ignore = "release-only timed budget gate; needs ROSETTA_BUDGET_SNAPSHOT"]
fn budgets_on_the_macbook_shaped_snapshot() {
    let Some(snapshot) = std::env::var_os("ROSETTA_BUDGET_SNAPSHOT") else {
        budgets::begin();
        Recorder::default().skip(SkipRecord::new(
            "macbook-shape-v1",
            "ROSETTA_BUDGET_SNAPSHOT names no bench-corpus snapshot",
        ));
        return;
    };
    timed(&Leg {
        name: "macbook-shape-v1",
        history: History::Snapshot(snapshot.into()),
        kinds: &["claude-code", "codex"],
        children_every: None,
        appends: 100,
        seed: 63,
        timed: true,
    });
}
