//! A daemon of several stores, driven as a supervisor drives it: a home of
//! ground-truth fixture trees, a record of stores (format 2) written as JSON,
//! the real binary, and its HTTP surface as the witness. Nothing here reads a
//! live home. Every wait has a ceiling that means "broken"; no caller asserts
//! a duration.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// The session of the `basic-chat` fixture.
pub const BASIC_SESSION: &str = "665e3e71-7c12-4810-925a-e8b92cb6f29d";
/// The session of the `tool-use` fixture.
pub const TOOL_SESSION: &str = "13f3a252-bd0a-415b-a20b-d6d6b139aaa1";

/// How long anything a test waits for may take before it is called broken.
pub const CEILING: Duration = Duration::from_secs(120);

/// A Claude Code fixture's config folder: the tree its own root holds.
pub fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../groundtruth/claude-code/fixtures/2.1.241")
        .join(name)
        .join("claude-config")
}

/// Copies a tree, each file last written a minute ago. A database written
/// within the last second goes by a time that is not its own yet
/// (`rosetta_capture::settled_ms`), so two reads of a copy made just now could
/// keep different times.
pub fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    let mut entries = std::fs::read_dir(from)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let source = entry.path();
        let destination = to.join(entry.file_name());
        if source.is_dir() {
            copy_tree(&source, &destination);
        } else {
            std::fs::copy(source, &destination).unwrap();
            let written = std::time::SystemTime::now() - Duration::from_secs(60);
            let file = File::options().write(true).open(&destination).unwrap();
            file.set_modified(written).unwrap();
        }
    }
}

/// The one transcript file under `root`'s `projects/` named `<session>.jsonl`.
pub fn transcript(root: &Path, session: &str) -> PathBuf {
    let projects = root.join("projects");
    for folder in std::fs::read_dir(&projects).unwrap() {
        let candidate = folder.unwrap().path().join(format!("{session}.jsonl"));
        if candidate.is_file() {
            return candidate;
        }
    }
    panic!("no transcript of {session} under {}", projects.display());
}

/// The top-level transcripts' native ids of a generated Claude Code root.
pub fn generated_ids(root: &Path) -> Vec<String> {
    let mut ids = Vec::new();
    for project in std::fs::read_dir(root.join("projects")).unwrap() {
        let project = project.unwrap();
        if !project.file_type().unwrap().is_dir() {
            continue;
        }
        for file in std::fs::read_dir(project.path()).unwrap() {
            let file = file.unwrap();
            let name = file.file_name().into_string().unwrap();
            if file.file_type().unwrap().is_file()
                && let Some(stem) = name.strip_suffix(".jsonl")
            {
                ids.push(stem.to_string());
            }
        }
    }
    ids.sort();
    ids
}

/// A verifier fixture needs real ancestors all the way to the root. On
/// macOS the normal temporary base is often under /var, a system symlink.
/// Resolve that base before creating any paths captured in store receipts.
pub fn fixture_dir() -> tempfile::TempDir {
    let base = std::env::temp_dir();
    #[cfg(unix)]
    let base = base.canonicalize().unwrap();
    tempfile::tempdir_in(base).unwrap()
}

/// A home whose Claude Code root (`~/.claude`) holds the `basic-chat`
/// fixture, a data root, and the record a supervisor would write.
pub struct Home {
    temp: tempfile::TempDir,
    pub home: PathBuf,
    pub db: PathBuf,
    pub record: PathBuf,
}

impl Default for Home {
    fn default() -> Self {
        Self::new()
    }
}

impl Home {
    pub fn new() -> Self {
        let temp = fixture_dir();
        let home = temp.path().join("home");
        copy_tree(&fixture("basic-chat"), &home.join(".claude"));
        let db = temp.path().join("data/rosetta.db");
        let record = temp.path().join("record.json");
        Self {
            temp,
            home,
            db,
            record,
        }
    }

    /// The test's own folder, for files beside the home.
    pub fn path(&self) -> &Path {
        self.temp.path()
    }

    /// An absolute Claude Code root named `name` holding the config folders of
    /// `fixtures`, merged.
    pub fn root(&self, name: &str, fixtures: &[&str]) -> PathBuf {
        let root = self.temp.path().join("roots").join(name);
        for name in fixtures {
            copy_tree(&fixture(name), &root);
        }
        root
    }

    /// Write the record of stores: `stores` is the record's `stores` array.
    pub fn write_record(&self, stores: serde_json::Value) {
        let record = serde_json::json!({ "format": 2, "stores": stores });
        std::fs::write(&self.record, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
    }

    /// Write the record of stores with a `delete` list.
    pub fn write_record_deleting(&self, stores: serde_json::Value, delete: &[&str]) {
        let record = serde_json::json!({ "format": 2, "stores": stores, "delete": delete });
        std::fs::write(&self.record, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
    }

    /// Write the record file as `text`, whatever it holds.
    pub fn write_record_text(&self, text: &str) {
        std::fs::write(&self.record, text).unwrap();
    }

    /// `<db>.stores`, where every store's folder lives.
    pub fn stores_root(&self) -> PathBuf {
        PathBuf::from(format!("{}.stores", self.db.display()))
    }

    /// The folder of store `name`.
    pub fn store(&self, name: &str) -> PathBuf {
        self.stores_root().join(name)
    }

    /// `rosettad serve` over this home and record, on a free port.
    pub fn serve(&self, extra: &[&str]) -> Command {
        let mut args = vec![
            "--db",
            self.db.to_str().unwrap(),
            "--home",
            self.home.to_str().unwrap(),
            "--enroll",
            self.record.to_str().unwrap(),
            "--addr",
            "127.0.0.1:0",
        ];
        args.extend_from_slice(extra);
        if let Some(binary) = option_env!("CARGO_BIN_EXE_rosettad") {
            let mut command = Command::new(binary);
            command.arg("serve").args(args);
            return command;
        }
        // Split reload tests run cmd_serve in a child of the unit test
        // executable so the copy barrier is absent from the shipping binary.
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "split_reload::child", "--nocapture"])
            .env(
                "ROSETTA_TEST_SPLIT_ARGS",
                serde_json::to_string(&args).unwrap(),
            );
        command
    }

    /// One finite serve: every store builds or warms, then the daemon ends.
    pub fn serve_once(&self, extra: &[&str]) -> Output {
        let mut args = vec!["--ticks", "0"];
        args.extend_from_slice(extra);
        self.serve(&args).output().unwrap()
    }

    /// A long-running serve, up once its ready line names its origin.
    pub fn spawn(&self, extra: &[&str]) -> Daemon {
        let stderr = self
            .temp
            .path()
            .join(format!("stderr-{}.log", unique_suffix()));
        let mut command = self.serve(extra);
        #[cfg(windows)]
        command
            .env("ROSETTAD_STOP_ON_STDIN_EOF", "1")
            .stdin(Stdio::piped());
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::from(File::create(&stderr).unwrap()))
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = sender.send(line);
            }
        });
        let mut daemon = Daemon {
            child,
            origin: String::new(),
            lines,
            seen: Vec::new(),
            stderr,
        };
        let deadline = Instant::now() + CEILING;
        daemon.origin = loop {
            let line = daemon
                .lines
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("no ready line; stderr:\n{}", daemon.stderr()));
            daemon.seen.push(line.clone());
            if let Some(origin) = line
                .split_whitespace()
                .find(|word| word.starts_with("http://"))
            {
                break origin.to_string();
            }
        };
        daemon
    }
}

fn unique_suffix() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

/// A running daemon. Dropping it kills it.
pub struct Daemon {
    child: Child,
    pub origin: String,
    lines: mpsc::Receiver<String>,
    seen: Vec<String>,
    stderr: PathBuf,
}

impl Daemon {
    pub fn get(&self, path: &str) -> serde_json::Value {
        let (status, body) = request(&self.origin, "GET", path, None);
        assert_eq!(status, 200, "GET {path}: {body}");
        body
    }

    pub fn post(&self, path: &str, body: &serde_json::Value) -> (u16, serde_json::Value) {
        request(&self.origin, "POST", path, Some(body))
    }

    /// [`Daemon::post`] of a body of an exact text.
    pub fn post_text(&self, path: &str, body: &str) -> (u16, serde_json::Value) {
        exchange(&self.origin, "POST", path, Some(body))
    }

    /// Stop the daemon where it stands (`STOP`), or let it run again
    /// (`CONT`). A stopped daemon writes nothing more, and what it had
    /// written still reaches its readers.
    #[cfg(unix)]
    pub fn signal(&self, name: &str) {
        let sent = Command::new("kill")
            .arg(format!("-{name}"))
            .arg(self.child.id().to_string())
            .status()
            .unwrap();
        assert!(sent.success(), "kill -{name}: {sent}");
    }

    /// What the daemon has written to stderr so far.
    pub fn stderr(&self) -> String {
        std::fs::read_to_string(&self.stderr).unwrap_or_default()
    }

    /// Every stdout line so far, the ready line among them.
    pub fn stdout(&mut self) -> Vec<String> {
        while let Ok(line) = self.lines.try_recv() {
            self.seen.push(line);
        }
        self.seen.clone()
    }

    /// Poll `GET path` until `done` holds, within the ceiling.
    pub fn wait_for(
        &self,
        path: &str,
        what: &str,
        mut done: impl FnMut(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        let deadline = Instant::now() + CEILING;
        loop {
            let body = self.get(path);
            if done(&body) {
                return body;
            }
            assert!(
                Instant::now() < deadline,
                "{what}: never true; last {path}: {body}\nstderr:\n{}",
                self.stderr()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The session ids `/api/sessions` lists, sorted.
    pub fn session_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.get("/api/sessions")["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids
    }

    /// The exit status once the daemon has exited within `limit`, else `None`.
    pub fn exited_within(&mut self, limit: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Request the same graceful shutdown that a managed daemon receives on this OS.
    pub fn request_stop(&mut self) {
        #[cfg(windows)]
        drop(self.child.stdin.take().expect("supervisor pipe"));
        #[cfg(not(windows))]
        {
            let sent = Command::new("kill")
                .args(["-INT", &self.child.id().to_string()])
                .status()
                .unwrap();
            assert!(sent.success());
        }
    }

    /// Ask the daemon to drain, then wait for exit within the ceiling.
    pub fn interrupt(mut self) -> ExitStatus {
        self.request_stop();
        let deadline = Instant::now() + CEILING;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "the daemon never exited; stderr:\n{}",
                self.stderr()
            );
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

/// One HTTP/1.1 exchange; the status and the JSON body (`null` when empty).
pub fn request(
    origin: &str,
    method: &str,
    path: &str,
    body: Option<&serde_json::Value>,
) -> (u16, serde_json::Value) {
    let text = body.map(ToString::to_string);
    exchange(origin, method, path, text.as_deref())
}

/// [`request`] with a body of an exact text.
pub fn exchange(
    origin: &str,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> (u16, serde_json::Value) {
    let address = origin.strip_prefix("http://").unwrap();
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(CEILING)).unwrap();
    let payload = body.unwrap_or_default();
    let content = if body.is_some() {
        format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        )
    } else {
        String::new()
    };
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {address}\r\n{content}Connection: close\r\n\r\n{payload}"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let status = response
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("{method} {path}: no status\n{response}"));
    let text = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or_default();
    let json = if text.trim().is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_str(text).unwrap_or_else(|error| panic!("{path}: {error}\n{response}"))
    };
    (status, json)
}

/// `POST path` with the body `{}`, its head and its body written apart, the
/// body `gap` after the head, as a client whose request crosses in two
/// writes sends it. The status, or the error reading the answer met: a
/// server that closes the connection with the body still unread resets it,
/// and on macOS the reset takes the answer with it.
pub fn post_with_late_body(origin: &str, path: &str, gap: Duration) -> std::io::Result<u16> {
    let address = origin.strip_prefix("http://").unwrap();
    let mut stream = TcpStream::connect(address)?;
    stream.set_read_timeout(Some(CEILING))?;
    stream.write_all(
        format!(
            "POST {path} HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\n\
             Content-Length: 2\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )?;
    std::thread::sleep(gap);
    // A server that has already answered and closed may refuse the body;
    // what counts is whether its answer can be read.
    let _ = stream.write_all(b"{}");
    let mut response = Vec::new();
    stream.read_to_end(&mut response)?;
    Ok(String::from_utf8_lossy(&response)
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("POST {path}: no status")))
}

/// The frames a meta socket of `origin` reads until `done` holds of them, while
/// `act` runs once the first snapshot is in.
pub fn meta_frames_until(
    origin: &str,
    act: impl FnOnce() + Send + 'static,
    done: impl Fn(&[serde_json::Value]) -> bool,
) -> Vec<serde_json::Value> {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    let address = origin.strip_prefix("http://").unwrap();
    let reading = async {
        let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}/ws/meta"))
            .await
            .unwrap();
        let mut seen: Vec<serde_json::Value> = Vec::new();
        let mut act = Some(act);
        let mut acting = None;
        let deadline = tokio::time::Instant::now() + CEILING;
        while !done(&seen) {
            let message = tokio::time::timeout_at(deadline, socket.next())
                .await
                .unwrap_or_else(|_| panic!("the frame never came; frames: {seen:?}"));
            let Some(Ok(Message::Text(text))) = message else {
                if matches!(message, Some(Ok(Message::Ping(_) | Message::Pong(_)))) {
                    continue;
                }
                panic!("the socket ended; frames: {seen:?}");
            };
            seen.push(serde_json::from_str(text.as_str()).unwrap());
            if seen.last().unwrap()["frame"] == "meta_snapshot"
                && let Some(act) = act.take()
            {
                acting = Some(tokio::task::spawn_blocking(act));
            }
        }
        if let Some(acting) = acting {
            acting.await.unwrap();
        }
        seen
    };
    tokio::runtime::Runtime::new().unwrap().block_on(reading)
}

/// The session ids a projection holds, sorted.
pub fn projection_sessions(db: &Path) -> Vec<String> {
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let mut statement = conn.prepare("SELECT id FROM session ORDER BY id").unwrap();
    statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<String>, _>>()
        .unwrap()
}

/// The native session ids a projection holds, sorted.
pub fn projection_native_sessions(db: &Path) -> Vec<String> {
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let mut statement = conn
        .prepare("SELECT native_session_id FROM session ORDER BY native_session_id")
        .unwrap();
    statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<String>, _>>()
        .unwrap()
}

/// The text of every message a projection holds, by session, in its order.
pub fn projection_messages(db: &Path) -> Vec<(String, Option<String>)> {
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let mut statement = conn
        .prepare(
            "SELECT s.native_session_id, m.content
             FROM message m JOIN session s ON s.id = m.session_id
             ORDER BY s.native_session_id, m.ordinal",
        )
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// `(id, enabled)` of every runtime a projection holds, by id.
pub fn projection_runtimes(db: &Path) -> Vec<(String, bool)> {
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let mut statement = conn
        .prepare("SELECT id, enabled FROM agent_runtime ORDER BY id")
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

/// Stdout of a finished run, after asserting it succeeded.
pub fn succeeded(output: &Output) -> String {
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The member files directly under a store's media folder: a digest and one
/// extension (rendition caches and tempfiles are not members).
pub fn store_members(store: &Path) -> Vec<String> {
    let Ok(read) = std::fs::read_dir(store.join("store.db.assets")) else {
        return Vec::new();
    };
    let mut names: Vec<String> = read
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| {
            name.split_once('.').is_some_and(|(digest, extension)| {
                digest.len() == 64
                    && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                    && !extension.contains('.')
            })
        })
        .collect();
    names.sort();
    names
}

/// One more user turn of the `tool-use` session: a text past the inline
/// limit (a text member) and an inline picture (an image member).
pub fn append_picture_and_long_text(transcript: &Path) {
    let mut lines = std::fs::read_to_string(transcript).unwrap();
    lines.push_str(
        &serde_json::json!({
            "type": "user",
            "parentUuid": "85acd8c4-dd52-415f-b562-fc3de3418ed7",
            "isSidechain": false,
            "message": {"role": "user", "content": [
                {"type": "text", "text": "a long note about the move. ".repeat(1500)},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png",
                    "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+ip1sAAAAASUVORK5CYII="}},
            ]},
            "uuid": "33333333-3333-3333-3333-333333333333",
            "timestamp": "2026-08-25T02:35:20.000Z",
            "sessionId": TOOL_SESSION,
            "version": "2.1.241",
            "cwd": "/private/tmp/rosetta-farm/tool-use/project",
            "gitBranch": "HEAD",
            "userType": "external",
        })
        .to_string(),
    );
    lines.push('\n');
    std::fs::write(transcript, lines).unwrap();
}

/// The status `GET path` answers, whatever its body (a member's is no JSON).
pub fn status_of(origin: &str, path: &str) -> u16 {
    let address = origin.strip_prefix("http://").unwrap();
    let mut stream = std::net::TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(CEILING)).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    String::from_utf8_lossy(&response)
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("GET {path}: no status"))
}
