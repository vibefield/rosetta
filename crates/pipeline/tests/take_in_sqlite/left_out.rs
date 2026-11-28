//! A named session that no shared database holds, whose own database records
//! it under a folder the source leaves out.

use rosetta_pipeline::Metric;

use super::{Keeper, Locked, Run, World, filter, source};

#[test]
fn a_named_session_only_its_own_database_holds_under_a_left_out_folder_opens_nothing_more() {
    let world = World::new();
    drop(world.shared(&[("a", None, None, "/w/a", "alpha body")]));
    // Its own database records it under `/w/own`, the folder left out.
    world.owned("x", &["x"], "x own body");
    let x_notes = world.notes("x", "x notes");
    let locked = Locked::new(&world.root, &[&x_notes]);
    locked.hold_against_a_whole_read(&world);

    let mut run = Run::new();
    let opts = world.options(source(Some(filter(&[], &["x"])), filter(&["/w/own"], &[])));
    let (report, files) = run.keeper(&world, &opts).unwrap();
    drop(locked);

    // Only its own database says where it worked, so that database is read,
    // once, to learn it. Its row leaves it out: the folder named for it is
    // not opened, and nothing of it is rostered, kept or journaled. It is
    // counted as left out, never as not found.
    assert!(files.is_empty(), "{files:?}");
    assert!(run.natives().is_empty());
    assert_eq!(report.sessions_not_found, 0);
    assert!(
        report.excluded_sessions.contains(&world.id("x")),
        "{report:?}"
    );
    assert!(!report.considered(&Keeper, "own/x.db#x"));
    assert!(!report.considered(&Keeper, &x_notes));
    assert_eq!(
        run.metric(Metric::SqliteInPlaceReads),
        2,
        "the shared database and its own, once each"
    );
    let text = run.ledger_text();
    assert!(
        !text.contains("x own body") && !text.contains("x notes"),
        "{text}"
    );
}

#[test]
fn a_named_session_its_own_database_leaves_out_is_left_out_whatever_else_it_lists() {
    let world = World::new();
    drop(world.shared(&[("a", None, None, "/w/a", "alpha body")]));
    // Its own database records it under `/w/own`, the folder left out, and
    // lists another session beside it.
    world.owned("x", &["x", "z"], "x own body");
    let x_notes = world.notes("x", "x notes");
    let locked = Locked::new(&world.root, &[&x_notes]);
    locked.hold_against_a_whole_read(&world);

    let mut run = Run::new();
    let opts = world.options(source(Some(filter(&[], &["x"])), filter(&["/w/own"], &[])));
    let (report, files) = run.keeper(&world, &opts).unwrap();
    drop(locked);

    // Its own row leaves it out, so what else that database lists does not
    // matter: the database is not read again, nor refused, the folder named
    // for the session is not opened, and the session is counted as left
    // out, never as not found.
    assert!(files.is_empty(), "{files:?}");
    assert!(run.natives().is_empty());
    assert_eq!(report.sessions_not_found, 0);
    assert!(
        report.excluded_sessions.contains(&world.id("x")),
        "{report:?}"
    );
    assert_eq!(report.files_mismatched, 0);
    assert!(!report.considered(&Keeper, "own/x.db#x"));
    assert!(!report.considered(&Keeper, &x_notes));
    assert_eq!(
        run.metric(Metric::SqliteInPlaceReads),
        2,
        "the shared database and its own, once each"
    );
    let text = run.ledger_text();
    assert!(
        !text.contains("x own body") && !text.contains("x notes"),
        "{text}"
    );
}
