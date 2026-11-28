//! Budget 5, `turns-open-one-request`: a session of 10,000 rows opens at its
//! end in one request of the read by turns (`GET /api/sessions/{id}/turns`).
//!
//! Two generated Claude Code sessions of 10,000 lines each, imported by the
//! real binary: one as generated, whose turns record their ends, and one with
//! every `end_turn` stop reason taken out, as an agent that records no ends
//! writes it. For each, ONE request of the newest page must hold the session's
//! last prompt and its last reply whole: inline, since a text kept as a member
//! costs a request more to read whole. The outline must then hold one turn per
//! prompt the generator wrote. The request's time is recorded, never judged.
//!
//! Then the oldest page of each, read first in a fresh process and again at
//! once. The first read finds SQLite's cache empty; the operating system's
//! file cache is not cleared. On the session that records no ends, that page
//! also looks once at every row after it for a later end, so its cost grows
//! with the session; on the other it stops at the next end.

use std::path::Path;
use std::time::{Duration, Instant};

use rosetta_bench_corpus::{Agent, CorpusSpec, generate};
use serde_json::Value;

use super::budgets::{CountRecord, Recorder, SkipRecord, TURNS_OPEN_ONE_REQUEST, tenths};
use super::corpus::{self, Home};
use super::daemon::Daemon;

/// The leg's name in its records, wherever it runs.
pub const LEG: &str = "turns-10000";

/// Lines of each generated session, and the seeds of the two.
const LINES: u64 = 10_000;
const ENDED_SEED: u64 = 62;
const ENDLESS_SEED: u64 = 63;

/// The page the read by turns answers when it is asked for no limit.
const PAGE: usize = 20;

/// The stop reason a finished Claude Code response writes, as the generator
/// writes it, and what takes its place in the session that records no ends.
const ENDS: &str = r#""stop_reason":"end_turn""#;
const NO_END: &str = r#""stop_reason":null"#;

/// What the generator wrote into one transcript.
struct Written {
    /// `ends` or `no ends`, for the notes.
    label: &'static str,
    native: String,
    /// Every prompt, in order.
    prompts: Vec<String>,
    /// The text of the last reply.
    last_reply: String,
}

/// One session as the daemon lists it.
struct Session {
    written: Written,
    id: String,
}

/// How each wait may take before the leg calls it broken.
fn ceilings(timed: bool) -> (Duration, Duration) {
    if timed {
        (Duration::from_secs(30 * 60), Duration::from_secs(10 * 60))
    } else {
        (Duration::from_secs(60), Duration::from_secs(60))
    }
}

/// Budget 5 on its own history under `dir`, its misses into `recorder`. An
/// untimed leg stops at the first thing that broke or missed.
pub fn measure(leg: &str, dir: &Path, timed: bool, recorder: &mut Recorder) {
    let (import, wait) = ceilings(timed);
    let home = Home::generated(dir, 1, LINES, ENDED_SEED);
    let claude = home.claude();
    let before: Vec<String> = corpus::transcripts(&claude).into_keys().collect();
    generate(
        &CorpusSpec::new(Agent::ClaudeCode, 1, LINES, ENDLESS_SEED),
        &claude,
    )
    .expect("generating the second session");
    let files = corpus::transcripts(&claude);
    assert_eq!(files.len(), 2, "two sessions generated");
    let mut ended = None;
    let mut endless = None;
    for (native, transcript) in &files {
        if before.contains(native) {
            ended = Some(written(&transcript.path, native, "ends"));
        } else {
            strip_ends(&transcript.path);
            endless = Some(written(&transcript.path, native, "no ends"));
        }
    }
    let written = [
        ended.expect("the session that records ends"),
        endless.expect("the session that records none"),
    ];
    let enroll = home.enrollment("enroll-turns", &["claude-code"], &[]);

    let mut problems = Vec::new();
    let mut daemon = start(&home, &enroll, wait);
    if !daemon.settle(1, import) {
        broken(&daemon, leg, "the import of the two sessions never settled");
    }
    let sessions = listed(&mut daemon, leg, written);
    // A daemon before the read by turns answers its route with a bare 404,
    // no error code: a control build can be one, and then there is nothing
    // here to judge.
    if let Some((404, body)) = daemon.get(&format!("/api/sessions/{}/turns", sessions[0].id))
        && !body.contains("not_found")
    {
        recorder.skip(SkipRecord::new(
            leg,
            "the daemon under test has no read by turns",
        ));
        stop(&mut daemon, leg);
        return;
    }

    // The open: one request of the newest page each, judged.
    let mut slowest = 0f64;
    let mut measured = 0;
    let mut held = true;
    for session in &sessions {
        let (requests, ms, ok) = open_at_end(&mut daemon, leg, session, &mut problems);
        slowest = slowest.max(ms);
        measured = measured.max(requests);
        held &= ok;
    }
    let outlines: Vec<Value> = sessions
        .iter()
        .map(|session| outline(&mut daemon, leg, session, &mut problems))
        .collect();
    stop(&mut daemon, leg);
    recorder.count(CountRecord::new(
        TURNS_OPEN_ONE_REQUEST,
        leg,
        measured,
        sessions.len(),
        slowest,
        held,
    ));

    // The oldest page of each, in a fresh process each, read twice.
    let mut old = Vec::new();
    for (session, outline) in sessions.iter().zip(&outlines).rev() {
        let mut daemon = start(&home, &enroll, wait);
        if !daemon.settle(1, import) {
            broken(
                &daemon,
                leg,
                "a restart over the two sessions never settled",
            );
        }
        if let Some(reads) = oldest_page(&mut daemon, session, outline, &mut problems) {
            old.push((session.written.label, reads));
        }
        stop(&mut daemon, leg);
    }
    if !old.is_empty() {
        let said: Vec<String> = old
            .iter()
            .map(|(label, (first, again))| {
                format!("{first:.1} ms first in a fresh process, {again:.1} ms again ({label})")
            })
            .collect();
        eprintln!(
            "# {leg}: the oldest page of {PAGE} turns: {}",
            said.join("; ")
        );
    }

    for problem in problems {
        if timed {
            recorder.miss(format!("{leg}: {problem}"));
        } else {
            panic!("{leg}: {problem}");
        }
    }
}

/// Start a serve over the turns history and wait for its ready line.
fn start(home: &Home, enroll: &Path, wait: Duration) -> Daemon {
    let mut daemon = Daemon::start(&home.home, &home.db, enroll);
    if daemon.wait_ready(wait).is_none() {
        panic!(
            "the turns history's serve never printed its ready line:\n{}",
            daemon.tail(40)
        );
    }
    daemon
}

/// Every stop here must end the daemon cleanly; none is a budget.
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

/// The two sessions as the daemon lists them, the ended one first.
fn listed(daemon: &mut Daemon, leg: &str, written: [Written; 2]) -> Vec<Session> {
    let natives: Vec<&str> = written.iter().map(|w| w.native.as_str()).collect();
    let found = daemon
        .get_json(&format!(
            "/api/sessions?native_session_id={}",
            natives.join(",")
        ))
        .unwrap_or_else(|| broken(daemon, leg, "the native-id lookup did not answer"));
    written
        .into_iter()
        .map(|written| {
            let id = found["sessions"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|session| session["native_session_id"] == written.native.as_str())
                .and_then(|session| session["id"].as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    broken(daemon, leg, &format!("{} is not listed", written.native))
                });
            Session { written, id }
        })
        .collect()
}

/// ONE request of the session's newest page: the requests the open took to
/// hold the last prompt and reply whole (one, and one more for each kept as a
/// member), the request's time, and whether the page held what was written.
fn open_at_end(
    daemon: &mut Daemon,
    leg: &str,
    session: &Session,
    problems: &mut Vec<String>,
) -> (u64, f64, bool) {
    let written = &session.written;
    let asked = Instant::now();
    let answer = daemon.get(&format!("/api/sessions/{}/turns", session.id));
    let ms = asked.elapsed().as_secs_f64() * 1_000.0;
    let Some((200, body)) = answer else {
        problems.push(format!(
            "the newest page of the session with {} answered {:?}",
            written.label,
            answer.map(|(status, _)| status)
        ));
        return (1, ms, false);
    };
    let page: Value = serde_json::from_str(&body).expect("a turn page is JSON");
    let turns = page["turns"].as_array().cloned().unwrap_or_default();
    let mut ok = true;
    let mut want = |holds: bool, what: String| {
        if !holds {
            problems.push(format!("the session with {}: {what}", written.label));
            ok = false;
        }
    };
    want(
        page["withheld"] == false,
        format!("the newest page is withheld: {}", page["withheld"]),
    );
    want(
        turns.len() == PAGE.min(written.prompts.len()),
        format!(
            "the newest page holds {} turns of {} prompts",
            turns.len(),
            written.prompts.len()
        ),
    );
    want(
        page["more_before"] == (written.prompts.len() > PAGE),
        format!("more_before is {}", page["more_before"]),
    );
    let newest = turns.last().cloned().unwrap_or(Value::Null);
    let prompt = &newest["prompt"]["body"]["text"];
    let reply = newest["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .find(|part| part["kind"] == "reply")
        .map(|part| part["row"]["body"]["text"].clone())
        .unwrap_or(Value::Null);
    let mut requests = 1;
    for (what, text, expected) in [
        ("prompt", prompt, written.prompts.last()),
        ("reply", &reply, Some(&written.last_reply)),
    ] {
        match text["type"].as_str() {
            Some("inline") => want(
                text["text"].as_str() == expected.map(String::as_str),
                format!("the newest turn's {what} is not the last one written"),
            ),
            // Whole only once its member is read: a request more.
            Some("member") => requests += 1,
            other => want(
                false,
                format!("the newest turn holds no {what} ({other:?})"),
            ),
        }
    }
    let state = newest["outcome"]["state"].as_str().unwrap_or("none");
    let expected = if written.label == "ends" {
        "finished"
    } else {
        "open"
    };
    want(
        state == expected,
        format!("the newest turn reads {state}, not {expected}"),
    );
    eprintln!(
        "# {leg}: the newest page of the session with {} ({} turns of {}, {} bytes) answered in one \
         request in {ms:.1} ms; {} request(s) hold its last prompt and reply whole",
        written.label,
        turns.len(),
        written.prompts.len(),
        body.len(),
        requests
    );
    (requests, ms, ok)
}

/// The session's outline: one turn per prompt written. Not part of the open.
fn outline(daemon: &mut Daemon, leg: &str, session: &Session, problems: &mut Vec<String>) -> Value {
    let written = &session.written;
    let Some(outline) = daemon.get_json(&format!("/api/sessions/{}/turns/outline", session.id))
    else {
        problems.push(format!(
            "the session with {}: the outline did not answer",
            written.label
        ));
        return Value::Null;
    };
    let marks = outline["turns"].as_array().map_or(0, Vec::len);
    if marks != written.prompts.len() {
        problems.push(format!(
            "the session with {}: the outline holds {marks} turns, {} prompts were written",
            written.label,
            written.prompts.len()
        ));
    }
    let rows = outline["turns"]
        .as_array()
        .and_then(|marks| marks.last())
        .and_then(|mark| mark["last_ordinal"].as_i64())
        .map_or(0, |last| last + 1);
    eprintln!(
        "# {leg}: the session with {}: {rows} rows in {marks} turns",
        written.label
    );
    outline
}

/// The oldest page, read twice: the first read's time and the second's.
fn oldest_page(
    daemon: &mut Daemon,
    session: &Session,
    outline: &Value,
    problems: &mut Vec<String>,
) -> Option<(f64, f64)> {
    let label = session.written.label;
    let marks = outline["turns"].as_array()?;
    let (Some(next), Some(watermark)) = (
        marks
            .get(PAGE)
            .and_then(|mark| mark["first_ordinal"].as_i64()),
        outline["watermark"].as_str(),
    ) else {
        problems.push(format!(
            "the session with {label}: no page lies before its newest"
        ));
        return None;
    };
    let path = format!(
        "/api/sessions/{}/turns?before={next}&watermark={watermark}",
        session.id
    );
    let mut reads = Vec::new();
    for _ in 0..2 {
        let asked = Instant::now();
        let answer = daemon.get(&path);
        reads.push(tenths(asked.elapsed().as_secs_f64() * 1_000.0));
        let Some((200, body)) = answer else {
            problems.push(format!(
                "the session with {label}: the oldest page answered {:?}",
                answer.map(|(status, _)| status)
            ));
            return None;
        };
        let page: Value = serde_json::from_str(&body).expect("a turn page is JSON");
        let first = page["turns"][0]["key"].clone();
        if page["turns"].as_array().map_or(0, Vec::len) != PAGE
            || first != marks[0]["key"]
            || page["more_before"] != false
        {
            problems.push(format!(
                "the session with {label}: the oldest page is not its first {PAGE} turns"
            ));
            return None;
        }
    }
    Some((reads[0], reads[1]))
}

/// The prompts and the last reply of a generated transcript.
fn written(path: &Path, native: &str, label: &'static str) -> Written {
    let text = std::fs::read_to_string(path).expect("reading a generated transcript");
    let mut prompts = Vec::new();
    let mut last_reply = None;
    for line in text.lines() {
        let record: Value = serde_json::from_str(line).expect("a generated line is JSON");
        let content = &record["message"]["content"];
        match record["type"].as_str() {
            Some("user") => {
                if let Some(prompt) = content.as_str() {
                    prompts.push(prompt.to_owned());
                }
            }
            Some("assistant") => {
                if let Some(text) = content
                    .as_array()
                    .into_iter()
                    .flatten()
                    .rev()
                    .find(|block| block["type"] == "text")
                    .and_then(|block| block["text"].as_str())
                {
                    last_reply = Some(text.to_owned());
                }
            }
            _ => {}
        }
    }
    Written {
        label,
        native: native.to_owned(),
        prompts,
        last_reply: last_reply.expect("a generated session replies"),
    }
}

/// Take every `end_turn` out of a generated transcript: a session whose
/// agent records no ends.
fn strip_ends(path: &Path) {
    let text = std::fs::read_to_string(path).expect("reading a generated transcript");
    assert!(text.contains(ENDS), "the generator writes end_turn");
    std::fs::write(path, text.replace(ENDS, NO_END)).expect("rewriting a transcript");
}
