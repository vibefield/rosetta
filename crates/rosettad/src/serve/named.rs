//! The store a writer thread serves, and the hub's calls made in its name.
//!
//! One daemon may serve several stores, each from an engine on a writer
//! thread of its own, all into one [`Hub`] that keeps one partition per store.
//! Every hub call an engine makes names its store: the engine marks its
//! thread with the store's name when it starts ([`serve_as`]), and the calls
//! below read it. A thread no engine marked serves the home store, so a
//! daemon of one store, and every test that drives a serve step directly,
//! calls the hub exactly as before.
//!
//! The name travels with the thread, not through every serve step's
//! arguments: the cold build's writer, the live loop and the warm passes all
//! run on the engine's own thread, and the hub is never written from any
//! other (the writer thread is the only one that drains effects).

use std::cell::RefCell;
use std::sync::Arc;

use rosetta_pipeline::{IngestOptions, SelectionFor};
use rosetta_server::Hub;
use rusqlite::Connection;

pub(crate) use rosetta_server::HOME_STORE;

thread_local! {
    static SERVING: RefCell<Option<Arc<str>>> = const { RefCell::new(None) };
}

/// Marks the current thread as serving `name` until it drops; the thread's
/// earlier mark comes back then.
pub(crate) struct Serving {
    previous: Option<Arc<str>>,
}

/// Mark this thread as the writer of store `name`.
pub(crate) fn serve_as(name: &str) -> Serving {
    let previous = SERVING.with(|serving| serving.replace(Some(Arc::from(name))));
    Serving { previous }
}

impl Drop for Serving {
    fn drop(&mut self) {
        let previous = self.previous.take();
        SERVING.with(|serving| *serving.borrow_mut() = previous);
    }
}

/// The store this thread serves: [`HOME_STORE`] unless an engine marked it.
pub(crate) fn serving() -> Arc<str> {
    SERVING.with(|serving| {
        serving
            .borrow()
            .clone()
            .unwrap_or_else(|| Arc::from(HOME_STORE))
    })
}

/// The tail every `milestone:` line of this thread ends with: nothing for the
/// home store (a daemon of one store prints today's lines), ` store=<name>`
/// for a named one.
pub(crate) fn milestone_tail() -> String {
    let name = serving();
    if &*name == HOME_STORE {
        String::new()
    } else {
        format!(" store={name}")
    }
}

thread_local! {
    static LATE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Marks the current thread's store as one that joins a daemon already
/// serving (a store rebuilt while the others served) until it drops: its
/// engine warms nothing itself, and the daemon puts the store in its set
/// first and then rewarms its partition, so a session is never owned by a
/// store the routes cannot find.
pub(crate) struct Late {
    previous: bool,
}

/// Mark this thread's store as joining late.
pub(crate) fn join_late() -> Late {
    Late {
        previous: LATE.with(|late| late.replace(true)),
    }
}

impl Drop for Late {
    fn drop(&mut self) {
        let previous = self.previous;
        LATE.with(|late| late.set(previous));
    }
}

/// Load this store's partition from its projection, publishing nothing: only
/// for a store warmed before the transport binds. A store that joins late is
/// warmed by the daemon instead ([`join_late`]), and this loads nothing.
pub(crate) fn warm(hub: &Hub, conn: &Connection) -> Result<usize, rosetta_store::StoreError> {
    if LATE.with(std::cell::Cell::get) {
        return Ok(0);
    }
    hub.warm_store(&serving(), conn)
}

/// Reload this store's partition and publish what changed.
pub(crate) fn rewarm(hub: &Hub, conn: &Connection) -> Result<usize, rosetta_store::StoreError> {
    hub.rewarm_store(&serving(), conn)
}

/// Hide (or show) this store's pending sessions.
pub(crate) fn set_hide_pending(hub: &Hub, hide: bool) {
    hub.set_hide_pending_store(&serving(), hide);
}

/// Publish this store's sessions that were hidden while pending.
pub(crate) fn reveal_pending(
    hub: &Hub,
    conn: &Connection,
) -> Result<usize, rosetta_store::StoreError> {
    hub.reveal_pending_store(&serving(), conn)
}

/// Raise the resync barrier of every session in `sessions` that no other
/// store owns: a session another store owns is read from that store, so this
/// store's commit says nothing to its readers. With one store no session has
/// another owner, and every one is raised as before.
pub(crate) fn invalidate<'a>(
    hub: &Hub,
    sessions: impl IntoIterator<Item = &'a str>,
    now: i64,
) -> u64 {
    let name = serving();
    let own: Vec<&str> = sessions
        .into_iter()
        .filter(|session| {
            hub.owner(session)
                .is_none_or(|owner| owner.as_str() == &*name)
        })
        .collect();
    hub.invalidate_sessions(own, now)
}

/// Whether a runtime row a pass writes keeps `enabled = true`: a runtime
/// whose own source takes in only chosen sessions or projects is never
/// enabled, so the flag never reads as consent to the whole root on a later
/// start. Without a record of stores every runtime a pass writes is enabled,
/// as it always was.
pub(crate) fn persists_enabled(opts: &IngestOptions, runtime_id: &str) -> bool {
    match &opts.selections {
        None => true,
        Some(selections) => selections
            .get(runtime_id)
            .is_some_and(|selection| selection.own.include.is_none()),
    }
}

/// `target`'s identity row as a pass persists it: [`persists_enabled`].
pub(crate) fn persisted_runtime(
    target: &crate::enroll::RuntimeTarget,
    opts: &IngestOptions,
) -> rosetta_core::rows::RuntimeRow {
    let mut runtime = target.runtime.clone();
    runtime.enabled = persists_enabled(opts, target.id());
    runtime
}

/// Whether the pass for `runtime_id` reads nothing because no source of the
/// record names that runtime this start.
pub(crate) fn unselected(opts: &IngestOptions, runtime_id: &str) -> bool {
    matches!(opts.selection(runtime_id), SelectionFor::Nothing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_serves_the_home_store_until_an_engine_marks_it() {
        assert_eq!(&*serving(), HOME_STORE);
        assert_eq!(milestone_tail(), "");
        {
            let _alpha = serve_as("alpha");
            assert_eq!(&*serving(), "alpha");
            assert_eq!(milestone_tail(), " store=alpha");
            {
                let _beta = serve_as("beta");
                assert_eq!(&*serving(), "beta");
            }
            assert_eq!(&*serving(), "alpha");
        }
        assert_eq!(&*serving(), HOME_STORE);
        let other = std::thread::spawn(|| serving().to_string()).join().unwrap();
        assert_eq!(other, HOME_STORE);
    }

    #[test]
    fn a_runtime_is_persisted_enabled_only_where_its_source_reads_the_whole_root() {
        use rosetta_pipeline::{EffectiveSelection, FilterSet, Selections, SourceFilters};
        let whole = EffectiveSelection {
            own: SourceFilters::default(),
            shadowed_by: vec![],
            root_read_whole: true,
        };
        let chosen = EffectiveSelection {
            own: SourceFilters {
                include: Some(FilterSet::default()),
                exclude: FilterSet::default(),
            },
            shadowed_by: vec![],
            root_read_whole: true,
        };
        let selections: Selections = [
            ("whole".to_string(), Arc::new(whole)),
            ("chosen".to_string(), Arc::new(chosen)),
        ]
        .into_iter()
        .collect();
        let format1 = IngestOptions::default();
        assert!(persists_enabled(&format1, "any"));
        assert!(!unselected(&format1, "any"));
        let format2 = IngestOptions {
            selections: Some(Arc::new(selections)),
            ..IngestOptions::default()
        };
        assert!(persists_enabled(&format2, "whole"));
        assert!(!persists_enabled(&format2, "chosen"));
        assert!(!persists_enabled(&format2, "unnamed"));
        assert!(unselected(&format2, "unnamed"));
        assert!(!unselected(&format2, "chosen"));
    }
}
