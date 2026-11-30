//! What a pass that opens only chosen sessions answers for a member of a
//! database: considered only where that database opened its session for the
//! pick.

use std::collections::BTreeSet;

use super::{Keeper, Run, World, natives, taking_in};

#[test]
fn a_member_is_considered_only_where_its_own_database_opened_its_session() {
    let world = World::new();
    // The shared database holds `a`, which nobody named. `x` is held only
    // by a database of its own.
    drop(world.shared(&[("a", None, None, "/w/a", "alpha body")]));
    world.owned("x", &["x"], "x own body");
    world.notes("x", "x notes");

    let mut run = Run::new();
    let (report, files) = run
        .keeper(&world, &world.options(taking_in(&[], &["x"])))
        .unwrap();

    let rostered: BTreeSet<&str> = files
        .iter()
        .map(|file| file.relative_path.as_str())
        .collect();
    assert_eq!(
        rostered,
        BTreeSet::from(["notes/x/log.jsonl", "own/x.db#x"])
    );
    assert_eq!(run.natives(), natives(&["x"]));
    for path in &rostered {
        assert!(report.considered(&Keeper, path), "{path}");
    }
    // The pass opens `x` through its own database. The shared database
    // opened nothing for the pick, so nothing of it is read: its member of
    // `x` is not considered, nor that of the session nobody named.
    assert!(!report.considered(&Keeper, "agent.db#x"));
    assert!(!report.considered(&Keeper, "agent.db#a"));
}

/// The members of the pass's rostered sources, by the keys they are rostered
/// by.
fn rostered(files: &[rosetta_pipeline::SessionFile]) -> BTreeSet<&str> {
    files
        .iter()
        .map(|file| file.relative_path.as_str())
        .collect()
}

#[test]
fn a_shared_database_kept_for_one_session_considers_that_member_and_no_other() {
    let world = World::new();
    // The shared database holds `a`, which is chosen, and `b`, which is not.
    drop(world.shared(&[
        ("a", None, None, "/w/a", "alpha body"),
        ("b", None, None, "/w/b", "beta body"),
    ]));
    world.notes("a", "alpha notes");

    let mut run = Run::new();
    let (report, files) = run
        .keeper(&world, &world.options(taking_in(&[], &["a"])))
        .unwrap();
    assert_eq!(run.natives(), natives(&["a"]));
    let rostered = rostered(&files);
    assert!(rostered.contains("agent.db#a"), "{rostered:?}");
    // Every member the pass rostered is considered, by its own key.
    for path in &rostered {
        assert!(report.considered(&Keeper, path), "{path}");
    }
    // The database is kept for `a`: its member of `a` is considered, and its
    // member of `b`, which the pass did not open, is not, though both are
    // members of the one file the pass keeps.
    assert!(report.considered(&Keeper, "agent.db#a"));
    assert!(!report.considered(&Keeper, "agent.db#b"));
}

#[test]
fn a_member_only_a_project_clause_the_pass_skipped_would_pick_is_not_considered() {
    let world = World::new();
    // No shared database is there to ask for folders, so the clause is
    // skipped. `y` keeps a database of its own under the taken-in folder:
    // the clause alone would have picked it.
    world.owned("x", &["x"], "x own body");
    world.owned("y", &["y"], "y own body");

    let mut run = Run::new();
    let (report, files) = run
        .keeper(&world, &world.options(taking_in(&["/w/own"], &["x"])))
        .unwrap();
    assert!(report.project_clause_skipped);
    assert_eq!(run.natives(), natives(&["x"]));
    for path in rostered(&files) {
        assert!(report.considered(&Keeper, path), "{path}");
    }
    assert!(report.considered(&Keeper, "own/x.db#x"));
    assert!(!report.considered(&Keeper, "own/y.db#y"));
}
