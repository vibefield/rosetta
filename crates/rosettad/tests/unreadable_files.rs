//! One transcript the daemon has no permission to read costs it that
//! transcript: a fresh start publishes past it, a restart succeeds, a running
//! daemon goes on, a finite ingest refuses by name, and what the index
//! already held of it stays and is caught up once the file can be read.
//!
//! The real binary over ground-truth fixture trees. Taking a file's
//! permissions away stops nobody who runs as root, so each test says that it
//! is skipped there; `crates/pipeline/tests/unreadable.rs` holds the same
//! rules without permissions.
#![cfg(unix)]

mod support;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Instant;

use rosetta_capture::{Ledger, LedgerEntry, scan_ledger};
use serde_json::{Value, json};
use support::stores::{
    BASIC_SESSION, CEILING, Home as StoresHome, TOOL_SESSION, copy_tree, fixture, transcript,
};
use tempfile::TempDir;

/// The ground-truth Grok conversation, which a summary beside its transcript
/// tells as well.
const GROK_SESSION: &str = "01a03752-db6d-7210-a3d4-672b775ae289";
const GROK_FOLDER: &str = "%2Fprivate%2Ftmp%2Frosetta-farm%2Ftool-use%2Fproject";

struct Home {
    temp: TempDir,
    db: PathBuf,
    agent: &'static str,
    /// The agent's root, and the transcript a test locks.
    root: PathBuf,
    path: PathBuf,
}

impl Home {
    /// A home of two conversations, `BASIC_SESSION` and `TOOL_SESSION`, the
    /// second one's transcript locked. `None` where that stops nobody.
    fn locked() -> Option<Self> {
        let home = Self::new();
        home.lock().then_some(home)
    }

    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("home/.claude");
        for name in ["basic-chat", "tool-use"] {
            copy_tree(&fixture(name), &root);
        }
        let path = transcript(&root, TOOL_SESSION);
        Self::of(temp, "claude-code", root, path)
    }

    /// A home of the one Grok conversation, `GROK_SESSION`.
    fn grok() -> Self {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("home/.grok");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../groundtruth/grok/fixtures/1.0.5/tool-use/grok-home/sessions");
        copy_tree(&fixture, &root.join("sessions"));
        let path = root.join(format!(
            "sessions/{GROK_FOLDER}/{GROK_SESSION}/updates.jsonl"
        ));
        Self::of(temp, "grok", root, path)
    }

    fn of(temp: TempDir, agent: &'static str, root: PathBuf, path: PathBuf) -> Self {
        let db = temp.path().join("index/rosetta.db");
        Self {
            temp,
            db,
            agent,
            root,
            path,
        }
    }

    fn lock(&self) -> bool {
        set_mode(&self.path, 0o000);
        let locked = std::fs::File::open(&self.path).is_err();
        if !locked {
            eprintln!("skipped: this process reads a file of mode 000 (it runs as root)");
        }
        locked
    }

    fn unlock(&self) {
        set_mode(&self.path, 0o600);
    }

    /// One more prompt at the end of the second conversation.
    fn append(&self, words: &str) {
        let line = json!({
            "type": "user", "sessionId": TOOL_SESSION,
            "uuid": "00000000-0000-4000-8000-000000000777",
            "parentUuid": null, "isSidechain": false, "userType": "external",
            "timestamp": "2026-08-31T20:00:00.000Z",
            "cwd": "/private/tmp/rosetta-farm/tool-use/project",
            "gitBranch": "main", "version": "2.1.241",
            "message": {"role": "user", "content": words},
        });
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&self.path)
            .unwrap();
        writeln!(file, "{line}").unwrap();
    }

    fn command(&self, name: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rosettad"));
        command
            .args([name, "--db", self.db.to_str().unwrap()])
            .args(["--home", self.temp.path().join("home").to_str().unwrap()]);
        let record = self.record();
        if record.exists() {
            command.args(["--enroll", record.to_str().unwrap()]);
        } else {
            command.args(["--agent", self.agent]);
        }
        command
    }

    fn record(&self) -> PathBuf {
        self.temp.path().join("enroll.json")
    }

    /// Have every later start leave a folder out that no conversation is in.
    fn leave_a_folder_out(&self) {
        let record = json!({
            "format": 1, "enabled_kinds": [self.agent], "exclude_cwds": ["/w/elsewhere"],
        });
        std::fs::write(self.record(), record.to_string()).unwrap();
    }

    fn serve(&self) -> Command {
        let mut command = self.command("serve");
        command.args(["--addr", "127.0.0.1:0"]);
        command
    }

    /// A start that catches up and stops: its two outputs.
    fn start(&self) -> (String, String) {
        let output = self.serve().args(["--ticks", "0"]).output().unwrap();
        let (stdout, stderr) = said(&output);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        (stdout, stderr)
    }

    fn interrupt(&self) {
        interrupt(&self.db, self.agent, &self.root);
    }

    fn unseal(&self) {
        unseal(&self.db, self.agent, &self.path);
    }

    fn held(&self, native: &str) -> Option<(String, i64)> {
        held(&self.db, native)
    }

    /// The lines of `stderr` that name the locked file, each with the
    /// system's reason.
    fn named<'s>(&self, stderr: &'s str) -> Vec<&'s str> {
        let path = self.path.display().to_string();
        let named: Vec<_> = stderr.lines().filter(|line| line.contains(&path)).collect();
        for line in &named {
            assert!(line.contains("Permission denied"), "{line}");
        }
        named
    }
}

/// Turn the finished start of the index `db` back into an interrupted one: no
/// projection, and its ledger the named staged generation.
fn interrupt(db: &Path, agent: &str, root: &Path) {
    let ledger = db.with_extension("ledger");
    let staged = db.with_extension("ledger.staged");
    std::fs::remove_file(db.with_extension("db.ingestion.json")).unwrap();
    std::fs::remove_file(db).unwrap();
    std::fs::rename(&ledger, &staged).unwrap();
    let name = |path: &Path| path.file_name().unwrap().to_str().unwrap().to_owned();
    std::fs::write(
        staged.join(".cold-generation.json"),
        serde_json::to_vec(&json!({
            "format": 1,
            "projection": name(db),
            "ledger": name(&ledger),
            "enabled_agents": [agent],
            "runtime_roots": { agent: root },
        }))
        .unwrap(),
    )
    .unwrap();
}

/// Drop every seal of the staged ledger, and all but the first records of
/// `transcript`, as a start left it that was killed while it read them.
fn unseal(db: &Path, agent: &str, transcript: &Path) {
    let staged = db.with_extension("ledger.staged").join(agent);
    let entries = scan_ledger(&staged).unwrap().entries;
    std::fs::remove_dir_all(&staged).unwrap();
    let mut ledger = Ledger::open(&staged).unwrap();
    let mut source = None;
    let mut prefix = Vec::new();
    for entry in entries {
        match entry {
            LedgerEntry::Meta {
                schema_version,
                payload,
            } => ledger.append_meta(schema_version, &payload).unwrap(),
            LedgerEntry::Raw {
                source: of,
                start_offset,
                payload,
                ..
            } if transcript.ends_with(&of.relative_path) && prefix.len() < 3 => {
                prefix.push((start_offset, payload));
                source = Some(of);
            }
            _ => {}
        }
    }
    ledger.append_raw(&source.unwrap(), 1, prefix).unwrap();
    ledger.flush().unwrap();
}

/// A conversation's readiness and its number of rows, `None` when the index
/// holds no such conversation.
fn held(db: &Path, native: &str) -> Option<(String, i64)> {
    rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap()
        .query_row(
            "SELECT stream_state,
                    (SELECT COUNT(*) FROM message WHERE session_id = session.id)
             FROM session WHERE native_session_id = ?1",
            [native],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok()
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn said(output: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn a_fresh_start_publishes_past_an_unreadable_file_and_every_restart_succeeds() {
    let Some(home) = Home::locked() else { return };
    let (stdout, stderr) = home.start();
    assert!(stdout.contains("milestone: canonical-ready"), "{stdout}");
    assert!(
        stdout.contains("tolerated per-file imperfections (vanished=0, unreadable=1,"),
        "{stdout}"
    );
    assert_eq!(home.named(&stderr).len(), 1, "{stderr}");
    let (state, rows) = home.held(BASIC_SESSION).unwrap();
    assert_eq!(state, "indexed");
    assert!(rows > 0);
    assert_eq!(home.held(TOOL_SESSION), None);

    let (_, stderr) = home.start();
    assert!(stderr.contains("unreadable=1"), "{stderr}");
    assert_eq!(home.named(&stderr).len(), 1, "{stderr}");
    assert_eq!(home.held(BASIC_SESSION), Some(("indexed".into(), rows)));

    home.unlock();
    let (_, stderr) = home.start();
    assert!(!stderr.contains("unreadable"), "{stderr}");
    let (state, rows) = home.held(TOOL_SESSION).unwrap();
    assert_eq!(state, "indexed");
    assert!(rows > 0);
}

#[test]
fn an_indexed_session_keeps_its_rows_while_its_file_cannot_be_read() {
    let home = Home::new();
    home.start();
    let before = home.held(TOOL_SESSION).unwrap();
    home.append("written before the lock");
    if !home.lock() {
        return;
    }
    let (_, stderr) = home.start();
    assert_eq!(home.named(&stderr).len(), 1, "{stderr}");
    assert_eq!(home.held(TOOL_SESSION).unwrap().1, before.1);

    home.unlock();
    home.start();
    assert_eq!(
        home.held(TOOL_SESSION),
        Some(("indexed".into(), before.1 + 1))
    );
}

/// A summary beside the transcript tells the conversation, and is no reading
/// of it: it is published `streaming` and empty, not `indexed`, and a resumed
/// start keeps what it had read of the transcript.
#[test]
fn a_session_known_from_its_sidecar_is_not_published_as_read() {
    let home = Home::grok();
    if !home.lock() {
        return;
    }
    for _ in 0..2 {
        let (_, stderr) = home.start();
        assert_eq!(home.named(&stderr).len(), 1, "{stderr}");
        assert_eq!(home.held(GROK_SESSION), Some(("streaming".into(), 0)));
    }
    home.unlock();
    home.start();
    let read = home.held(GROK_SESSION).unwrap();
    assert!(read.0 == "indexed" && read.1 > 0, "{read:?}");

    home.interrupt();
    home.lock();
    let (stdout, _) = home.start();
    assert!(stdout.contains("resuming cold generation"), "{stdout}");
    assert_eq!(home.held(GROK_SESSION), Some(("streaming".into(), read.1)));
    home.unlock();
    home.start();
    assert_eq!(home.held(GROK_SESSION), Some(read));
}

/// An interrupted first start is finished the same way: the prefix it had
/// staged of a file that can no longer be read is published.
#[test]
fn a_resumed_start_publishes_what_it_had_read_of_an_unreadable_file() {
    let home = Home::new();
    home.start();
    let before = home.held(TOOL_SESSION).unwrap();
    home.interrupt();
    home.append("written before the lock");
    if !home.lock() {
        return;
    }
    let (stdout, stderr) = home.start();
    assert!(stdout.contains("resuming cold generation"), "{stdout}");
    assert!(stdout.contains("unreadable=1,"), "{stdout}");
    assert_eq!(home.named(&stderr).len(), 1, "{stderr}");
    assert_eq!(home.held(TOOL_SESSION).unwrap().1, before.1);

    home.unlock();
    home.start();
    assert_eq!(
        home.held(TOOL_SESSION),
        Some(("indexed".into(), before.1 + 1))
    );
}

/// The same where the file has no seal and a summary beside it still brings it
/// into the roster: the prefix is closed as it stands, not started over.
#[test]
fn a_resumed_start_keeps_the_unsealed_prefix_of_a_file_only_its_sidecar_tells() {
    let home = Home::grok();
    home.start();
    let read = home.held(GROK_SESSION).unwrap();
    home.interrupt();
    home.unseal();
    if !home.lock() {
        return;
    }
    let (stdout, stderr) = home.start();
    assert!(stdout.contains("resuming cold generation"), "{stdout}");
    assert_eq!(home.named(&stderr).len(), 1, "{stderr}");
    let (state, rows) = home.held(GROK_SESSION).unwrap();
    assert_eq!(state, "streaming");
    assert!(rows > 0 && rows < read.1, "{rows} of {}", read.1);

    home.unlock();
    home.start();
    assert_eq!(home.held(GROK_SESSION), Some(read));
}

/// The same where a folder is left out, so that the conversation waits for
/// the file. What the interrupted start had read of it was admitted then: it
/// is shown, and stays so when the file is deleted before it could be read.
#[test]
fn a_resumed_start_keeps_the_unsealed_prefix_of_a_conversation_that_waits() {
    for deleted in [false, true] {
        let home = Home::new();
        home.leave_a_folder_out();
        home.start();
        let read = home.held(TOOL_SESSION).unwrap();
        home.interrupt();
        home.unseal();
        if !home.lock() {
            return;
        }
        let (stdout, stderr) = home.start();
        assert!(stdout.contains("resuming cold generation"), "{stdout}");
        assert!(stderr.contains("1 sessions wait"), "{stderr}");
        let (state, rows) = home.held(TOOL_SESSION).unwrap();
        assert_eq!(state, "streaming");
        assert!(rows > 0 && rows < read.1, "{rows} of {}", read.1);

        home.unlock();
        if deleted {
            std::fs::remove_file(&home.path).unwrap();
        }
        home.start();
        let expected = if deleted { (state, rows) } else { read };
        assert_eq!(home.held(TOOL_SESSION), Some(expected));
    }
}

/// One Grok conversation of three prompts that ran in `folder`: its
/// transcript.
fn grok_in(root: &Path, folder: &str, id: &str) -> PathBuf {
    let dir = root.join(format!("sessions/{}/{id}", folder.replace('/', "%2F")));
    std::fs::create_dir_all(&dir).unwrap();
    let summary = json!({
        "info": {"id": id, "cwd": folder}, "session_summary": "s", "generated_title": "t",
        "created_at": "2026-08-25T05:09:32.285342Z", "updated_at": "2026-08-25T05:09:33.011362Z",
        "last_active_at": "2026-08-25T05:09:33.011362Z", "num_messages": 1,
        "num_chat_messages": 1, "current_model_id": "mock-model", "next_trace_turn": 1,
        "chat_format_version": 1, "request_id": "r", "grok_home": "/h",
        "agent_name": "grok-build-plan", "sandbox_profile": "off"});
    std::fs::write(dir.join("summary.json"), format!("{summary}\n")).unwrap();
    let prompts: String = (0..3)
        .map(|n| {
            let update = json!({
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": format!("prompt {n}")},
                "_meta": {"modelId": "mock-model", "promptIndex": n}});
            let event =
                json!({"eventId": format!("{id}-{n}"), "agentTimestampMs": 1787634572899_u64});
            let line = json!({
                "timestamp": 1787634572, "method": "session/update",
                "params": {"sessionId": id, "update": update, "_meta": event}});
            format!("{line}\n")
        })
        .collect();
    let transcript = dir.join("updates.jsonl");
    std::fs::write(&transcript, prompts).unwrap();
    transcript
}

/// A store that leaves a conversation out leaves out what it started. The
/// record that says who started what may be shut when a start is resumed: the
/// interrupted one had read it, so what it had read of the child is not
/// published any more than where the record can be read. Nor is it where the
/// child's own record says so, and nothing is left of the parent.
#[test]
fn a_resumed_start_leaves_out_the_child_of_a_conversation_that_is_left_out() {
    for (shut, gone) in [(false, false), (true, false), (false, true), (true, true)] {
        let home = StoresHome::new();
        let root = home.home.join(".grok");
        grok_in(&root, "/w/client", "parent");
        let child = grok_in(&root, "/w/app", "child");
        let parent = root.join("sessions/%2Fw%2Fclient/parent");
        let (record, says) = if gone {
            let record = child.with_file_name("summary.json");
            let mut own: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
            own["parent_session_id"] = json!("parent");
            (record, own)
        } else {
            let started = json!({
                "child_session_id": "child", "parent_session_id": "parent", "subagent_type": "x",
                "description": "d", "child_cwd": "/w/app", "started_at": "2026-12-20T10:00:00Z",
                "status": "completed"});
            (parent.join("subagents/child/meta.json"), started)
        };
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(&record, format!("{says}\n")).unwrap();
        home.write_record(json!([{"name": "alpha", "sources": [{"kind": "grok"}]}]));
        let start = || {
            let output = home.serve_once(&[]);
            let (stdout, stderr) = said(&output);
            assert!(output.status.success(), "{stdout}\n{stderr}");
            stdout
        };
        start();
        let db = home.store("alpha").join("store.db");
        assert_eq!(held(&db, "child"), Some(("indexed".into(), 3)));

        interrupt(&db, "grok", &root);
        unseal(&db, "grok", &child);
        let exclude = json!({"projects": ["/w/client"]});
        let source = json!({"kind": "grok", "exclude": exclude});
        home.write_record(json!([{"name": "alpha", "sources": [source]}]));
        if gone {
            std::fs::remove_dir_all(&parent).unwrap();
        }
        if shut {
            set_mode(&record, 0o000);
            if std::fs::File::open(&record).is_ok() {
                eprintln!("skipped: this process reads a file of mode 000 (it runs as root)");
                return;
            }
        }
        let stdout = start();
        assert!(stdout.contains("resuming cold generation"), "{stdout}");
        let expected = Some(("pending".into(), 0));
        assert_eq!(held(&db, "child"), expected, "shut={shut} gone={gone}");
    }
}

/// Where a folder is left out, a conversation whose folder only an unreadable
/// file tells is not captured, and each kind of start says that it waits: the
/// first one, the one that finishes it, and a second one.
#[test]
fn every_start_says_how_many_conversations_wait() {
    let mut home = Home::grok();
    home.path.set_file_name("summary.json");
    home.leave_a_folder_out();
    if !home.lock() {
        return;
    }
    for start in ["first", "resumed", "second"] {
        if start == "resumed" {
            home.interrupt();
        }
        let (stdout, stderr) = home.start();
        assert_eq!(
            stdout.contains("resuming cold generation"),
            start == "resumed",
            "{stdout}"
        );
        assert_eq!(home.named(&stderr).len(), 1, "{start}: {stderr}");
        let waits = stderr.matches("grok: 1 sessions wait").count();
        assert_eq!(waits, 1, "{start}: {stderr}");
        assert_eq!(home.held(GROK_SESSION), None, "{start}");
    }
    home.unlock();
    let (_, stderr) = home.start();
    assert!(!stderr.contains("wait"), "{stderr}");
    let read = home.held(GROK_SESSION).unwrap();
    assert!(read.0 == "indexed" && read.1 > 0, "{read:?}");
}

/// A running daemon, its stderr read line by line, stopped with the test.
struct Daemon {
    child: Child,
    stderr: mpsc::Receiver<String>,
}

impl Daemon {
    fn wait_for(&mut self, what: &str, mut seen: impl FnMut(&mut Self) -> bool) {
        let started = Instant::now();
        while !seen(self) {
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("the daemon exited ({status}) before {what}");
            }
            assert!(started.elapsed() < CEILING, "no sign of {what}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_running_daemon_outlives_a_file_it_cannot_read_and_takes_it_in_later() {
    let home = Home::new();
    // Away while the first start runs, so that it appears to a live daemon.
    let path = home.path.clone();
    let away = home.temp.path().join("away.jsonl");
    std::fs::rename(&path, &away).unwrap();
    home.start();
    set_mode(&away, 0o000);
    if std::fs::File::open(&away).is_ok() {
        eprintln!("skipped: this process reads a file of mode 000 (it runs as root)");
        return;
    }

    let mut child = home
        .serve()
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let (sender, stderr) = mpsc::channel();
    std::thread::spawn(move || {
        for line in lines.map_while(Result::ok) {
            let _ = sender.send(line);
        }
    });
    let mut daemon = Daemon { child, stderr };
    // The watcher may not be armed yet; the poll finds the file if so.
    std::fs::rename(&away, &path).unwrap();
    let named = path.display().to_string();
    daemon.wait_for("the file's name", |daemon| {
        daemon
            .stderr
            .try_iter()
            .any(|line| line.contains(&named) && line.contains("Permission denied"))
    });
    assert!(home.held(TOOL_SESSION).is_none());

    set_mode(&path, 0o600);
    daemon.wait_for("the conversation", |_| {
        home.held(TOOL_SESSION)
            .is_some_and(|(state, rows)| state == "indexed" && rows > 0)
    });
}

/// The strict gate stands: everything else was read, and the ingest still
/// ends in a failure that says how many files were not.
#[test]
fn a_finite_ingest_refuses_an_unreadable_file_after_reading_the_rest() {
    let Some(home) = Home::locked() else { return };
    let output = home.command("ingest").arg("--json").output().unwrap();
    let (stdout, stderr) = said(&output);
    assert!(!output.status.success(), "{stdout}\n{stderr}");
    assert!(
        stderr.contains("claude-code could not read 1 files"),
        "{stderr}"
    );
    assert_eq!(home.named(&stderr).len(), 1, "{stderr}");
    let read = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|event| event["event"] == "stream-prepared" || event["event"] == "stream")
        .expect("the stream phase ran");
    assert!(read["records"].as_u64().unwrap() > 0, "{read}");
    let meta = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|event| event["event"] == "meta")
        .unwrap();
    assert_eq!(meta["filesUnreadable"], 1, "{meta}");
}
