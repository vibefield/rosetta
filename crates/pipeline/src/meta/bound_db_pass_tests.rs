//! One answer per pass: what the pass reads of a database is what that
//! database opened when the pick asked it, never what it would answer when
//! the pass reads it, whether a shared database or one of a session's own.

use super::*;

#[test]
fn the_pass_reads_of_a_shared_database_what_it_opened_for_the_pick() {
    let world = World::new();
    let conn = world.shared(&[("r", "/w/app")]);
    conn.execute_batch(
        "INSERT INTO sessions VALUES ('k', 'r', 'r', '/w/app', 'k');
         INSERT INTO sessions VALUES ('c', 'r', 'r', '/w/app/secret', 'c');",
    )
    .unwrap();
    let inventory = listed(&["agent.db"]);
    let instrument = Instrument::new();
    let take = TakeIn {
        sessions: strings(&["r"]),
        projects: CwdExclusions::default(),
        excluded_projects: CwdExclusions::new(["/w/app/secret".to_owned()]).unwrap(),
    };
    let found = asked(&STORED, &world.root, &inventory, &take, &instrument);
    assert_eq!(found.sessions, strings(&["k", "r"]));

    // Between the pick and the pass's own read, the left-out child moves out
    // of the left-out folder, the kept one into it, and a new child comes.
    conn.execute_batch(
        "UPDATE sessions SET cwd = '/w/app' WHERE id = 'c';
         UPDATE sessions SET cwd = '/w/app/secret' WHERE id = 'k';
         INSERT INTO sessions VALUES ('n', 'r', 'r', '/w/app', 'n');",
    )
    .unwrap();
    let reading = Reading {
        adapter: &STORED,
        root: &world.root,
        instrument: &instrument,
        bounds: SHORT,
    };
    let TakenIn::Rows(rows) = reading.taken_in_rows("db", "agent.db", &found).unwrap() else {
        panic!("the database answers");
    };
    // It reads exactly what it opened for the pick, so the door's answer
    // and what the pass rosters are one.
    let read: BTreeSet<String> = rows
        .iter()
        .filter_map(|row| native_of(&STORED, "db", row).unwrap())
        .collect();
    assert_eq!(read, found.sessions);
}

#[test]
fn the_pass_reads_nothing_of_an_own_database_that_listed_another_for_the_pick() {
    let world = World::new();
    world.owned("x");
    // When the pick asks it, `x`'s own database lists `z` too.
    let conn = rusqlite::Connection::open(world.root.join("own/x.db")).unwrap();
    conn.execute("INSERT INTO meta VALUES ('z', '/w/own', 'z')", [])
        .unwrap();
    let instrument = Instrument::new();
    let found = asked(
        &STORED,
        &world.root,
        &listed(&["own/x.db"]),
        &take_in(&["x"], &[]),
        &instrument,
    );
    // Kept, with nothing opened: the pass reads it by its name.
    assert!(found.kept.get("own/x.db").is_some_and(BTreeSet::is_empty));
    assert!(!found.sessions.contains("x"));
    assert!(!opens("own/x.db#x", "x", &found));

    // By the pass's own read it lists its owner alone. The pick's answer
    // stands for the pass: nothing of it is read, so the pass rosters no
    // member the door calls not considered.
    conn.execute("DELETE FROM meta WHERE id = 'z'", []).unwrap();
    drop(conn);
    let reading = Reading {
        adapter: &STORED,
        root: &world.root,
        instrument: &instrument,
        bounds: SHORT,
    };
    assert!(matches!(
        reading.taken_in_rows("own", "own/x.db", &found).unwrap(),
        TakenIn::Unread
    ));
}
