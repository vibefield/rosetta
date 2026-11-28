//! One `rosettad serve` under test: its lines as they arrive, its HTTP
//! surface over one kept connection, and its stop.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::Value;

/// One line the daemon printed, stamped when it was read.
#[derive(Debug, Clone)]
pub struct Line {
    pub at: Instant,
    pub stderr: bool,
    pub text: String,
    /// The line as JSON, when it is a JSON object on stdout.
    pub json: Option<Value>,
}

/// How a SIGINT ended.
#[derive(Debug, Clone)]
pub struct Stopped {
    /// From the signal to the exit the process reported.
    pub exit_ms: f64,
    /// The cold build's sync of its staged ledger, as the daemon reported it.
    pub barrier_ms: Option<f64>,
    /// It exited by itself, with status 0.
    pub clean: bool,
    pub status: Option<ExitStatus>,
}

/// The rosettad a leg serves with: the one `ROSETTA_BUDGET_DAEMON` names (a
/// control, another build of the daemon run by this harness), else the binary
/// this test was built with.
pub fn binary() -> PathBuf {
    std::env::var_os("ROSETTA_BUDGET_DAEMON").map_or_else(
        || PathBuf::from(env!("CARGO_BIN_EXE_rosettad")),
        PathBuf::from,
    )
}

/// Whether the daemon under test is a control rather than this build.
pub fn is_control() -> bool {
    std::env::var_os("ROSETTA_BUDGET_DAEMON").is_some()
}

pub struct Daemon {
    pid: u32,
    lines: mpsc::Receiver<Line>,
    log: Vec<Line>,
    exited: mpsc::Receiver<(Instant, ExitStatus)>,
    exit: Option<(Instant, ExitStatus)>,
    http: Option<Http>,
    pub ready_at: Option<Instant>,
}

impl Daemon {
    /// `rosettad serve` over `home` and `db` with `enroll`, printing JSON
    /// events and stage profiles.
    pub fn start(home: &Path, db: &Path, enroll: &Path) -> Self {
        let mut child = Command::new(binary())
            .args(["serve", "--db"])
            .arg(db)
            .args(["--addr", "127.0.0.1:0", "--json", "--profile", "--home"])
            .arg(home)
            .arg("--enroll")
            .arg(enroll)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawning rosettad serve");
        let pid = child.id();
        let (sender, lines) = mpsc::channel();
        for (pipe, stderr) in [
            (
                Box::new(child.stdout.take().unwrap()) as Box<dyn Read + Send>,
                false,
            ),
            (Box::new(child.stderr.take().unwrap()), true),
        ] {
            let sender = sender.clone();
            std::thread::spawn(move || {
                for text in BufReader::new(pipe).lines().map_while(Result::ok) {
                    let json = (!stderr && text.starts_with('{'))
                        .then(|| serde_json::from_str::<Value>(&text).ok())
                        .flatten();
                    let line = Line {
                        at: Instant::now(),
                        stderr,
                        text,
                        json,
                    };
                    if sender.send(line).is_err() {
                        break;
                    }
                }
            });
        }
        let (done, exited) = mpsc::channel();
        std::thread::spawn(move || {
            if let Ok(status) = child.wait() {
                let _ = done.send((Instant::now(), status));
            }
        });
        Self {
            pid,
            lines,
            log: Vec::new(),
            exited,
            exit: None,
            http: None,
            ready_at: None,
        }
    }

    /// The last lines read, for a failure message.
    pub fn tail(&self, count: usize) -> String {
        self.log[self.log.len().saturating_sub(count)..]
            .iter()
            .map(|line| format!("{}{}", if line.stderr { "stderr: " } else { "" }, line.text))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Read whatever lines have arrived, without waiting.
    pub fn drain(&mut self) {
        while let Ok(line) = self.lines.try_recv() {
            self.log.push(line);
        }
    }

    fn exited(&mut self) -> bool {
        if self.exit.is_none()
            && let Ok(exit) = self.exited.try_recv()
        {
            self.exit = Some(exit);
        }
        self.exit.is_some()
    }

    /// The first line from `from` on that `matches`, waiting up to `ceiling`
    /// for it: its index in the log and the line. `None` when the ceiling
    /// passed, or the process ended, first.
    pub fn wait_line(
        &mut self,
        from: usize,
        ceiling: Duration,
        matches: impl Fn(&Line) -> bool,
    ) -> Option<(usize, Line)> {
        let deadline = Instant::now() + ceiling;
        let mut next = from;
        loop {
            while next < self.log.len() {
                if matches(&self.log[next]) {
                    return Some((next, self.log[next].clone()));
                }
                next += 1;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            match self
                .lines
                .recv_timeout((deadline - now).min(Duration::from_millis(50)))
            {
                Ok(line) => self.log.push(line),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if self.exited() {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    /// Wait for the `ready` event; from then on the daemon answers HTTP.
    pub fn wait_ready(&mut self, ceiling: Duration) -> Option<Instant> {
        let (_, line) = self.wait_line(0, ceiling, |line| {
            line.json
                .as_ref()
                .is_some_and(|json| json["event"] == "ready")
        })?;
        let origin = line.json.as_ref()?["origin"].as_str()?.to_owned();
        let address = origin.strip_prefix("http://")?.trim_end_matches('/');
        self.http = Some(Http::new(address));
        self.ready_at = Some(line.at);
        Some(line.at)
    }

    /// `GET path`: its status code and body, or `None` when the daemon did
    /// not answer.
    pub fn get(&mut self, path: &str) -> Option<(u16, String)> {
        self.http.as_mut()?.get(path)
    }

    /// `GET path` as JSON, when it answered 200 with JSON.
    pub fn get_json(&mut self, path: &str) -> Option<Value> {
        match self.get(path)? {
            (200, body) => serde_json::from_str(&body).ok(),
            _ => None,
        }
    }

    /// `/api/status`.
    pub fn status(&mut self) -> Option<Value> {
        self.get_json("/api/status")
    }

    /// Wait, reading the status every 100 ms, until the daemon is live,
    /// published, searchable, and every one of `runtimes` runtimes has ticked
    /// past its catch-up. False when `ceiling` passed first.
    pub fn settle(&mut self, runtimes: usize, ceiling: Duration) -> bool {
        let deadline = Instant::now() + ceiling;
        loop {
            if let Some(status) = self.status() {
                let rows = status["daemon"]["runtimes"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                if status["canonical_ready"] == true
                    && status["daemon"]["ingest"]["phase"] == "live"
                    && status["search"]["readiness"] == "ready"
                    && rows.len() >= runtimes
                    && rows.iter().all(|row| row["ticks"].as_u64() >= Some(2))
                {
                    return true;
                }
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The ingest phase the status says now.
    pub fn phase(&mut self) -> Option<String> {
        self.status()?["daemon"]["ingest"]["phase"]
            .as_str()
            .map(str::to_owned)
    }

    /// Every `stage-profile` event of `serve` named `stage`: when its line
    /// was read, and its `wallMs`.
    pub fn stages(&mut self, stage: &str) -> Vec<(Instant, f64)> {
        self.drain();
        self.log
            .iter()
            .filter_map(|line| {
                let json = line.json.as_ref()?;
                (json["event"] == "stage-profile"
                    && json["command"] == "serve"
                    && json["stage"] == stage)
                    .then(|| json["wallMs"].as_f64().map(|wall| (line.at, wall)))
                    .flatten()
            })
            .collect()
    }

    /// Every `stage-profile` event of `serve` named `stage`: its agent, its
    /// `wallMs` and the counters it reports.
    pub fn stage_reports(&mut self, stage: &str) -> Vec<(String, f64, String)> {
        self.drain();
        self.log
            .iter()
            .filter_map(|line| {
                let json = line.json.as_ref()?;
                (json["event"] == "stage-profile"
                    && json["command"] == "serve"
                    && json["stage"] == stage)
                    .then(|| {
                        (
                            json["agent"].as_str().unwrap_or("every agent").to_owned(),
                            json["wallMs"].as_f64().unwrap_or(0.0),
                            json["report"].as_str().unwrap_or_default().to_owned(),
                        )
                    })
            })
            .collect()
    }

    /// SIGINT, then wait up to `ceiling` for the process to end; past it,
    /// SIGKILL. The exit is timed from just before the signal is sent.
    pub fn interrupt(&mut self, ceiling: Duration) -> Stopped {
        let sent = Instant::now();
        if !self.exited() {
            let _ = Command::new("kill")
                .args(["-INT", &self.pid.to_string()])
                .status();
        }
        let mut killed = false;
        let exit = match self.exit {
            Some(exit) => Some(exit),
            None => match self.exited.recv_timeout(ceiling) {
                Ok(exit) => Some(exit),
                Err(_) => {
                    killed = true;
                    let _ = Command::new("kill")
                        .args(["-KILL", &self.pid.to_string()])
                        .status();
                    self.exited.recv_timeout(Duration::from_secs(10)).ok()
                }
            },
        };
        self.exit = exit;
        // The pipes close with the process: read every line it left.
        let deadline = Instant::now() + Duration::from_secs(5);
        while let Ok(line) = self
            .lines
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            self.log.push(line);
        }
        // A process that outlived even the SIGKILL is charged all the time
        // it was waited for.
        let exit_ms = match exit {
            Some((at, _)) => at.saturating_duration_since(sent),
            None => sent.elapsed(),
        }
        .as_secs_f64()
            * 1_000.0;
        Stopped {
            exit_ms,
            barrier_ms: self.log.iter().rev().find_map(barrier_ms),
            clean: !killed && exit.is_some_and(|(_, status)| status.success()),
            status: exit.map(|(_, status)| status),
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if !self.exited() {
            let _ = Command::new("kill")
                .args(["-KILL", &self.pid.to_string()])
                .status();
            let _ = self.exited.recv_timeout(Duration::from_secs(10));
        }
    }
}

/// The counters of a profile report that moved, `name value` each, joined by
/// ` · `. A report is a counter a line, `name value` or `name value ms`, as
/// `--profile` prints it; the derived rates (`… /s`) are left out.
pub fn counters_moved(report: &str) -> String {
    report
        .lines()
        .filter_map(|line| {
            let line = line.trim_end();
            if line.ends_with("/s") {
                return None;
            }
            let (rest, unit) = line
                .strip_suffix(" ms")
                .map_or((line, ""), |rest| (rest, " ms"));
            let (name, value) = rest.trim_end().rsplit_once(' ')?;
            let figure: f64 = value.parse().ok()?;
            (figure != 0.0).then(|| format!("{} {value}{unit}", name.trim()))
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The cold build's stop barrier, as serve reports it on stderr:
/// `stop barrier: staged raw ledger synced elapsed_ms=12.3`.
fn barrier_ms(line: &Line) -> Option<f64> {
    if !line.stderr {
        return None;
    }
    line.text
        .strip_prefix("stop barrier: staged raw ledger synced elapsed_ms=")?
        .trim()
        .parse()
        .ok()
}

/// A minimal HTTP/1.1 client over one kept connection, reopened when the
/// daemon closes it. Reads bodies by `Content-Length` or chunked framing.
struct Http {
    address: String,
    stream: Option<BufReader<TcpStream>>,
}

impl Http {
    fn new(address: &str) -> Self {
        Self {
            address: address.to_owned(),
            stream: None,
        }
    }

    fn get(&mut self, path: &str) -> Option<(u16, String)> {
        // A kept connection the server has closed fails on first use; one
        // fresh connection answers.
        for _ in 0..2 {
            if self.stream.is_none() {
                let stream = TcpStream::connect(&self.address).ok()?;
                stream.set_nodelay(true).ok()?;
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .ok()?;
                self.stream = Some(BufReader::new(stream));
            }
            match self.request(path) {
                Ok(answer) => return Some(answer),
                Err(_) => self.stream = None,
            }
        }
        None
    }

    fn request(&mut self, path: &str) -> std::io::Result<(u16, String)> {
        let address = self.address.clone();
        let reader = self.stream.as_mut().expect("a connection");
        write!(
            reader.get_mut(),
            "GET {path} HTTP/1.1\r\nHost: {address}\r\nAccept: application/json\r\n\r\n"
        )?;
        reader.get_mut().flush()?;
        let mut status_line = String::new();
        if reader.read_line(&mut status_line)? == 0 {
            return Err(std::io::Error::other("closed"));
        }
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or_else(|| std::io::Error::other(format!("status line {status_line:?}")))?;
        let mut length = None;
        let mut chunked = false;
        let mut close = false;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header)? == 0 {
                return Err(std::io::Error::other("closed in the headers"));
            }
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            let Some((name, value)) = header.split_once(':') else {
                continue;
            };
            let value = value.trim();
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => length = value.parse::<usize>().ok(),
                "transfer-encoding" => chunked = value.eq_ignore_ascii_case("chunked"),
                "connection" => close = value.eq_ignore_ascii_case("close"),
                _ => {}
            }
        }
        let mut body = Vec::new();
        if chunked {
            loop {
                let mut size = String::new();
                reader.read_line(&mut size)?;
                let size = usize::from_str_radix(size.trim().split(';').next().unwrap_or(""), 16)
                    .map_err(|_| std::io::Error::other("a chunk size"))?;
                let mut chunk = vec![0; size + 2];
                reader.read_exact(&mut chunk)?;
                if size == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..size]);
            }
        } else if let Some(length) = length {
            body.resize(length, 0);
            reader.read_exact(&mut body)?;
        } else {
            reader.read_to_end(&mut body)?;
            close = true;
        }
        if close {
            self.stream = None;
        }
        Ok((status, String::from_utf8_lossy(&body).into_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::counters_moved;

    #[test]
    fn a_report_says_the_counters_that_moved() {
        let report = "live poll time                       4200.1 ms\n\
                      live poll files                       30000\n\
                      live hint mapping time                   0.0 ms\n\
                      batches applied                           0\n\
                      publication RAM release and reopen time      2.5 ms\n\
                      read throughput                        12.0 MiB/s\n\
                      apply throughput                          0 ops/s\n";
        assert_eq!(
            counters_moved(report),
            "live poll time 4200.1 ms · live poll files 30000 · publication RAM release and \
             reopen time 2.5 ms"
        );
        assert_eq!(counters_moved(""), "");
    }
}
