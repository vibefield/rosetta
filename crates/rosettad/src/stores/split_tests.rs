use std::collections::BTreeMap;

use super::*;

/// A selection that takes the native ids it lists, in one runtime.
struct Takes(&'static str, &'static [&'static str]);

impl StoreSelection for Takes {
    fn selects(&self, runtime_id: &str, native_session_id: &str, _cwd: Option<&str>) -> bool {
        runtime_id == self.0 && self.1.contains(&native_session_id)
    }
}

fn fact(native: &str, root: &str, project: Option<&str>) -> Facts {
    Facts {
        native: native.to_string(),
        cwd: None,
        root: root.to_string(),
        project: project.map(str::to_string),
    }
}

fn facts() -> BTreeMap<String, Facts> {
    BTreeMap::from([
        ("s1".to_string(), fact("n1", "s1", Some("p1"))),
        ("s1-child".to_string(), fact("n9", "s1", Some("p1"))),
        ("s2".to_string(), fact("n2", "s2", Some("p2"))),
        ("s3".to_string(), fact("n3", "s3", Some("p1"))),
        ("orphan-child".to_string(), fact("n8", "gone-root", None)),
    ])
}

#[test]
fn each_top_level_session_goes_to_the_first_store_that_takes_it_and_a_child_with_its_root() {
    let selections = [
        ("alpha".to_string(), Takes("r", &["n1"])),
        ("beta".to_string(), Takes("r", &["n1", "n2", "n9"])),
    ];
    let plan = Plan::of("r", &facts(), &selections);
    assert_eq!(plan.owner.get("s1"), Some(&0));
    // The child is not judged by its own id: beta takes n9, alpha holds it.
    assert_eq!(plan.owner.get("s1-child"), Some(&0));
    assert_eq!(plan.owner.get("s2"), Some(&1));
    assert_eq!(plan.owner.get("s3"), None);
    // A child whose root has no facts goes nowhere and counts as nothing:
    // only top-level sessions are counted.
    assert_eq!(plan.owner.get("orphan-child"), None);
    assert_eq!(plan.unassigned, 1);
    assert_eq!(plan.stores, BTreeSet::from([0, 1]));
    assert_eq!(plan.projects.get("p1"), Some(&BTreeSet::from([0])));
    assert_eq!(plan.projects.get("p2"), Some(&BTreeSet::from([1])));
}

#[test]
fn another_runtime_is_taken_by_no_store_of_this_one() {
    let selections = [("alpha".to_string(), Takes("r", &["n1", "n2", "n3"]))];
    let plan = Plan::of("other", &facts(), &selections);
    assert!(plan.owner.is_empty());
    assert_eq!(plan.unassigned, 3);
    assert!(plan.stores.is_empty());
}

#[test]
fn a_batch_of_one_store_keeps_its_bytes_and_session_less_ops_go_to_the_stores_of_the_runtime() {
    let selections = [
        ("alpha".to_string(), Takes("r", &["n1"])),
        ("beta".to_string(), Takes("r", &["n2"])),
    ];
    let plan = Plan::of("r", &facts(), &selections);
    // An empty batch goes nowhere.
    assert!(
        plan.route_meta(3, r#"{"ops":[],"required_sources":[]}"#)
            .unwrap()
            .is_empty()
    );
    // A requirement of s2 alone keeps the batch's own bytes and version.
    let one =
        r#"{"ops":[],"required_sources":[{"path":"a.jsonl","session_id":"s2","available":true}]}"#;
    assert_eq!(
        plan.route_meta(2, one).unwrap(),
        vec![(1, 2, one.to_string())]
    );
    // Requirements of both are split, one batch per store.
    let both = r#"{"ops":[],"required_sources":[{"path":"a.jsonl","session_id":"s1","available":true},{"path":"b.jsonl","session_id":"s2","available":false},{"path":"c.jsonl","session_id":"s3","available":true}]}"#;
    let routed = plan.route_meta(3, both).unwrap();
    assert_eq!(routed.len(), 2);
    for (store, version, text) in routed {
        assert_eq!(version, rosetta_pipeline::LEDGER_META_SCHEMA_VERSION);
        let batch = LedgerMetadata::decode(&text).unwrap();
        assert!(batch.ops.is_empty());
        let sessions: Vec<_> = batch
            .required_sources
            .iter()
            .map(|required| required.session_id.as_str())
            .collect();
        assert_eq!(sessions, [["s1"], ["s2"]][store]);
    }
}

/// A record of `stores` (no sources) over a data root in `temp`.
fn record(temp: &Path, stores: &[&str]) -> Record {
    let text = json!({
        "format": 2,
        "stores": stores
            .iter()
            .map(|name| json!({ "name": name, "sources": [] }))
            .collect::<Vec<_>>(),
    })
    .to_string();
    let path = temp.join("record.json");
    std::fs::write(&path, &text).unwrap();
    crate::stores::parse(&text, &path, &crate::registry(), temp).unwrap()
}

#[test]
fn a_start_builds_what_is_not_done_again_whole_and_keeps_a_folder_it_did_not_make() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("rosetta.db");
    let record = record(temp.path(), &["alpha", "beta", "gamma", "delta"]);
    // No index here: nothing to split, and no remnant.
    assert!(run_if_needed(&db, &record).unwrap().is_none());

    std::fs::write(&db, b"an index").unwrap();
    let store = |name: &str| StorePaths::of(&db, name).folder.unwrap();
    // alpha: built by an earlier start. beta: begun, not finished. gamma: a
    // folder the split did not make. delta: nothing yet.
    std::fs::create_dir_all(store("alpha")).unwrap();
    std::fs::write(store("alpha").join(DONE), b"").unwrap();
    std::fs::create_dir_all(store("beta").join("store.ledger")).unwrap();
    std::fs::write(store("beta").join(STARTED), b"").unwrap();
    std::fs::write(store("beta").join("store.db"), b"half").unwrap();
    std::fs::create_dir_all(store("gamma")).unwrap();
    std::fs::write(store("gamma").join("store.db"), b"its own").unwrap();

    let split = run_if_needed(&db, &record).unwrap().unwrap();
    assert!(split.running());
    assert!(!split.builds("alpha"));
    assert!(split.builds("beta"));
    assert!(
        !store("beta").exists(),
        "a half-built store is built again whole"
    );
    assert!(!split.builds("gamma"));
    assert_eq!(
        std::fs::read(store("gamma").join("store.db")).unwrap(),
        b"its own"
    );
    assert!(split.builds("delta"));
    assert!(split.splitting("delta") && !split.splitting("alpha"));
    let progress = split.progress().unwrap();
    assert_eq!(progress.state, SplitState::Running);
    assert_eq!((progress.stores_done, progress.stores_total), (2, 4));
    assert_eq!(split.legacy().unwrap().state, LegacyState::Serving);

    // The end moves the old set, never the lock, and records it.
    std::fs::write(crate::sidecar(&db, ".lock"), b"").unwrap();
    split.built("beta").unwrap();
    split.joined("beta");
    assert!(!split.take_end(), "delta has not joined");
    split.built("delta").unwrap();
    split.joined("delta");
    assert!(split.take_end());
    assert!(!split.take_end(), "the end is begun once");
    let unassigned = split.count_for_end(&AtomicBool::new(false)).unwrap();
    split.finish(unassigned).unwrap();
    assert!(!db.exists());
    assert!(crate::sidecar(&db, ".lock").exists());
    let legacy = stores_root(&db).join(".legacy");
    assert_eq!(
        std::fs::read(legacy.join("rosetta.db")).unwrap(),
        b"an index"
    );
    let end: serde_json::Value =
        serde_json::from_slice(&std::fs::read(stores_root(&db).join(SPLIT_FILE)).unwrap()).unwrap();
    assert_eq!(end["format"], 1);
    assert_eq!(end["stores"], json!(["alpha", "beta", "gamma", "delta"]));
    assert_eq!(split.progress().unwrap().state, SplitState::Done);
    let kept = split.legacy().unwrap();
    assert_eq!(kept.state, LegacyState::Kept);
    assert_eq!(kept.bytes, Some(8));

    // The next start splits nothing and lists the remnant kept.
    let again = run_if_needed(&db, &record).unwrap().unwrap();
    assert!(!again.running());
    assert!(again.progress().is_none());
    assert_eq!(again.legacy().unwrap().state, LegacyState::Kept);
}

/// A store that leaves the split before it joins (a reload retired it, or a
/// delete removed it) is waited for no more, and is counted in neither
/// figure; one that joined first is still counted done.
#[test]
fn a_store_that_leaves_the_split_is_waited_for_no_more_and_counted_in_neither_figure() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("rosetta.db");
    let record = record(temp.path(), &["alpha", "beta", "gamma"]);
    std::fs::write(&db, b"an index").unwrap();
    let split = run_if_needed(&db, &record).unwrap().unwrap();

    split.built("alpha").unwrap();
    split.joined("alpha");
    split.dropped("alpha");
    split.dropped("gamma");
    assert!(!split.take_end(), "beta has not joined");
    assert!(!split.splitting("gamma") && !split.building("gamma"));
    assert!(split.building("beta"));
    let progress = split.progress().unwrap();
    assert_eq!((progress.stores_done, progress.stores_total), (1, 2));
    // A store that left joins nothing (a reload that names it again starts
    // it as any new store).
    split.joined("gamma");
    assert!(!split.take_end());

    split.built("beta").unwrap();
    split.joined("beta");
    assert!(split.take_end());
    split
        .finish(split.count_for_end(&AtomicBool::new(false)).unwrap())
        .unwrap();
    let end: serde_json::Value =
        serde_json::from_slice(&std::fs::read(stores_root(&db).join(SPLIT_FILE)).unwrap()).unwrap();
    assert_eq!(end["stores"], json!(["alpha", "beta"]));
    let done = split.progress().unwrap();
    assert_eq!(done.state, SplitState::Done);
    assert_eq!((done.stores_done, done.stores_total), (2, 2));
}

/// A split with nothing to build is due at once: its end is begun after the
/// daemon is ready, never before.
#[test]
fn a_split_with_nothing_to_build_is_due_at_once() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("rosetta.db");
    let record = record(temp.path(), &["alpha"]);
    std::fs::write(&db, b"an index").unwrap();
    let folder = StorePaths::of(&db, "alpha").folder.unwrap();
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join(DONE), b"").unwrap();
    let split = run_if_needed(&db, &record).unwrap().unwrap();
    assert!(split.running());
    assert!(db.is_file(), "nothing moves before the end is begun");
    assert!(split.take_end());
    // A stop before the count is done moves nothing.
    assert_eq!(split.count_for_end(&AtomicBool::new(true)), None);
    assert!(db.is_file());
}

/// The copy measures the stores' volume first: one with less room than the
/// old set's size copies nothing and fails every store this start builds,
/// with the bytes needed and free; with room, nothing fails for it.
#[test]
fn a_volume_short_of_the_old_set_copies_nothing_and_fails_every_store_it_builds() {
    assert!(room(10, 10).is_ok());
    let short = room(11, 10).unwrap_err();
    assert!(
        short.contains("11 bytes") && short.contains("10 free"),
        "{short}"
    );

    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("rosetta.db");
    let record = record(temp.path(), &["alpha", "beta"]);
    std::fs::write(&db, b"an index").unwrap();
    std::fs::create_dir_all(legacy_ledger(&db)).unwrap();
    let stop = AtomicBool::new(false);

    let split = run_if_needed(&db, &record).unwrap().unwrap();
    let copied = split.copy_with(&record, &stop, "alpha", Some(3));
    assert!(copied.stores.is_empty());
    assert_eq!(
        copied.failed.keys().collect::<Vec<_>>(),
        ["alpha", "beta"],
        "{copied:?}"
    );
    let error = &copied.failed["alpha"];
    assert!(
        error.contains("about 8 bytes") && error.contains("3 free"),
        "{error}"
    );
    assert!(
        db.is_file() && legacy_ledger(&db).is_dir(),
        "the old set is kept"
    );

    let split = run_if_needed(&db, &record).unwrap().unwrap();
    let copied = split.copy_with(&record, &stop, "alpha", Some(u64::MAX));
    assert!(copied.failed.is_empty(), "{copied:?}");
}
