//! What a live runner does with a shared database its first pick could not
//! ask: one busy past the bound when the pick asked it, and one the agent
//! made only afterwards. Nothing of it is read in that pass; a later change
//! of it asks the databases again, and the chosen session is read then.

use std::time::Duration;

use rosetta_capture::{ScriptedEvents, SourceEvent};

use super::*;
use crate::live::{LiveOptions, LiveRunner};

/// How the shared database stands when the runner starts.
#[derive(Clone, Copy, Debug)]
enum AtStart {
    /// It answers.
    Free,
    /// A writer holds it past the pick's bound, and commits after the start.
    Busy,
    /// It is not there yet: the agent makes it after the start.
    Late,
}

/// The messages the store holds of `native`.
fn messages(store: &Store, runtime: &RuntimeRow, native: &str) -> Vec<String> {
    store
        .conn()
        .prepare("SELECT content FROM message WHERE session_id = ?1 ORDER BY ordinal")
        .unwrap()
        .query_map([ids::session_id(&runtime.id, native)], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Whether the store holds the chosen session `a` once the runner started;
/// its messages after four ticks that carry two hints on the shared
/// database; and the hints the runner ignored.
fn lived(at_start: AtStart) -> (bool, Vec<String>, u64) {
    let world = World::new();
    let runtime = runtime();
    let selection = EffectiveSelection {
        own: SourceFilters {
            include: Some(FilterSet {
                projects: CwdExclusions::default(),
                sessions: strings(&["a"]),
            }),
            exclude: FilterSet::default(),
        },
        shadowed_by: Vec::new(),
        root_read_whole: false,
    };
    let opts = IngestOptions {
        selections: Some(Arc::new(
            [(runtime.id.clone(), Arc::new(selection))]
                .into_iter()
                .collect::<Selections>(),
        )),
        ..IngestOptions::default()
    };
    let instrument = Instrument::new();
    let mut store = Store::open_in_memory().unwrap();
    let holder = match at_start {
        AtStart::Free | AtStart::Busy => Some(world.shared(&[("a", "/w/a"), ("b", "/w/b")])),
        AtStart::Late => None,
    };
    if let (AtStart::Busy, Some(holder)) = (at_start, &holder) {
        holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
    }
    let hint = || Some(SourceEvent::Changed("agent.db".into()));
    let events = ScriptedEvents::new([hint(), None, hint(), None]);

    PICK_BOUNDS.with(|bounds| bounds.set(Some(SHORT)));
    let mut runner = LiveRunner::start(
        &STORED,
        runtime.clone(),
        world.root.clone(),
        Box::new(events),
        &mut store,
        opts,
        LiveOptions {
            tick: Duration::ZERO,
            poll_interval: Duration::ZERO,
            max_coalesced: 16,
        },
        &instrument,
    )
    .unwrap();
    let started = queries::session(store.conn(), &ids::session_id(&runtime.id, "a"))
        .unwrap()
        .is_some();

    // The agent writes one more message of `a`: the writer that held the
    // database commits it, or the agent makes its database only now.
    let second = "INSERT INTO messages (session, body) VALUES ('a', 'second')";
    match &holder {
        Some(holder) => {
            holder.execute(second, []).unwrap();
            if matches!(at_start, AtStart::Busy) {
                holder.execute_batch("COMMIT").unwrap();
            }
        }
        None => {
            world
                .shared(&[("a", "/w/a"), ("b", "/w/b")])
                .execute(second, [])
                .unwrap();
        }
    }
    for _ in 0..4 {
        runner.tick(&mut store, &instrument).unwrap();
    }
    PICK_BOUNDS.with(|bounds| bounds.set(None));
    let ignored = runner.into_report().hints_ignored;
    (started, messages(&store, &runtime, "a"), ignored)
}

#[test]
fn a_shared_database_busy_when_the_first_pick_asked_it_is_asked_again_when_it_changes() {
    // The control: a database that answered opens the chosen session at the
    // start, and its next write is read live.
    let (started, after, ignored) = lived(AtStart::Free);
    assert!(started);
    assert_eq!(after, ["first", "second"]);
    assert_eq!(ignored, 0);

    let (started, after, ignored) = lived(AtStart::Busy);
    // Nothing of it was read in the pass whose pick it did not answer.
    assert!(!started);
    // Its path is still one the names admit: a change of it asks the
    // databases again, and what it opens then is read.
    assert_eq!(after, ["first", "second"]);
    assert_eq!(ignored, 0);
}

#[test]
fn a_shared_database_made_after_the_first_pick_is_asked_once_it_is_there() {
    let (started, after, ignored) = lived(AtStart::Late);
    assert!(!started);
    assert_eq!(after, ["first", "second"]);
    assert_eq!(ignored, 0);
}
