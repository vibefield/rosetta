//! A warm start tails the sessions its projection already holds before it
//! takes its inventory. The real binary over a ground-truth fixture tree, an
//! enrollment file, and the daemon's own HTTP surface and `--json --profile`
//! lines as the witnesses. Nothing here reads a live home.
//!
//! Every wait has a ceiling that means "broken", never "slow": no test here
//! asserts a duration.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rosetta_core::ids;

const KNOWN_SESSION: &str = "665e3e71-7c12-4810-925a-e8b92cb6f29d";
const KNOWN_CWD: &str = "/private/tmp/rosetta-farm/basic-chat/project";
const NEW_SESSION: &str = "00000000-0000-4000-8000-0000000c0ffe";
const CEILING: Duration = Duration::from_secs(30);

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let destination = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &destination);
        } else {
            std::fs::copy(entry.path(), destination).unwrap();
        }
    }
}

struct Bench {
    _temp: tempfile::TempDir,
    home: PathBuf,
    db: PathBuf,
    enroll: PathBuf,
}

impl Bench {
    /// The fixture's one conversation plus `extra` more, imported by a
    /// finite serve and stopped: the state a restart starts from.
    fn imported(extra: usize) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        copy_tree(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../groundtruth/claude-code/fixtures/2.1.241/basic-chat/claude-config"),
            &home.join(".claude"),
        );
        let enroll = temp.path().join("enroll.json");
        std::fs::write(
            &enroll,
            r#"{"format":1,"enabled_kinds":["claude-code"],"runtimes":[]}"#,
        )
        .unwrap();
        let bench = Self {
            db: temp.path().join("index/rosetta.db"),
            _temp: temp,
            home,
            enroll,
        };
        for index in 0..extra {
            bench.write_line(
                &format!("00000000-0000-4000-8000-{index:012}"),
                &format!("prompt {index}"),
            );
        }
        let output = bench.serve(&["--ticks", "0"]).output().unwrap();
        assert!(
            output.status.success(),
            "import: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        bench
    }

    fn serve(&self, extra: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rosettad"));
        command
            .args(["serve", "--db", self.db.to_str().unwrap()])
            .args(["--home", self.home.to_str().unwrap()])
            .args(["--enroll", self.enroll.to_str().unwrap()])
            .args(["--addr", "127.0.0.1:0"])
            .args(extra);
        command
    }

    /// Append one user prompt to a conversation of the fixture's project.
    fn write_line(&self, session: &str, words: &str) {
        let path = self
            .home
            .join(".claude/projects/-private-tmp-rosetta-farm-basic-chat-project")
            .join(format!("{session}.jsonl"));
        let line = serde_json::json!({
            "type": "user", "sessionId": session,
            "uuid": format!("{session}-{}", words.len()),
            "parentUuid": null, "isSidechain": false, "userType": "external",
            "timestamp": "2026-05-01T00:00:00.000Z", "cwd": KNOWN_CWD,
            "gitBranch": "main", "version": "2.1.241",
            "message": {"role": "user", "content": words},
        });
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(file, "{line}").unwrap();
    }
}

/// A long-running serve with its stdout lines, until dropped.
struct Daemon {
    child: Child,
    lines: mpsc::Receiver<String>,
    seen: Vec<String>,
    origin: String,
}

impl Daemon {
    fn start(bench: &Bench, extra: &[&str]) -> Self {
        let mut child = bench
            .serve(&["--json"])
            .args(extra)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = sender.send(line);
            }
        });
        let mut daemon = Self {
            child,
            lines,
            seen: Vec::new(),
            origin: String::new(),
        };
        let ready = daemon.until(|event| event["event"] == "ready");
        daemon.origin = ready["origin"].as_str().unwrap().to_owned();
        daemon
    }

    /// Read stdout until a JSON line `wanted` accepts, keeping every line.
    fn until(&mut self, wanted: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
        let deadline = Instant::now() + CEILING;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self
                .lines
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("stdout so far:\n{}", self.seen.join("\n")));
            self.seen.push(line.clone());
            if let Ok(event) = serde_json::from_str::<serde_json::Value>(&line)
                && wanted(&event)
            {
                return event;
            }
        }
    }

    fn get(&self, path: &str) -> serde_json::Value {
        let address = self.origin.strip_prefix("http://").unwrap();
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let body = response.split_once("\r\n\r\n").map_or("", |(_, body)| body);
        serde_json::from_str(body).unwrap_or_else(|error| panic!("{path}: {error}\n{response}"))
    }

    fn eventually(&self, what: &str, holds: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + CEILING;
        while !holds(self) {
            assert!(Instant::now() < deadline, "never: {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// SIGINT, then the exit, within the ceiling.
    fn interrupt(mut self) -> std::process::ExitStatus {
        let sent = Command::new("kill")
            .args(["-INT", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
        let deadline = Instant::now() + CEILING;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "the daemon never exited");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One counter of a stage line's report (`"records framed   3"`).
fn counter(stage: &serde_json::Value, name: &str) -> u64 {
    let report = stage["report"].as_str().unwrap();
    report
        .lines()
        .find_map(|line| {
            let value = line.strip_prefix(name)?;
            value.trim().parse().ok()
        })
        .unwrap_or_else(|| panic!("no {name:?} in {report}"))
}

fn stage_of<'a>(event: &'a serde_json::Value, stage: &str) -> Option<&'a serde_json::Value> {
    (event["event"] == "stage-profile" && event["command"] == "serve" && event["stage"] == stage)
        .then_some(event)
}

/// Import, stop, append to a known conversation and add a new one, start
/// again: the appended line is read by the first tail, before the inventory,
/// and the new conversation is listed once the inventory is taken. The phase
/// says `live` from the first answer.
#[test]
fn a_line_appended_while_down_is_read_by_the_first_tail_and_a_new_session_by_the_inventory() {
    let bench = Bench::imported(200);
    bench.write_line(KNOWN_SESSION, "tonatiuh appended while the daemon was down");
    bench.write_line(NEW_SESSION, "mixcoatl in a conversation of its own");

    let mut daemon = Daemon::start(&bench, &["--profile"]);
    let first = daemon.get("/api/status");
    assert_eq!(
        first["daemon"]["ingest"]["phase"], "live",
        "a warm start answers live at once: {first}"
    );

    let runtime = ids::runtime_id("claude-code", "~/.claude");
    let known = ids::session_id(&runtime, KNOWN_SESSION);
    daemon.eventually("the appended line is readable", |daemon| {
        daemon
            .get(&format!("/api/sessions/{known}/timeline?limit=50"))
            .to_string()
            .contains("tonatiuh")
    });
    daemon.eventually("the new conversation is listed", |daemon| {
        daemon.get(&format!("/api/sessions?native_session_id={NEW_SESSION}"))["sessions"]
            .as_array()
            .is_some_and(|rows| rows.len() == 1)
    });

    // The order of the start's work, from its own profile lines.
    daemon.until(|event| stage_of(event, "live-catch-up").is_some());
    let stages: Vec<serde_json::Value> = daemon
        .seen
        .iter()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["event"] == "stage-profile")
        .collect();
    // What a failure prints: each line's stage and agent, not its report.
    let order: Vec<String> = stages
        .iter()
        .map(|event| format!("{}({})", event["stage"], event["agent"]))
        .collect();
    let at = |stage: &str| {
        stages
            .iter()
            .position(|event| stage_of(event, stage).is_some())
            .unwrap_or_else(|| panic!("no {stage} line in {order:?}"))
    };
    let (tail, skim, catch_up) = (at("warm-tail"), at("warm-skim"), at("live-catch-up"));
    assert!(tail < skim && skim < catch_up, "{order:?}");
    assert_eq!(stages[tail]["agent"], "claude-code");
    assert!(
        counter(&stages[tail], "records framed") >= 1,
        "the appended record was framed by the first tail: {}",
        stages[tail]
    );
    assert_eq!(
        counter(&stages[tail], "files skimmed"),
        0,
        "the first tail skims nothing: {}",
        stages[tail]
    );
    assert!(
        counter(&stages[skim], "files skimmed") >= 1,
        "the inventory skims: {}",
        stages[skim]
    );

    let after = daemon.get("/api/status");
    assert_eq!(after["daemon"]["ingest"]["phase"], "live", "{after}");
    let exit = daemon.interrupt();
    assert!(exit.success(), "{exit}");
}

/// The first tail's work before any inventory does not grow with the history:
/// it asks the store about the census's newest transcripts only, a bounded
/// number of them, and stats those. On a history larger than that bound, the
/// line appended while the daemon was down, its file the newest, is still read
/// by the first tail; everything else waits for the inventory, as before.
#[test]
fn the_first_tail_reads_the_newest_sources_only() {
    let bound = rosetta_pipeline::LiveRunner::FIRST_TAIL_SOURCES as u64;
    let bench = Bench::imported(200);
    assert!(bound < 201, "the history outgrows the bound");
    bench.write_line(
        KNOWN_SESSION,
        "xochiquetzal appended while the daemon was down",
    );

    let mut daemon = Daemon::start(&bench, &["--profile"]);
    let tail = daemon.until(|event| stage_of(event, "warm-tail").is_some());
    let stated = counter(&tail, "live poll files");
    assert!(
        (1..=bound).contains(&stated),
        "the first tail stat'ed {stated} of 201 known sources, bound {bound}: {tail}"
    );
    assert_eq!(
        counter(&tail, "live poll cursor reads"),
        0,
        "the first tail reads no cursor row one at a time: {tail}"
    );
    assert!(
        counter(&tail, "records framed") >= 1,
        "the appended record was framed by the first tail: {tail}"
    );
    let runtime = ids::runtime_id("claude-code", "~/.claude");
    let known = ids::session_id(&runtime, KNOWN_SESSION);
    daemon.eventually("the appended line is readable", |daemon| {
        daemon
            .get(&format!("/api/sessions/{known}/timeline?limit=50"))
            .to_string()
            .contains("xochiquetzal")
    });
    let exit = daemon.interrupt();
    assert!(exit.success(), "{exit}");
}

/// A stop at the ready line, while the first tail or the inventory runs,
/// ends the process cleanly.
#[cfg(unix)]
#[test]
fn sigint_at_the_ready_line_exits_cleanly() {
    let bench = Bench::imported(200);
    bench.write_line(
        KNOWN_SESSION,
        "cihuacoatl appended while the daemon was down",
    );
    let daemon = Daemon::start(&bench, &["--profile"]);
    let exit = daemon.interrupt();
    assert!(exit.success(), "{exit}");
}
