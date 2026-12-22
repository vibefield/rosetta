//! Real SQLite, ledger and receipt fixtures on a private home. No live roots.
mod support;

use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use support::ledger::{only_runtime, segments, torn};
use support::stores::{
    BASIC_SESSION, Home, TOOL_SESSION, copy_tree, fixture_dir, projection_messages,
    projection_sessions, succeeded, transcript,
};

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

/// Move a closed family as the app does: prove it, copy it, bind the copy to
/// its place, and prove both again. Answers the copy's projection.
fn moved(home: &Home) -> PathBuf {
    let record = Some(home.record.as_path());
    let source = check(&home.db, record);
    let db = home.path().join("vault/rosetta.db");
    copy_tree(home.db.parent().unwrap(), db.parent().unwrap());
    let rebound = succeeded(&run(&db, record, source["digest"].as_str()));
    let rebound: Value = serde_json::from_str(&rebound).unwrap();
    assert_eq!(rebound["contentDigest"], source["contentDigest"]);
    assert_eq!(check(&db, record), rebound);
    assert_eq!(check(&home.db, record), source);
    db
}

/// What a first index keeps in its ledger until its projection is in place.
fn leave_manifest(ledger: &Path, claude: &Path) {
    let manifest = json!({"format": 1, "projection": "rosetta.db", "ledger": "rosetta.ledger",
        "enabled_agents": ["claude-code"], "runtime_roots": {"claude-code": claude}});
    fs::write(ledger.join(".cold-generation.json"), manifest.to_string()).unwrap();
}

/// Another version of the daemon wrote the projection at `db`.
fn on_another_schema(db: &Path) {
    let conn = rusqlite::Connection::open(db).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    conn.pragma_update(None, "user_version", version - 1)
        .unwrap();
}

/// The daemon was killed while its journal went into the projection at `db`:
/// a page of the session table is whole in the journal alone.
fn killed_in_a_checkpoint(db: &Path) {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute_batch("PRAGMA journal_mode = WAL; UPDATE session SET summary = 'late';")
        .unwrap();
    let number = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, u64>(0)).unwrap() as usize;
    let page = number("PRAGMA page_size");
    let start = page * (number("SELECT rootpage FROM sqlite_schema WHERE name = 'session'") - 1);
    let mut files = ["", "-wal", "-shm"].map(|suffix| {
        let path = PathBuf::from(format!("{}{suffix}", db.display()));
        let bytes = fs::read(&path).unwrap();
        (path, bytes)
    });
    drop(conn);
    files[0].1[start..start + page].fill(0);
    for (path, bytes) in files {
        fs::write(path, bytes).unwrap();
    }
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
fn a_valid_raw_prefix_without_the_active_generation_seal_is_not_a_checkpoint() {
    use rosetta_capture::{Ledger, LedgerEntry, SegmentCodec, scan_ledger};
    let home = Home::new();
    home.write_record_text(r#"{"format":1,"enabled_kinds":["claude-code"]}"#);
    succeeded(&home.serve_once(&[]));
    let db = &home.db;
    let ledger = db.parent().unwrap().join("rosetta.ledger/claude-code");
    assert_eq!(check(db, None)["stores"][0]["cursors"], 1);

    // Re-encode every raw record but omit the final activation marker. Every surviving
    // frame is well formed, yet replay cannot activate this cursor's generation.
    let prefix = home.path().join("prefix");
    let mut writer = Ledger::open(&prefix)
        .unwrap()
        .with_codec(SegmentCodec::Plain);
    let mut seals = 0;
    for entry in scan_ledger(&ledger).unwrap().entries {
        match entry {
            LedgerEntry::Raw {
                source,
                generation,
                start_offset,
                payload,
            } => writer
                .append_raw_owned(&source, generation, vec![(start_offset, payload)])
                .unwrap(),
            LedgerEntry::Meta {
                schema_version,
                payload,
            } => writer.append_meta(schema_version, &payload).unwrap(),
            LedgerEntry::GenerationComplete { .. } => seals += 1,
            LedgerEntry::Document { .. } => panic!("unexpected document in basic-chat"),
        }
    }
    assert_eq!(seals, 1);
    writer.flush().unwrap();
    drop(writer);
    let segment = "00000000.rledger";
    fs::copy(prefix.join(segment), ledger.join(segment)).unwrap();
    assert_eq!(
        rosetta_capture::verify_ledger(&ledger)
            .unwrap()
            .torn_segments(),
        0
    );
    refused(run(db, None, None), "committed cursor");
}

#[test]
fn a_prior_sealed_ledger_cannot_back_a_later_append_in_the_same_generation() {
    let home = Home::new();
    home.write_record_text(r#"{"format":1,"enabled_kinds":["claude-code"]}"#);
    succeeded(&home.serve_once(&[]));
    let db = &home.db;
    let ledger = db.with_extension("ledger");
    let saved = home.path().join("saved");
    copy_tree(&ledger, &saved);
    let before = check(db, None);
    let file = transcript(&home.home.join(".claude"), BASIC_SESSION);
    let mut lines = fs::read_to_string(&file).unwrap();
    let mut turn: Value = serde_json::from_str(lines.lines().next().unwrap()).unwrap();
    turn["type"] = json!("user");
    turn["uuid"] = json!("44444444-4444-4444-4444-444444444444");
    turn["timestamp"] = json!("2026-08-25T02:35:20.000Z");
    turn["message"] = json!({"role": "user", "content": "one more turn"});
    lines.push_str(&turn.to_string());
    // The tail offset includes both delimiter bytes. The raw payload omits the CR.
    lines.push_str("\r\n");
    fs::write(file, lines).unwrap();
    succeeded(&home.serve_once(&[]));
    let after = check(db, None);
    let messages = |report: &Value| report["stores"][0]["messages"].as_u64().unwrap();
    assert_eq!(messages(&after), messages(&before) + 1);
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let generation: i64 = conn
        .query_row("SELECT active_generation FROM ingest_cursor", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(generation, 1);
    drop(conn);
    fs::rename(&ledger, home.path().join("newer")).unwrap();
    fs::rename(saved, ledger).unwrap();
    refused(run(db, None, None), "committed cursor");
}

/// What an earlier version leaves when it's killed: every index on its own
/// schema, one of them in pieces, and a ledger that ends in half a record.
/// The ledgers are proven, and the daemon rebuilds the stores from them alone.
#[test]
fn stores_on_another_schema_move_by_their_ledgers_and_are_rebuilt() {
    let mut home = Home::new();
    let root = home.root("other", &["tool-use"]);
    home.write_record(json!([
        {"name": "idle", "sources": [{"kind": "claude-code"}]},
        {"name": "busy", "sources": [{"kind": "claude-code", "root": root}]},
    ]));
    let messages = |home: &Home| {
        ["idle", "busy"].map(|name| projection_messages(&home.store(name).join("store.db")))
    };
    let daemon = home.spawn(&[]);
    daemon.wait_for("/api/stores", "every store live", |body| {
        let mut stores = body["stores"].as_array().unwrap().iter();
        stores.all(|store| store["state"] == "live" && store["canonical_ready"] == true)
    });
    let mut whole = messages(&home);
    drop(daemon);
    let busy = home.store("busy");
    assert!(home.db.with_extension("db.lock-journal").exists());
    assert!(busy.join("store.db.lock-journal").exists());
    let file = transcript(&root, TOOL_SESSION);
    torn(&only_runtime(&busy.join("store.ledger")), &file);
    whole[1].push((TOOL_SESSION.into(), Some("written whole".into())));
    fs::rename(file, home.path().join("deleted by its agent")).unwrap();
    on_another_schema(&home.store("idle").join("store.db"));
    on_another_schema(&busy.join("store.db"));
    killed_in_a_checkpoint(&busy.join("store.db"));

    home.db = moved(&home);
    succeeded(&home.serve_once(&[]));
    assert_eq!(messages(&home), whole);
}

/// A daemon of one index refuses another schema, and the app then rebuilds.
#[test]
fn one_index_on_another_schema_moves_and_is_rebuilt() {
    let mut home = Home::new();
    home.write_record_text(r#"{"format":1,"enabled_kinds":["claude-code"]}"#);
    succeeded(&home.serve_once(&[]));
    let whole = projection_messages(&home.db);
    on_another_schema(&home.db);

    home.db = moved(&home);
    assert!(!home.serve_once(&[]).status.success());
    succeeded(
        &Command::new(env!("CARGO_BIN_EXE_rosettad"))
            .arg("rebuild")
            .arg("--db")
            .arg(&home.db)
            .arg("--home")
            .arg(&home.home)
            .arg("--enroll")
            .arg(&home.record)
            .output()
            .unwrap(),
    );
    succeeded(&home.serve_once(&[]));
    assert_eq!(projection_messages(&home.db), whole);
}

/// What the rebuild will need is asked of the ledger: every segment, and
/// something of each runtime whose sessions the index holds.
#[test]
fn a_projection_on_another_schema_needs_the_ledger_it_is_rebuilt_from() {
    let home = Home::new();
    home.write_record_text(r#"{"format":1,"enabled_kinds":["claude-code"]}"#);
    succeeded(&home.serve_once(&[]));
    let ledgers = home.db.with_extension("ledger");
    let ledger = only_runtime(&ledgers);
    let first = segments(&ledger).remove(0);
    let third = ledger.join("00000002.rledger");
    on_another_schema(&home.db);
    check(&home.db, None);

    fs::copy(&first, &third).unwrap();
    refused(run(&home.db, None, None), "discontinuous History ledger");
    fs::remove_file(third).unwrap();

    let nothing = "no raw evidence for the rows of a History projection";
    fs::write(&first, b"").unwrap();
    refused(run(&home.db, None, None), nothing);
    killed_in_a_checkpoint(&home.db);
    refused(run(&home.db, None, None), nothing);
    fs::remove_dir_all(ledgers).unwrap();
    refused(run(&home.db, None, None), nothing);
}

/// A kill cuts the ledger's last record, and no later start mends it. All
/// that was committed is before the cut, so the move goes on.
#[test]
fn a_ledger_cut_short_after_all_that_was_committed_moves() {
    let mut home = Home::new();
    home.write_record_text(r#"{"format":1,"enabled_kinds":["claude-code"]}"#);
    succeeded(&home.serve_once(&[]));
    let mut whole = projection_messages(&home.db);
    torn(
        &only_runtime(&home.db.with_extension("ledger")),
        &transcript(&home.home.join(".claude"), BASIC_SESSION),
    );
    whole.extend(
        ["written whole", "cut short"].map(|text| (BASIC_SESSION.into(), Some(text.into()))),
    );

    home.db = moved(&home);
    succeeded(&home.serve_once(&[]));
    assert_eq!(projection_messages(&home.db), whole);
}

/// A first index cut short has no projection. The daemon goes on with its
/// staged ledger at the new place, though the agent's own file is gone.
#[test]
fn a_first_index_cut_short_moves_with_its_staged_ledger() {
    let mut home = Home::new();
    home.write_record_text(r#"{"format":1,"enabled_kinds":["claude-code"]}"#);
    succeeded(&home.serve_once(&[]));
    let whole = projection_messages(&home.db);
    let claude = home.home.join(".claude");
    let staged = home.db.with_extension("ledger.staged");
    fs::rename(home.db.with_extension("ledger"), &staged).unwrap();
    fs::remove_file(&home.db).unwrap();
    leave_manifest(&staged, &claude);
    let control = home.db.with_extension("db.ingestion.json");
    let mut running: Value = serde_json::from_slice(&fs::read(&control).unwrap()).unwrap();
    running["state"] = json!("running");
    running["phase"] = json!("capturing");
    fs::write(control, running.to_string()).unwrap();
    let file = transcript(&claude, BASIC_SESSION);
    fs::rename(file, home.path().join("deleted by its agent")).unwrap();

    let ledger = only_runtime(&staged);
    let third = ledger.join("00000002.rledger");
    fs::create_dir(&third).unwrap();
    refused(run(&home.db, None, None), "cannot decode a History ledger");
    fs::remove_dir(&third).unwrap();
    fs::copy(ledger.join("00000000.rledger"), &third).unwrap();
    refused(run(&home.db, None, None), "discontinuous History ledger");
    fs::remove_file(third).unwrap();

    home.db = moved(&home);
    succeeded(&home.serve_once(&[]));
    assert_eq!(projection_messages(&home.db), whole);
}

/// A kill can come between a first index put in place and the word of it.
#[test]
fn an_index_put_in_place_moves_before_its_control_says_that_it_ended() {
    let mut home = Home::new();
    home.write_record_text(r#"{"format":1,"enabled_kinds":["claude-code"]}"#);
    succeeded(&home.serve_once(&[]));
    let whole = projection_messages(&home.db);
    leave_manifest(
        &home.db.with_extension("ledger"),
        &home.home.join(".claude"),
    );
    let control = home.db.with_extension("db.ingestion.json");
    let says = |phase: &str| {
        let mut record: Value = serde_json::from_slice(&fs::read(&control).unwrap()).unwrap();
        record["state"] = json!("running");
        record["phase"] = json!(phase);
        fs::write(&control, record.to_string()).unwrap();
    };
    says("capturing");
    refused(run(&home.db, None, None), "cold control does not match");
    says("publishing");

    home.db = moved(&home);
    succeeded(&home.serve_once(&[]));
    assert_eq!(projection_messages(&home.db), whole);
    let control = fs::read(home.db.with_extension("db.ingestion.json")).unwrap();
    let control: Value = serde_json::from_slice(&control).unwrap();
    assert_eq!(control["state"], "succeeded");
}

/// With no agent to read, a daemon makes no index and its control says
/// "running" for good, also beside the stores a later record names.
#[test]
fn a_history_no_agent_was_brought_into_moves_as_an_empty_one() {
    let mut home = Home::new();
    home.write_record_text(r#"{"format":1,"enabled_kinds":[]}"#);
    let wait_for_an_agent = |home: &Home| {
        let daemon = home.spawn(&[]);
        daemon.wait_for("/api/status", "a first index that waits", |status| {
            status["daemon"]["ingest"]["run"]["state"] == "running"
        });
    };
    wait_for_an_agent(&home);
    assert_eq!(check(&home.db, Some(&home.record))["stores"], json!([]));

    home.db = moved(&home);
    wait_for_an_agent(&home);
    home.write_record(json!([{"name": "later", "sources": [{"kind": "claude-code"}]}]));
    succeeded(&home.serve_once(&[]));
    let report = check(&home.db, Some(&home.record));
    assert_eq!(report["stores"].as_array().unwrap().len(), 1);
    assert_eq!(report["stores"][0]["sessions"], 1);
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
    // No daemon rebuilds the archived index: it keeps the schema of its split.
    let archived = stage.join("rosetta.db.stores/.legacy/rosetta.db");
    on_another_schema(&archived);
    check(&db, record);
    fs::remove_file(archived).unwrap();
    refused(run(&db, record, None), "missing History projection");
}

#[test]
fn refuses_live_writer_and_does_not_claim_an_unrelated_sibling() {
    let temp = fixture_dir();
    let root = temp.path();
    let db = root.join("rosetta.db");
    fs::write(root.join("profile.json"), "private").unwrap();
    let empty = check(&db, None);
    assert_eq!(empty["entries"], json!([]));
    assert_eq!(empty["files"], 0);
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);
    let busy_with = |lock: PathBuf| {
        let lock = rusqlite::Connection::open(lock).unwrap();
        lock.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE;")
            .unwrap();
        refused(run(&db, None, None), "busy");
    };
    busy_with(root.join("rosetta.db.lock"));
    assert_eq!(check(&db, None), empty);
    let stores = root.join("rosetta.db.stores");
    fs::create_dir_all(stores.join("profile")).unwrap();
    busy_with(stores.join("profile/store.db.lock"));
    fs::write(stores.join("profile/split-started"), b"").unwrap();
    refused(run(&db, None, None), "split");
}

#[test]
fn never_repairs_partial_or_replaced_history_layouts() {
    let temp = fixture_dir();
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
        let alias = root.join("alias");
        std::os::unix::fs::symlink(root, &alias).unwrap();
        refused(run(&alias.join("rosetta.db"), None, None), "link");
        std::os::unix::fs::symlink(root, root.join("rosetta.db.stores")).unwrap();
        refused(run(&db, None, None), "link");
    }
}
