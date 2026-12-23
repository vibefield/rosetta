//! What a live runner does with a database its first pick could not ask:
//! one busy past the bound when the pick asked it, and one the agent made
//! only afterwards, whether a shared database or one of a chosen session's
//! own. Nothing of it is read in that pass; a later change of it asks the
//! databases again, and the chosen session is read then. Only a database
//! the pick would have read once it answered is admitted so.

use std::time::Duration;

use rosetta_capture::{ScriptedEvents, SourceEvent};

use super::*;
use crate::live::{LiveOptions, LiveRunner};

/// How the database under test stands when the runner starts.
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

/// Options under which the runtime takes in the session `a` alone.
fn taking_in_a(runtime: &RuntimeRow) -> IngestOptions {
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
    IngestOptions {
        selections: Some(Arc::new(
            [(runtime.id.clone(), Arc::new(selection))]
                .into_iter()
                .collect::<Selections>(),
        )),
        ..IngestOptions::default()
    }
}

/// A runner that ticks at once and polls on every tick.
fn at_once() -> LiveOptions {
    LiveOptions {
        tick: Duration::ZERO,
        poll_interval: Duration::ZERO,
        max_coalesced: 16,
    }
}

/// Whether the store holds the chosen session `a` once the runner started;
/// its messages after four ticks that carry two hints on the shared
/// database; and the hints the runner ignored.
fn lived(at_start: AtStart) -> (bool, Vec<String>, u64) {
    let world = World::new();
    let runtime = runtime();
    let opts = taking_in_a(&runtime);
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
        at_once(),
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

/// Write one message of `a` into `a`'s own database, as the agent does.
fn own_message(world: &World, id: i64, body: &str) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(world.root.join("own/a.db")).unwrap();
    conn.execute(
        "INSERT INTO messages (id, session, body) VALUES (?1, 'a', ?2)",
        rusqlite::params![id, body],
    )
    .unwrap();
    conn
}

/// The messages the store holds of the chosen session `a` from its own
/// database after four ticks that carry two hints on that database, and the
/// hints the runner ignored. The shared database answers the pick and opens
/// `a`; no hint names it, so only `a`'s own database is read after the
/// start. Its messages are numbered apart from the shared database's.
fn lived_own(at_start: AtStart) -> (Vec<String>, u64) {
    let world = World::new();
    let runtime = runtime();
    let opts = taking_in_a(&runtime);
    let instrument = Instrument::new();
    let mut store = Store::open_in_memory().unwrap();
    drop(world.shared(&[("a", "/w/a")]));
    let holder = match at_start {
        AtStart::Free | AtStart::Busy => {
            world.owned("a");
            let holder = own_message(&world, 100, "own first");
            if matches!(at_start, AtStart::Busy) {
                holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
            }
            Some(holder)
        }
        AtStart::Late => None,
    };
    let hint = || Some(SourceEvent::Changed("own/a.db".into()));
    let events = ScriptedEvents::new([hint(), None, hint(), None]);

    PICK_BOUNDS.with(|bounds| bounds.set(Some(SHORT)));
    let mut runner = LiveRunner::start(
        &STORED,
        runtime.clone(),
        world.root.clone(),
        Box::new(events),
        &mut store,
        opts,
        at_once(),
        &instrument,
    )
    .unwrap();

    // The agent writes one more message of `a`: the writer that held its
    // database commits it, or the agent makes that database only now.
    let second = "INSERT INTO messages (id, session, body) VALUES (101, 'a', 'own second')";
    match &holder {
        Some(holder) => {
            holder.execute(second, []).unwrap();
            if matches!(at_start, AtStart::Busy) {
                holder.execute_batch("COMMIT").unwrap();
            }
        }
        None => {
            world.owned("a");
            own_message(&world, 100, "own first")
                .execute(second, [])
                .unwrap();
        }
    }
    for _ in 0..4 {
        runner.tick(&mut store, &instrument).unwrap();
    }
    PICK_BOUNDS.with(|bounds| bounds.set(None));
    let ignored = runner.into_report().hints_ignored;
    let mut own: Vec<String> = messages(&store, &runtime, "a")
        .into_iter()
        .filter(|body| body.starts_with("own "))
        .collect();
    own.sort();
    (own, ignored)
}

#[test]
fn a_chosen_sessions_own_database_busy_when_the_first_pick_asked_it_is_asked_again_when_it_changes()
{
    // The control: an own database that answered is read at the start, and
    // its next write is read live.
    let (after, ignored) = lived_own(AtStart::Free);
    assert_eq!(after, ["own first", "own second"]);
    assert_eq!(ignored, 0);

    // Busy when the pick asked it, it was not read in that pass. Its path is
    // still one the names admit, as its session is one the pass opens: a
    // change of it asks the databases again, and it is read then.
    let (after, ignored) = lived_own(AtStart::Busy);
    assert_eq!(after, ["own first", "own second"]);
    assert_eq!(ignored, 0);
}

#[test]
fn a_chosen_sessions_own_database_made_after_the_first_pick_is_asked_once_it_is_there() {
    let (after, ignored) = lived_own(AtStart::Late);
    assert_eq!(after, ["own first", "own second"]);
    assert_eq!(ignored, 0);
}

#[test]
fn an_own_database_is_admitted_unanswered_only_for_a_session_the_pick_would_read_it_for() {
    let world = World::new();
    // The shared database opens `a`. It holds `k` under the root `z`, which
    // nobody named, and `l` in a folder the source leaves out.
    let conn = world.shared(&[("a", "/w/a"), ("z", "/w/z"), ("l", "/w/secret")]);
    conn.execute_batch("INSERT INTO sessions VALUES ('k', 'z', 'z', '/w/z', 'k');")
        .unwrap();
    // `a`'s own database is busy when the pick asks it. `k`, `l` and `b`
    // (whom nobody chose) have databases of their own; `x`, named and held
    // by no shared database, has none yet.
    for owner in ["a", "b", "k", "l"] {
        world.owned(owner);
    }
    let holder = rusqlite::Connection::open(world.root.join("own/a.db")).unwrap();
    holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let inventory = listed(&["agent.db", "own/a.db", "own/b.db", "own/k.db", "own/l.db"]);
    let take = TakeIn {
        sessions: strings(&["a", "k", "l", "x"]),
        projects: CwdExclusions::default(),
        excluded_projects: CwdExclusions::new(["/w/secret".to_owned()]).unwrap(),
    };
    let instrument = Instrument::new();
    let found = asked(&STORED, &world.root, &inventory, &take, &instrument);
    assert_eq!(found.sessions, strings(&["a"]));
    assert_eq!(found.left_out, strings(&["l"]));
    assert_eq!(found.not_found, strings(&["x"]));

    // Nothing of `a`'s own database is read in this pass: it opened nothing.
    assert!(!found.kept.contains_key("own/a.db"));
    assert!(!opens("own/a.db#a", "a", &found));
    // Its path and its sidecar's are ones the names admit, as is the path
    // of `x`'s own database, which the agent may make later: a change of
    // either asks the databases again.
    assert!(keeps_database(&STORED, "own/a.db", &found));
    assert!(keeps_database(&STORED, "own/a.db-wal", &found));
    assert!(keeps_database(&STORED, "own/x.db", &found));
    // Never the database of a session nobody chose, of one whose root is not
    // taken in, or of one whose folder is left out: the pick reads none of
    // them, and none of them was read.
    for path in ["own/b.db", "own/k.db", "own/l.db", "own/l.db-wal"] {
        assert!(!keeps_database(&STORED, path, &found), "{path}");
    }
    assert_eq!(
        instrument.snapshot().get(Metric::SqliteInPlaceReads),
        2,
        "the shared database's answer and the own database's busy read"
    );
    holder.execute_batch("ROLLBACK").unwrap();

    // With nothing taken in, nothing is asked, and no database is admitted.
    let none = asked(
        &STORED,
        &world.root,
        &inventory,
        &take_in(&[], &[]),
        &instrument,
    );
    assert!(!keeps_database(&STORED, "own/a.db", &none));
    assert!(!keeps_database(&STORED, "own/x.db", &none));
}

#[test]
fn a_named_session_its_own_row_leaves_out_is_no_owner_whose_database_is_admitted() {
    let world = World::new();
    drop(world.shared(&[("a", "/w/a")]));
    // `y` is named and held by no shared database. Its own database's row
    // records `/w/own`, a folder the source leaves out.
    world.owned("y");
    let inventory = listed(&["agent.db", "own/y.db"]);
    let take = TakeIn {
        sessions: strings(&["a", "y"]),
        projects: CwdExclusions::default(),
        excluded_projects: CwdExclusions::new(["/w/own".to_owned()]).unwrap(),
    };
    let found = asked(&STORED, &world.root, &inventory, &take, &Instrument::new());
    assert_eq!(found.left_out, strings(&["y"]));

    // Its own row left it out, so its database is not kept, and its path is
    // not one the names admit: a change of it starts no new pick.
    assert!(!found.kept.contains_key("own/y.db"));
    assert!(!keeps_database(&STORED, "own/y.db", &found));
    // The session the shared database opens is still one whose own database
    // the names admit.
    assert!(keeps_database(&STORED, "own/a.db", &found));
}

/// A runner that is told once that `a`'s own database changed, and has only
/// its own looks from then on.
fn told_once(
    world: &World,
    runtime: &RuntimeRow,
    store: &mut Store,
    instrument: &Instrument,
) -> LiveRunner<'static> {
    LiveRunner::start(
        &STORED,
        runtime.clone(),
        world.root.clone(),
        Box::new(ScriptedEvents::new([Some(SourceEvent::Changed(
            "own/a.db".into(),
        ))])),
        store,
        IngestOptions::default(),
        LiveOptions {
            poll_interval: Duration::from_secs(3600),
            ..at_once()
        },
        instrument,
    )
    .unwrap()
}

#[test]
fn a_database_its_agent_keeps_open_is_read_without_a_hint_or_a_poll() {
    // With a write-ahead log a write moves only the log, and macOS reports
    // neither file while the agent holds them open.
    let world = World::new();
    let runtime = runtime();
    let instrument = Instrument::new();
    let mut store = Store::open_in_memory().unwrap();
    world.owned("a");
    let agent = own_message(&world, 100, "own first");
    agent.pragma_update(None, "journal_mode", "wal").unwrap();
    let mut runner = told_once(&world, &runtime, &mut store, &instrument);
    runner.tick(&mut store, &instrument).unwrap();
    assert_eq!(messages(&store, &runtime, "a"), ["own first"]);
    let admissions = runner.report().admissions;

    agent
        .execute(
            "INSERT INTO messages (id, session, body) VALUES (101, 'a', 'own second')",
            [],
        )
        .unwrap();
    runner.tick(&mut store, &instrument).unwrap();
    assert_eq!(messages(&store, &runtime, "a"), ["own first", "own second"]);
    let report = runner.into_report();
    assert_eq!((report.events, report.polls), (1, 0));
    assert_eq!(report.admissions, admissions, "it is one session's own");
}

#[test]
fn a_database_read_right_after_a_write_is_read_once_more() {
    // SQLite syncs a commit to its log before any reader can see it, so a
    // read in between finds the old content under the new size and time.
    // Here the content changes under a size and a time that stay.
    let world = World::new();
    let runtime = runtime();
    let instrument = Instrument::new();
    let mut store = Store::open_in_memory().unwrap();
    world.owned("a");
    let agent = own_message(&world, 100, "own first");
    let mut runner = told_once(&world, &runtime, &mut store, &instrument);
    let written = std::time::SystemTime::now();
    let database = std::fs::File::options()
        .write(true)
        .open(world.root.join("own/a.db"))
        .unwrap();
    database.set_modified(written).unwrap();
    runner.tick(&mut store, &instrument).unwrap();
    assert_eq!(messages(&store, &runtime, "a"), ["own first"]);

    agent
        .execute("UPDATE messages SET body = 'own other' WHERE id = 100", [])
        .unwrap();
    database.set_modified(written).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    runner.tick(&mut store, &instrument).unwrap();
    assert_eq!(messages(&store, &runtime, "a"), ["own other"]);
}
