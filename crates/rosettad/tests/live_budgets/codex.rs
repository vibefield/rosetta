//! Codex's restart figure: a reply appended to the newest rollout at a warm
//! restart's ready line, timed until it is readable.
//!
//! Codex keeps a session as a rollout under dated folders, never as one file
//! a warm start tails before its inventory, so a rollout's later lines are
//! read once that start has looked its folders over. The figure is recorded
//! in the restart budgets' records and never judged against them: those hold
//! agents that keep a session in one file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rosetta_bench_corpus::codex::append_assistant_message;
use rosetta_bench_corpus::{Agent, CorpusSpec, generate};
use rosetta_core::ids;

use super::budgets::{
    BudgetRecord, RESTART_APPEND_READABLE, RESTART_KNOWN_SESSION_READABLE, Recorder,
    WarmStartRecord,
};
use super::corpus::Home;
use super::daemon::{Daemon, counters_moved};

/// The rollouts under a Codex root, by native id: the session id that ends
/// each `sessions/YYYY/MM/DD/rollout-<stamp>-<id>.jsonl`.
fn rollouts(codex: &Path) -> BTreeMap<String, PathBuf> {
    let mut out = BTreeMap::new();
    let mut stack = vec![codex.join("sessions")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.map_while(Result::ok) {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(stem) = name
                .strip_prefix("rollout-")
                .and_then(|rest| rest.strip_suffix(".jsonl"))
                && stem.len() > 36
            {
                out.insert(stem[stem.len() - 36..].to_owned(), path);
            }
        }
    }
    out
}

/// The figure on a generated Codex history of `sessions` rollouts under
/// `dir`. `timed` sets the ceilings only: nothing here is judged but that the
/// line became readable at all.
pub fn measure(leg: &str, dir: &Path, sessions: u64, lines: u64, seed: u64, timed: bool) {
    let (import, wait) = if timed {
        (Duration::from_secs(30 * 60), Duration::from_secs(10 * 60))
    } else {
        (Duration::from_secs(60), Duration::from_secs(60))
    };
    let home = Home::at(dir);
    let codex = home.home.join(".codex");
    generate(
        &CorpusSpec::new(Agent::Codex, sessions, lines, seed),
        &codex,
    )
    .expect("generating the Codex history");
    let files = rollouts(&codex);
    let enroll = home.enrollment("enroll-codex", &["codex"], &[]);
    let runtime = ids::runtime_id("codex", "~/.codex");

    let mut daemon = start(&home, &enroll, wait);
    if !daemon.settle(1, import) {
        broken(&daemon, leg, "the first import never settled");
    }
    let listed = daemon
        .get_json("/api/sessions?limit=500")
        .unwrap_or_else(|| broken(&daemon, leg, "the session list did not answer"));
    let (native, id) = listed["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|session| session["runtime_id"] == runtime.as_str())
        .find_map(|session| {
            let native = session["native_session_id"].as_str()?;
            files.contains_key(native).then(|| {
                (
                    native.to_owned(),
                    session["id"].as_str().unwrap_or_default().to_owned(),
                )
            })
        })
        .unwrap_or_else(|| broken(&daemon, leg, "no rollout of the history is listed"));
    stop(&mut daemon, leg);

    // The measured restart: a reply appended at the ready line.
    let mut daemon = start(&home, &enroll, wait);
    let token = format!(
        "budget-codex-restart-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos())
    );
    append_assistant_message(&files[&native], &token).expect("appending to a rollout");
    let wrote = Instant::now();
    let phase = daemon.phase();
    let path = format!("/api/sessions/{id}/timeline?limit=5");
    let readable = loop {
        if let Some((200, body)) = daemon.get(&path)
            && body.contains(&token)
        {
            break Some(wrote.elapsed());
        }
        if wrote.elapsed() > import {
            break None;
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let Some(readable) = readable else {
        broken(
            &daemon,
            leg,
            "a reply appended at the restart was never readable",
        );
    };
    let ms = readable.as_secs_f64() * 1_000.0;
    // Recorded, never judged: a recorder of its own, whose misses are dropped.
    let mut recorder = Recorder::default();
    for budget in [RESTART_APPEND_READABLE, RESTART_KNOWN_SESSION_READABLE] {
        recorder.budget(BudgetRecord::new(budget, leg, ms, 1));
    }
    if !daemon.settle(1, wait) {
        broken(&daemon, leg, "the measured restart never settled");
    }
    let sum = |stages: Vec<(Instant, f64)>| {
        (!stages.is_empty()).then(|| stages.iter().map(|(_, wall)| wall).sum::<f64>())
    };
    let admissions = daemon
        .status()
        .map(|status| {
            status["daemon"]["runtimes"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|row| row["admissions"].as_u64().unwrap_or(0))
                .sum()
        })
        .unwrap_or(0);
    let tail = sum(daemon.stages("warm-tail"));
    let skim = sum(daemon.stages("warm-skim"));
    let catch_up = sum(daemon.stages("live-catch-up"));
    recorder.warm_start(WarmStartRecord::new(
        leg, admissions, phase, tail, skim, catch_up,
    ));
    eprintln!(
        "# {leg}: recorded, never judged: a rollout's later lines are read once the warm start \
         has looked its folders over ({} rollouts; the reply was readable {ms:.1} ms after its \
         write)",
        files.len()
    );
    for stage in ["warm-tail", "warm-skim", "live-catch-up"] {
        for (agent, wall, report) in daemon.stage_reports(stage) {
            eprintln!(
                "# {leg}: the measured restart's {stage} ({agent}) took {wall:.1} ms: {}",
                counters_moved(&report)
            );
        }
    }
    stop(&mut daemon, leg);
}

fn start(home: &Home, enroll: &Path, wait: Duration) -> Daemon {
    let mut daemon = Daemon::start(&home.home, &home.db, enroll);
    if daemon.wait_ready(wait).is_none() {
        panic!(
            "the Codex history's serve never printed its ready line:\n{}",
            daemon.tail(40)
        );
    }
    daemon
}

fn stop(daemon: &mut Daemon, leg: &str) {
    let stopped = daemon.interrupt(Duration::from_secs(30));
    if !stopped.clean {
        broken(
            daemon,
            leg,
            &format!(
                "a stop did not end the daemon cleanly: {:?}",
                stopped.status
            ),
        );
    }
}

fn broken(daemon: &Daemon, leg: &str, what: &str) -> ! {
    panic!("{leg}: broken: {what}\nlast lines:\n{}", daemon.tail(40));
}
