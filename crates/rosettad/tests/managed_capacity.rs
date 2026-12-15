//! Managed startup must negotiate before opening an engine. This uses
//! production stdio, real store writers and isolated fixture roots.
mod support;

use serde_json::json;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use support::stores::Home;

struct Fixture {
    child: Child,
    lines: mpsc::Receiver<String>,
    home: Home,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Fixture {
    fn start() -> Self {
        let home = Home::new();
        let other = home.root("other", &["tool-use"]);
        home.write_record(json!([
            {"name":"profile-work","sources":[{"kind":"claude-code"}]},
            {"name":"sparks","sources":[{"kind":"claude-code","root":other}]}
        ]));
        let scratch = home.path().join("work/history");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::create_dir_all(home.db.parent().unwrap()).unwrap();
        let mut child = home
            .serve(&[
                "--json",
                "--capacity-stdio-v1",
                "--scratch-root",
                scratch.to_str().unwrap(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let fixture = Self { child, lines, home };
        assert!(fixture.next().starts_with("clock: wall_ms="));
        let event: serde_json::Value = serde_json::from_str(&fixture.next()).unwrap();
        assert_eq!(event["event"], "clock");
        assert_eq!(fixture.next(), "@vf-capacity/1 1 67108864");
        assert!(!fixture.home.stores_root().exists());
        fixture
    }
    fn next(&self) -> String {
        self.lines.recv_timeout(Duration::from_secs(30)).unwrap()
    }
    fn respond(&mut self, id: u64) {
        writeln!(self.child.stdin.as_mut().unwrap(), "allow {id}").unwrap();
    }
    fn wait_failure(&mut self) {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(!status.success());
                return;
            }
            assert!(Instant::now() < until, "daemon survived lost supervisor");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[test]
fn stale_handshake_never_opens_a_database_or_publishes_readiness() {
    let mut f = Fixture::start();
    f.respond(999);
    f.wait_failure();
    assert!(!f.home.stores_root().exists());
    assert!(!f.home.db.exists());
}

#[test]
fn supervised_ingestion_requests_capacity_and_stops_on_parent_loss() {
    let mut f = Fixture::start();
    f.respond(1);
    let mut seq = 1;
    let mut ready = false;
    let mut growth = false;
    let until = Instant::now() + Duration::from_secs(80);
    loop {
        assert!(Instant::now() < until, "did not reach publication");
        let line = f.next();
        if let Some(fields) = line.strip_prefix("@vf-capacity/1 ") {
            let request = fields
                .split_whitespace()
                .map(|word| word.parse::<u64>().unwrap())
                .collect::<Vec<_>>();
            seq += 1;
            assert_eq!(request[0], seq);
            growth |= request[1] > 0;
            f.respond(seq);
            if ready
                && growth
                && ["profile-work", "sparks"]
                    .iter()
                    .all(|name| f.home.store(name).join("store.db").exists())
            {
                break;
            }
        } else if let Ok(event) = serde_json::from_str::<serde_json::Value>(&line)
            && event["event"] == "ready"
        {
            assert_eq!(event["vault_capacity"], 1);
            ready = true;
        }
    }
    drop(f.child.stdin.take());
    f.wait_failure();
}
