//! The consent gate and the boost ledger — the two places the transport
//! hands the reader's intent back to the synchronous ingest thread.
//!
//! Consent (discover.rs's contract, finally honored end to end): discovery
//! fills a board of census rows, the app shows it, and the USER decides
//! which runtimes enroll. The gate is one-shot per serve run: the writer
//! thread arms it and blocks; the first successful grant releases it.
//!
//! Boost (attention-directed ingestion): the reader opened a session still
//! in the backfill queue, so its file jumps to the front. Advisory by
//! design — an id the queue never meets simply expires with the run.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use rosetta_protocol::DiscoveryRow;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantError {
    /// The gate is not armed: consent was already granted (or this daemon
    /// never asked). Mid-life enrollment is a restart away, not a race.
    NotOpen,
    /// Empty request, an unknown kind, or a kind that is not installed.
    NotGrantable,
}

pub struct ConsentGate {
    board: Mutex<Board>,
    sender: Mutex<Option<Sender<Vec<String>>>>,
}

/// The census as published: its rows, and beside each row the canonical ids
/// of the conversations its walk named. The ids are never served: the route
/// counts how many of them the daemon holds when it answers.
#[derive(Default)]
struct Board {
    rows: Vec<DiscoveryRow>,
    named: Vec<Option<Arc<[String]>>>,
}

impl Default for ConsentGate {
    fn default() -> Self {
        Self::new()
    }
}

impl ConsentGate {
    pub fn new() -> Self {
        Self {
            board: Mutex::default(),
            sender: Mutex::new(None),
        }
    }

    /// Publish the census. Replaces the whole board.
    pub fn publish(&self, rows: Vec<DiscoveryRow>) {
        self.publish_named(rows.into_iter().map(|row| (row, None)).collect());
    }

    /// Publish the census with, beside each row, the canonical session ids of
    /// the conversations its walk named (`None` where the names cannot say).
    /// Replaces the whole board.
    pub fn publish_named(&self, census: Vec<(DiscoveryRow, Option<Vec<String>>)>) {
        let (rows, named) = census
            .into_iter()
            .map(|(row, ids)| (row, ids.map(Arc::from)))
            .unzip();
        *self.board.lock().expect("consent board poisoned") = Board { rows, named };
    }

    pub fn rows(&self) -> Vec<DiscoveryRow> {
        self.board
            .lock()
            .expect("consent board poisoned")
            .rows
            .clone()
    }

    /// The rows as the route answers them: `held` is `count` of each row's
    /// named conversations, asked now, and null for a row that names none.
    pub fn rows_held(&self, count: impl Fn(&[String]) -> u64) -> Vec<DiscoveryRow> {
        let (mut rows, named) = {
            let board = self.board.lock().expect("consent board poisoned");
            (board.rows.clone(), board.named.clone())
        };
        for (row, ids) in rows.iter_mut().zip(named) {
            row.held = ids.map(|ids| count(&ids));
        }
        rows
    }

    /// Arm the gate: the writer thread holds the receiver and blocks on it.
    pub fn arm(&self) -> Receiver<Vec<String>> {
        let (tx, rx) = channel();
        *self.sender.lock().expect("consent sender poisoned") = Some(tx);
        rx
    }

    /// Grant consent for `kinds`. Validates against the board (installed
    /// only), marks the rows enabled, and releases the armed writer exactly
    /// once. Duplicate kinds collapse; order is preserved.
    pub fn grant(&self, kinds: &[String]) -> Result<Vec<String>, GrantError> {
        let mut board = self.board.lock().expect("consent board poisoned");
        let mut granted: Vec<String> = Vec::new();
        for kind in kinds {
            let row = board
                .rows
                .iter()
                .find(|row| &row.kind == kind && row.installed)
                .ok_or(GrantError::NotGrantable)?;
            if !granted.contains(&row.kind) {
                granted.push(row.kind.clone());
            }
        }
        if granted.is_empty() {
            return Err(GrantError::NotGrantable);
        }
        let sender = self
            .sender
            .lock()
            .expect("consent sender poisoned")
            .take()
            .ok_or(GrantError::NotOpen)?;
        for row in board.rows.iter_mut() {
            if granted.contains(&row.kind) {
                row.enabled = true;
            }
        }
        // A hung-up receiver means the writer already moved on (shutdown);
        // the grant still stands on the board.
        let _ = sender.send(granted.clone());
        Ok(granted)
    }
}

/// Session ids the reader has opened while their files were still queued,
/// oldest request first. The serve loop drains between files. A serve mode
/// with no drainer never attaches one, and the drainer closes it when its
/// loop ends, so `queued: true` names a queue whose drainer is still
/// running. A request that lands during its final pass expires with it
/// (boosts are advisory).
#[derive(Default)]
pub struct BoostLedger {
    queue: Mutex<BoostQueue>,
}

#[derive(Default)]
struct BoostQueue {
    ids: Vec<String>,
    closed: bool,
}

impl BoostLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue one session; false once the drainer has closed the ledger.
    pub fn push(&self, session_id: &str) -> bool {
        let mut queue = self.queue.lock().expect("boost queue poisoned");
        if queue.closed {
            return false;
        }
        if !queue.ids.iter().any(|queued| queued == session_id) {
            queue.ids.push(session_id.to_owned());
        }
        true
    }

    pub fn drain(&self) -> Vec<String> {
        std::mem::take(&mut self.queue.lock().expect("boost queue poisoned").ids)
    }

    /// The drainer is done: drop what is left and refuse every later push.
    pub fn close(&self) {
        let mut queue = self.queue.lock().expect("boost queue poisoned");
        queue.closed = true;
        queue.ids.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: &str, installed: bool) -> DiscoveryRow {
        DiscoveryRow {
            kind: kind.into(),
            data_root: format!("~/.{kind}"),
            installed,
            files: 10,
            sessions: Some(3),
            conversations: Some(2),
            held: None,
            bytes: 1_000,
            newest_modified_ms: 5,
            enabled: false,
        }
    }

    #[test]
    fn grant_validates_releases_once_and_marks_the_board() {
        let gate = ConsentGate::new();
        gate.publish(vec![row("claude-code", true), row("codex", false)]);
        let rx = gate.arm();

        // Not installed and unknown kinds are not grantable.
        assert_eq!(gate.grant(&["codex".into()]), Err(GrantError::NotGrantable));
        assert_eq!(gate.grant(&[]), Err(GrantError::NotGrantable));

        let granted = gate
            .grant(&["claude-code".into(), "claude-code".into()])
            .expect("grantable");
        assert_eq!(granted, vec!["claude-code".to_string()]);
        assert_eq!(
            rx.recv().expect("released"),
            vec!["claude-code".to_string()]
        );
        assert!(gate.rows()[0].enabled);

        // One-shot: the gate is spent.
        assert_eq!(
            gate.grant(&["claude-code".into()]),
            Err(GrantError::NotOpen)
        );
    }

    #[test]
    fn boost_dedupes_and_drains_in_arrival_order() {
        let ledger = BoostLedger::new();
        ledger.push("s2");
        ledger.push("s1");
        ledger.push("s2");
        assert_eq!(ledger.drain(), vec!["s2".to_string(), "s1".to_string()]);
        assert!(ledger.drain().is_empty());
    }

    #[test]
    fn a_closed_boost_ledger_refuses_and_holds_nothing() {
        let ledger = BoostLedger::new();
        assert!(ledger.push("s1"));
        ledger.close();
        assert!(
            ledger.drain().is_empty(),
            "close drops what no one will read"
        );
        assert!(!ledger.push("s2"));
        assert!(ledger.drain().is_empty());
    }
}
