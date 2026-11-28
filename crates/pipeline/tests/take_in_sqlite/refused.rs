//! A database of a session's own that lists another session than its own:
//! refused by the key its member is rostered by, and said, when the pass
//! reads it and when a recheck finds it so.

use std::collections::BTreeSet;

use rosetta_pipeline::SessionFile;

use super::{KIND, Keeper, Locked, Run, World, natives, taking_in};

#[test]
fn a_database_of_a_sessions_own_that_lists_another_is_refused_and_said() {
    let world = World::new();
    world.owned("x", &["x", "z"], "x own body");
    let x_notes = world.notes("x", "x notes");
    let locked = Locked::new(&world.root, &[&x_notes]);

    let mut run = Run::new();
    let (report, _) = run
        .keeper(&world, &world.options(taking_in(&[], &["x"])))
        .unwrap();
    drop(locked);

    // Read by its name, refused for what it holds: its folder is not opened,
    // nothing of it is kept, and the pass says so.
    assert!(run.natives().is_empty());
    assert_eq!(report.files_mismatched, 1);
    assert_eq!(
        report.selection_notes(KIND),
        ["keeper: 1 files picked by name did not match their content; not read"]
    );
    assert!(!run.ledger_text().contains("x own body"));
}

#[test]
fn a_refused_database_of_a_sessions_own_is_refused_by_its_members_own_key() {
    let world = World::new();
    // The shared database opens `x`, so the databases' answer holds it.
    drop(world.shared(&[("x", None, None, "/w/x", "x shared body")]));
    world.owned("x", &["x", "z"], "x own body");
    world.notes("x", "x notes");

    let mut run = Run::new();
    let (report, files) = run
        .keeper(&world, &world.options(taking_in(&[], &["x"])))
        .unwrap();

    // Its own database is refused and said. Its row in the shared database
    // and the folder that row confirmed are read all the same.
    assert_eq!(report.files_mismatched, 1);
    let rostered: BTreeSet<&str> = files
        .iter()
        .map(|file| file.relative_path.as_str())
        .collect();
    assert_eq!(
        rostered,
        BTreeSet::from(["agent.db#x", "notes/x/log.jsonl"])
    );
    assert_eq!(run.natives(), natives(&["x"]));
    assert!(!run.ledger_text().contains("x own body"));

    // The refused member is not one the pass considered, by the key it
    // would be rostered by, though the pass keeps its database and opens
    // its session. Every path the pass rostered is.
    assert!(!report.considered(&Keeper, "own/x.db#x"));
    for path in rostered {
        assert!(report.considered(&Keeper, path), "{path}");
    }
}

#[test]
fn a_recheck_that_refuses_a_database_of_a_sessions_own_asks_for_a_full_admission() {
    let world = World::new();
    drop(world.shared(&[("x", None, None, "/w/x", "x shared body")]));
    let x_own = world.owned("x", &["x"], "x own body");
    let opts = world.options(taking_in(&[], &["x"]));

    let mut run = Run::new();
    let (mut report, files) = run.keeper(&world, &opts).unwrap();
    let member = format!("{x_own}#x");
    let candidate: Vec<SessionFile> = files
        .iter()
        .filter(|file| file.relative_path == member)
        .cloned()
        .collect();
    assert_eq!(candidate.len(), 1, "{files:?}");
    assert!(report.considered(&Keeper, &member));

    // The database comes to list another session beside its own.
    let conn = rusqlite::Connection::open(world.root.join(&x_own)).unwrap();
    conn.execute("INSERT INTO meta VALUES ('z', '/w/own', 'own z')", [])
        .unwrap();
    drop(conn);

    // The recheck reads it by its name and refuses it for what it holds:
    // the rostered member is not read on, and a full admission is asked for.
    let check = report
        .admission_sources
        .recheck(
            &Keeper,
            &world.runtime,
            &world.root,
            &mut run.store,
            &candidate,
            &opts,
            &run.instrument,
        )
        .unwrap();
    assert!(check.files.is_empty(), "{:?}", check.files);
    assert!(check.requires_admission);
}
