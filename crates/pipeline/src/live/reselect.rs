//! A runner's selection changed while it runs: the record named other
//! sessions for its source, and the daemon reloaded it without a restart.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rosetta_core::rows::SessionRow;
use rosetta_store::{Store, queries};

use super::LiveRunner;
use crate::instrument::Instrument;
use crate::{EffectiveSelection, PipelineError, Selections};

/// What [`LiveRunner::reselect`] found. Each list is about root sessions
/// alone: a child goes where its root goes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reselect {
    /// Root sessions of this runtime the store lists after the reselect and
    /// did not list before, as (native id, session id), sorted. Their sources
    /// were read by the reselect itself.
    pub admitted: Vec<(String, String)>,
    /// Session ids of the root sessions of this runtime the store holds that
    /// the new selection does not select (on each one's native id and
    /// recorded working folder), sorted. They are candidates only: nothing of
    /// them is removed, retired or hidden here.
    pub unselected: Vec<String>,
    /// Native ids the source takes in by id, less those it leaves out, for
    /// which the store holds no session of this runtime after the reselect,
    /// sorted.
    pub absent: Vec<String>,
}

impl LiveRunner<'_> {
    /// Replace this runner's selection with `sel` and take the change in at
    /// once: one admission under the new selection (which opens only what it
    /// picks, as an inventory does), then a read of every source it rostered
    /// that is new or changed. A session the new selection takes in is listed
    /// and read before this returns; one it no longer selects stops being
    /// read, and is reported, never removed: the caller decides what leaves
    /// the store.
    ///
    /// The runner's options hold its selection by runtime id; the map is
    /// copied before its one entry is replaced, so another runner sharing it
    /// is not changed. A stop is honoured before the admission and between
    /// the reads that follow it.
    pub fn reselect(
        &mut self,
        sel: EffectiveSelection,
        store: &mut Store,
        instrument: &Instrument,
    ) -> Result<Reselect, PipelineError> {
        self.opts.check_cancelled()?;
        let mut selections: Selections =
            self.opts.selections.as_deref().cloned().unwrap_or_default();
        let sel = Arc::new(sel);
        selections.insert(self.runtime.id.clone(), Arc::clone(&sel));
        self.opts.selections = Some(Arc::new(selections));

        let before = roots(self.held(store)?);
        // One admission, counted as one, and a read of what it brings. It is
        // no tick and no poll, so the counters a host reads keep their
        // meaning.
        self.settle(store, Default::default(), true, false, instrument)?;
        self.opts.check_cancelled()?;
        let held = self.held(store)?;
        let held_natives: BTreeSet<&str> = held
            .iter()
            .map(|row| row.native_session_id.as_str())
            .collect();
        let absent = sel
            .own
            .include
            .iter()
            .flat_map(|include| include.sessions.difference(&sel.own.exclude.sessions))
            .filter(|native| !held_natives.contains(native.as_str()))
            .cloned()
            .collect();
        let after = roots(held);

        let mut admitted: Vec<(String, String)> = after
            .values()
            .filter(|row| !before.contains_key(&row.id))
            .map(|row| (row.native_session_id.clone(), row.id.clone()))
            .collect();
        admitted.sort();
        // `after` is keyed by session id, so these come out in that order.
        let unselected = after
            .values()
            .filter(|row| !sel.selects(&row.native_session_id, row.cwd.as_deref()))
            .map(|row| row.id.clone())
            .collect();
        Ok(Reselect {
            admitted,
            unselected,
            absent,
        })
    }

    /// Every session of this runtime the store holds.
    fn held(&self, store: &Store) -> Result<Vec<SessionRow>, PipelineError> {
        let mut held = queries::all_sessions(store.conn())?;
        held.retain(|row| row.runtime_id == self.runtime.id);
        Ok(held)
    }
}

/// The root sessions among `held`, by session id.
fn roots(held: Vec<SessionRow>) -> BTreeMap<String, SessionRow> {
    held.into_iter()
        .filter(|row| row.id == row.root_session_id)
        .map(|row| (row.id.clone(), row))
        .collect()
}
