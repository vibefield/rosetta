//! One fresh build at a time across a daemon's stores.
//!
//! A fresh build (the RAM build of a projection that does not exist yet, or
//! the disk cold engine of one a build left behind) reads every file of its
//! sources and holds a whole projection's worth of work; two at once would
//! share the disk, the memory and the capture workers and finish no sooner.
//! A store waits its turn with its transport up, serving what it holds, and
//! takes the turn before it reads any agent file. A store that starts warm
//! never takes a turn. A daemon of one store has no turns to take.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

/// The daemon's one turn.
#[derive(Default)]
pub(crate) struct Turns {
    busy: Mutex<bool>,
    freed: Condvar,
}

/// How often a waiting store looks at its stop flag.
const STOP_POLL: Duration = Duration::from_millis(100);

impl Turns {
    /// Wait for the turn, or for `stop`. `None` when the stop came first.
    pub(crate) fn take(self: &Arc<Self>, stop: &AtomicBool) -> Option<Taken> {
        let mut busy = self.busy.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if stop.load(Ordering::SeqCst) {
                return None;
            }
            if !*busy {
                *busy = true;
                return Some(Taken {
                    turns: self.clone(),
                });
            }
            busy = self
                .freed
                .wait_timeout(busy, STOP_POLL)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// A taken turn; dropping it gives the turn to the next store waiting.
pub(crate) struct Taken {
    turns: Arc<Turns>,
}

impl Drop for Taken {
    fn drop(&mut self) {
        *self
            .turns
            .busy
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = false;
        self.turns.freed.notify_all();
    }
}

/// An engine's hold on the turn: taken before its build reads, given back
/// once its build is published (or when the engine returns).
#[derive(Default)]
pub(crate) struct Turn {
    held: Mutex<Option<Taken>>,
}

impl Turn {
    pub(crate) fn hold(&self, taken: Taken) {
        *self.held.lock().unwrap_or_else(PoisonError::into_inner) = Some(taken);
    }

    /// Give the turn back. Idempotent; a turn never taken gives nothing.
    pub(crate) fn release(&self) {
        drop(
            self.held
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_build_waits_until_the_first_gives_its_turn_back() {
        let turns = Arc::new(Turns::default());
        let stop = AtomicBool::new(false);
        let first = Turn::default();
        first.hold(turns.take(&stop).expect("the turn is free"));
        let (taken_tx, taken_rx) = std::sync::mpsc::channel();
        let waiting = {
            let turns = turns.clone();
            std::thread::spawn(move || {
                let stop = AtomicBool::new(false);
                let taken = turns.take(&stop);
                taken_tx.send(()).unwrap();
                taken.is_some()
            })
        };
        assert!(
            taken_rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "the second build must wait while the first holds the turn"
        );
        first.release();
        first.release();
        taken_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the turn passes on once released");
        assert!(waiting.join().unwrap());
    }

    #[test]
    fn a_stop_ends_the_wait_without_the_turn() {
        let turns = Arc::new(Turns::default());
        let held = turns.take(&AtomicBool::new(false)).unwrap();
        let stop = AtomicBool::new(true);
        assert!(turns.take(&stop).is_none());
        drop(held);
        assert!(turns.take(&AtomicBool::new(false)).is_some());
    }
}
