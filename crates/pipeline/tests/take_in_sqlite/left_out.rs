//! A named session recorded under a folder the source leaves out: by its row
//! in the shared database, whether or not its root is taken in, or, where no
//! shared database holds it, by its own database's row.

use rosetta_pipeline::Metric;

use super::{Keeper, Locked, Run, World, filter, natives, source};

#[test]
fn a_named_session_under_a_left_out_folder_is_not_read_though_its_root_is() {
    let world = World::new();
    drop(world.shared(&[
        ("r", None, None, "/w/app", "root body"),
        (
            "c",
            Some("r"),
            Some("r"),
            "/w/app/secret",
            "secret child body",
        ),
        ("k", Some("r"), Some("r"), "/w/app", "kept child body"),
    ]));
    let c_notes = world.notes("c", "secret notes");
    let c_own = world.owned("c", &["c"], "secret own body");
    let locked = Locked::new(&world.root, &[&c_notes, &c_own]);
    locked.hold_against_a_whole_read(&world);

    let mut run = Run::new();
    let opts = world.options(source(
        Some(filter(&["/w/app"], &["r", "c"])),
        filter(&["/w/app/secret"], &[]),
    ));
    let (report, files) = run.keeper(&world, &opts).unwrap();
    drop(locked);

    // Named, and its root taken in, but its own folder is left out: the
    // database opens none of it, so no member of it is read or rostered, and
    // the pass reads exactly what the database said it opens.
    assert_eq!(run.natives(), natives(&["k", "r"]));
    assert!(
        files.iter().all(|file| file.relative_path != "agent.db#c"),
        "{files:?}"
    );
    assert!(!report.project_clause_skipped);
    // It is counted as left out by its folder, never as not found.
    assert_eq!(report.sessions_not_found, 0);
    assert!(
        report.excluded_sessions.contains(&world.id("c")),
        "{report:?}"
    );
    let text = run.ledger_text();
    assert!(!text.contains("secret"), "{text}");
    assert!(text.contains("kept child body"), "{text}");
}

#[test]
fn a_named_session_whose_folder_is_left_out_is_never_opened_with_no_project_taken_in() {
    let world = World::new();
    drop(world.shared(&[
        ("a", None, None, "/w/secret/x", "secret body"),
        ("b", None, None, "/w/b", "beta body"),
        (
            "d",
            Some("b"),
            Some("b"),
            "/w/secret/d",
            "secret child body",
        ),
    ]));
    let a_own = world.owned("a", &["a"], "secret own body");
    let a_notes = world.notes("a", "secret notes");
    // A child of the other chosen session, recorded under the left-out
    // folder: found down the parent column, it is left out by its own row.
    let d_own = world.owned("d", &["d"], "secret child own body");
    let d_notes = world.notes("d", "secret child notes");
    let locked = Locked::new(&world.root, &[&a_own, &a_notes, &d_own, &d_notes]);
    locked.hold_against_a_whole_read(&world);

    let mut run = Run::new();
    let opts = world.options(source(
        Some(filter(&[], &["a", "b"])),
        filter(&["/w/secret"], &[]),
    ));
    let (report, files) = run.keeper(&world, &opts).unwrap();
    drop(locked);

    // Its row gives its folder, which the source leaves out: neither its own
    // database nor the folder named for it is opened, and no member of it is
    // read. It is counted as left out, never as not found.
    let rostered: Vec<&str> = files
        .iter()
        .map(|file| file.relative_path.as_str())
        .collect();
    assert_eq!(rostered, ["agent.db#b"]);
    assert_eq!(run.natives(), natives(&["b"]));
    assert_eq!(report.sessions_not_found, 0);
    assert!(
        report.excluded_sessions.contains(&world.id("a")),
        "{report:?}"
    );
    assert!(!run.ledger_text().contains("secret"));
}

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
