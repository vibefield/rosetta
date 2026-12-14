//! Real SQLite, ledger and receipt fixtures on a private home. No live roots.
mod support;

use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use support::stores::{Home, copy_tree, projection_sessions, succeeded};

fn run(db: &Path, record: Option<&Path>, expected: Option<&str>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rosettad"));
    cmd.arg(if expected.is_some() {
        "rebind-family"
    } else {
        "verify-family"
    })
    .arg("--db")
    .arg(db)
    .arg("--json");
    if let Some(path) = record {
        cmd.arg("--enroll").arg(path);
    }
    if let Some(digest) = expected {
        cmd.args(["--expect-digest", digest]);
    }
    cmd.output().unwrap()
}

fn check(db: &Path, record: Option<&Path>) -> Value {
    let report = succeeded(&run(db, record, None));
    assert!(!report.contains(db.parent().unwrap().to_str().unwrap()));
    serde_json::from_str(&report).unwrap()
}
fn refused(output: Output, reason: &str) {
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && output.stdout.is_empty() && error.contains(reason),
        "{error}; stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn verifies_private_named_and_retired_stores_then_rebinds_and_reopens_only_the_verified_copy() {
    let home = Home::new();
    let second = home.root("private-source", &["tool-use"]);
    let profile = json!({"name":"profile-1","sources":[{"kind":"claude-code"}]});
    let sparks = json!({"name":"sparks","sources":[{"kind":"claude-code","root":second}]});
    home.write_record(json!([profile,sparks,{"name":"retired","sources":[]}]));
    succeeded(&home.serve_once(&[]));
    home.write_record(json!([profile, sparks]));
    fs::rename(&second, home.path().join("offline")).unwrap();
    let original = home.db.parent().unwrap();
    fs::write(original.join("private.key"), b"never export").unwrap();
    let record = Some(home.record.as_path());
    let source = check(&home.db, record);
    assert_eq!(source["version"], 1);
    assert_eq!(source["entries"], json!(["rosetta.db.stores"]));
    assert_eq!(source["receipts"], 3);
    assert_eq!(source["stores"].as_array().unwrap().len(), 3);
    assert_eq!(source["stores"][0]["sessions"], 1);
    assert_eq!(source["stores"][1]["enrolled"], false);
    assert_eq!(source["stores"][2]["sessions"], 1);
    assert!(source["stores"][0]["ledgerEntries"].as_u64().unwrap() > 0);
    assert_eq!(check(&home.db, record), source);
    let stage = home.path().join("relocated # % ü");
    let db = stage.join("rosetta.db");
    let stores = stage.join("rosetta.db.stores");
    copy_tree(&home.stores_root(), &stores);
    let receipt = stores.join("profile-1/store.db.ingestion.json");
    let before = fs::read(&receipt).unwrap();
    refused(run(&db, record, None), "cold control");
    refused(run(&db, record, Some(&"0".repeat(64))), "do not match");
    assert_eq!(fs::read(&receipt).unwrap(), before);
    let verified = source["digest"].as_str().unwrap();
    home.write_record(json!([profile]));
    refused(run(&db, record, Some(verified)), "do not match");
    home.write_record(json!([profile, sparks]));
    let rebound: Value =
        serde_json::from_str(&succeeded(&run(&db, record, Some(verified)))).unwrap();
    assert_ne!(source["digest"], rebound["digest"]);
    assert_eq!(source["contentDigest"], rebound["contentDigest"]);
    assert_eq!(check(&db, record), rebound);
    assert_eq!(source, check(&home.db, record));
    assert!(!stage.join("rosetta.db.lock").exists());
    assert_eq!(
        fs::read(home.store("profile-1").join("store.db.ingestion.json")).unwrap(),
        before
    );
    // Real warm open of the staged receipt, not just an integrity check.
    let report = succeeded(
        &Command::new(env!("CARGO_BIN_EXE_rosettad"))
            .arg("serve")
            .arg("--db")
            .arg(&db)
            .arg("--home")
            .arg(&home.home)
            .arg("--enroll")
            .arg(&home.record)
            .args(["--addr", "127.0.0.1:0", "--ticks", "0"])
            .output()
            .unwrap(),
    );
    assert!(
        !report.contains("cold control receipt does not belong"),
        "{report}"
    );
    assert_eq!(
        projection_sessions(&stores.join("profile-1/store.db")),
        projection_sessions(&home.store("profile-1").join("store.db"))
    );
    check(&db, record);
}

#[test]
fn a_closed_format_one_family_requires_intact_ledger_projection_and_members() {
    let home = Home::new();
    home.write_record_text(r#"{"format":1,"enabled_kinds":["claude-code"]}"#);
    succeeded(&home.serve_once(&[]));
    let db = &home.db;
    let parent = db.parent().unwrap();
    let report = check(db, Some(&home.record));
    assert_eq!(report["stores"][0]["name"], "_home");
    assert_eq!(report["stores"][0]["sessions"], 1);
    let ledger = parent.join("rosetta.ledger/claude-code/00000000.rledger");
    let good = fs::read(&ledger).unwrap();
    fs::write(&ledger, &good[..good.len() - 1]).unwrap();
    refused(run(db, None, None), "ledger");
    fs::write(&ledger, good).unwrap();
    let wal = parent.join("rosetta.db-wal");
    fs::write(&wal, b"pending").unwrap();
    refused(run(db, None, None), "journal");
    assert_eq!(fs::read(&wal).unwrap(), b"pending");
    fs::remove_file(wal).unwrap();
    home.write_record(json!([]));
    refused(run(db, Some(&home.record), None), "split");
    fs::write(db, b"corrupt").unwrap();
    assert!(!run(db, None, None).status.success());
}

#[test]
fn completed_split_keeps_the_legacy_ledger_and_all_named_projections_verifiable() {
    let home = Home::new();
    let other = home.root("another", &["tool-use"]);
    home.write_record_text(
        &json!({"format":1, "enabled_kinds":["claude-code"],
            "runtimes":[{"kind":"claude-code", "data_root":other}]})
        .to_string(),
    );
    succeeded(&home.serve_once(&[]));
    home.write_record(json!([{"name":"active","sources":[{"kind":"claude-code"}]}]));
    succeeded(&home.serve_once(&[]));
    let record = Some(home.record.as_path());
    let family = check(&home.db, record);
    assert_eq!(family["stores"][0]["name"], "_legacy");
    assert_eq!(family["stores"][0]["sessions"], 2);
    assert_eq!(family["stores"][1]["name"], "active");
    assert_eq!(family["stores"][1]["sessions"], 1);
    let stage = home.path().join("restore");
    let db = stage.join("rosetta.db");
    copy_tree(&home.stores_root(), &stage.join("rosetta.db.stores"));
    let output = run(&db, record, family["digest"].as_str());
    let rebound: Value = serde_json::from_str(&succeeded(&output)).unwrap();
    assert_eq!(family["contentDigest"], rebound["contentDigest"]);
    assert_eq!(check(&db, record), rebound);
    fs::remove_file(stage.join("rosetta.db.stores/.legacy/rosetta.db")).unwrap();
    refused(run(&db, record, None), "missing History projection");
}

#[test]
fn refuses_live_writer_and_does_not_claim_an_unrelated_sibling() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let db = root.join("rosetta.db");
    fs::write(root.join("profile.json"), "private").unwrap();
    let empty = check(&db, None);
    assert_eq!(empty["entries"], json!([]));
    assert_eq!(empty["files"], 0);
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);
    let lock = rusqlite::Connection::open(root.join("rosetta.db.lock")).unwrap();
    lock.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE;")
        .unwrap();
    refused(run(&db, None, None), "busy");
    drop(lock);
    assert_eq!(check(&db, None), empty);
    let stores = root.join("rosetta.db.stores");
    fs::create_dir_all(stores.join("profile")).unwrap();
    fs::write(stores.join("profile/split-started"), b"").unwrap();
    refused(run(&db, None, None), "split");
}

#[test]
fn never_repairs_partial_or_replaced_history_layouts() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let db = root.join("rosetta.db");
    let missing = root.join("missing/rosetta.db");
    assert!(!run(&missing, None, None).status.success());
    assert!(!missing.parent().unwrap().exists());
    let archive = root.join("recovery/nonsense");
    fs::create_dir_all(&archive).unwrap();
    refused(run(&db, None, None), "recovery");
    assert_eq!(fs::read_dir(&archive).unwrap().count(), 0);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root, root.join("rosetta.db.stores")).unwrap();
        refused(run(&db, None, None), "link");
    }
}
