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
