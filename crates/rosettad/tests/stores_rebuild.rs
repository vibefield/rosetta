//! A store rebuilt alone from its own ledger: in a running daemon of several
//! stores when its projection is on another schema, and by
//! `rosettad rebuild --store` with the daemon down. The real binary over
//! ground-truth fixture trees; the store folders and the HTTP surface are
//! the witness.

mod support;

use std::path::Path;

use serde_json::json;
use support::ledger::{half_read, only_runtime, raw_records, torn};
use support::stores::{
    BASIC_SESSION, Home, TOOL_SESSION, append_picture_and_long_text, copy_tree,
    projection_messages, projection_native_sessions, store_members, succeeded, transcript,
};

fn every_store_live(stores: &serde_json::Value) -> bool {
    stores["stores"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["state"] == "live" && row["canonical_ready"] == true)
}

fn state_of(stores: &serde_json::Value, name: &str) -> String {
    stores["stores"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .map(|row| row["state"].as_str().unwrap_or_default().to_string())
        .unwrap_or_default()
}

fn schema_version(db: &Path) -> i64 {
    rusqlite::Connection::open(db)
        .unwrap()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap()
}

/// Every file of a store's raw ledger with its size, for a failure message.
fn ledger_files(folder: &Path) -> Vec<(String, u64)> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, u64)>) {
        for entry in std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
        {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, root, out);
            } else {
                let name = path.strip_prefix(root).unwrap().display().to_string();
                out.push((name, entry.metadata().map_or(0, |meta| meta.len())));
            }
        }
    }
    let root = folder.join("store.ledger");
    let mut out = Vec::new();
    walk(&root, &root, &mut out);
    out.sort();
    out
}

/// Every byte of a store's raw ledger, by file.
fn ledger_bytes(folder: &Path) -> u64 {
    fn walk(dir: &Path) -> u64 {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| {
                        let path = entry.path();
                        if path.is_dir() {
                            walk(&path)
                        } else {
                            entry.metadata().map_or(0, |meta| meta.len())
                        }
                    })
                    .sum()
            })
            .unwrap_or(0)
    }
    walk(&folder.join("store.ledger"))
}

/// `rosettad ledger verify --json` over a store's ledger: its totals.
fn ledger_totals(folder: &Path) -> serde_json::Value {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rosettad"))
        .args(["ledger", "verify", "--json", "--ledger"])
        .arg(folder.join("store.ledger"))
        .output()
        .unwrap();
    let stdout = succeeded(&output);
    let report: serde_json::Value = stdout
        .lines()
        .find_map(|line| serde_json::from_str(line).ok())
        .unwrap_or_default();
    json!({ "total": report["total"], "sourceSetDigest": report["sourceSetDigest"] })
}

/// `rosettad rebuild --store NAME` over this home's record.
fn rebuild_store(home: &Home, name: &str) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_rosettad"))
        .arg("rebuild")
        .args(["--db", home.db.to_str().unwrap()])
        .args(["--home", home.home.to_str().unwrap()])
        .args(["--enroll", home.record.to_str().unwrap()])
        .args(["--store", name])
        .output()
        .unwrap()
}

/// A store whose projection is on another schema is rebuilt from its own
/// ledger by its engine, in the daemon's build turn, while the other store
/// serves: the daemon binds without it (it lists `rebuilding`, never
/// `failed`), it joins once rebuilt with the sessions it held, and its
/// projection is on this build's schema.
#[test]
fn a_store_on_another_schema_rebuilds_alone_while_the_other_serves() {
    let home = Home::new();
    let root = home.root("other", &["tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code" }] },
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": root }] },
    ]));
    succeeded(&home.serve_once(&[]));
    let beta_db = home.store("beta").join("store.db");
    let held = projection_native_sessions(&beta_db);
    assert_eq!(held, [TOOL_SESSION]);
    let current = schema_version(&beta_db);
    rusqlite::Connection::open(&beta_db)
        .unwrap()
        .pragma_update(None, "user_version", current - 1)
        .unwrap();

    let mut daemon = home.spawn(&[]);
    let mut seen = Vec::new();
    let stores = daemon.wait_for("/api/stores", "both stores live", |stores| {
        seen.push((state_of(stores, "alpha"), state_of(stores, "beta")));
        every_store_live(stores)
    });
    // The other store serves from the first answer on; the rebuilt one is
    // listed rebuilding (or starting, before its engine said so) until it
    // joins, and never failed.
    assert_eq!(seen[0].0, "live", "{seen:?}");
    assert!(
        seen.iter()
            .all(|(_, beta)| ["rebuilding", "starting", "live"].contains(&beta.as_str())),
        "{seen:?}"
    );
    assert_eq!(
        stores["stores"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "beta")
            .unwrap()["sessions"],
        1,
        "{stores}"
    );
    let listed = daemon.get("/api/sessions");
    let natives: Vec<&str> = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["native_session_id"].as_str().unwrap())
        .collect();
    assert!(natives.contains(&TOOL_SESSION), "{listed}");
    assert!(natives.contains(&BASIC_SESSION), "{listed}");
    let rebuilt: Vec<String> = daemon
        .stdout()
        .into_iter()
        .filter(|line| line.starts_with("milestone: store-rebuilt "))
        .collect();
    assert_eq!(rebuilt.len(), 1, "{rebuilt:?}");
    assert!(rebuilt[0].ends_with(" store=beta"), "{rebuilt:?}");
    drop(daemon);

    assert_eq!(schema_version(&beta_db), current);
    assert_eq!(projection_native_sessions(&beta_db), held);
}

/// A rebuild writes each source's cursor as the build that read it would
/// have, its file's native tail included, so the start after it reads no
/// source again: the store's ledger keeps its bytes and `ledger verify`
/// counts the same raw records (a warm start of the store as built is the
/// control). Without the tail the start read every source from its first
/// byte and wrote each record to the ledger a second time.
#[test]
fn the_start_after_a_rebuild_reads_no_source_again() {
    let home = Home::new();
    let root = home.root("other", &["tool-use"]);
    home.write_record(json!([
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": root }] },
    ]));
    succeeded(&home.serve_once(&[]));
    succeeded(&home.serve_once(&[]));
    let folder = home.store("beta");
    let files = ledger_files(&folder);
    let totals = ledger_totals(&folder);
    assert!(ledger_bytes(&folder) > 0);
    succeeded(&home.serve_once(&[]));
    assert_eq!(
        ledger_files(&folder),
        files,
        "a warm start wrote to the ledger"
    );

    let db = folder.join("store.db");
    let current = schema_version(&db);
    rusqlite::Connection::open(&db)
        .unwrap()
        .pragma_update(None, "user_version", current - 1)
        .unwrap();
    succeeded(&home.serve_once(&[]));
    assert_eq!(schema_version(&db), current);
    assert_eq!(
        ledger_files(&folder),
        files,
        "the start after the rebuild read a source again; ledger before {totals}, after {}",
        ledger_totals(&folder)
    );
    assert_eq!(ledger_totals(&folder), totals);
    // And the start after that one: the tail the rebuild gave holds.
    succeeded(&home.serve_once(&[]));
    assert_eq!(ledger_files(&folder), files);
}

/// A rebuild gives a source its file's tail only where the file still holds
/// what the ledger replayed. A transcript that grew is resumed where the
/// ledger ends, so the start after the rebuild writes only its new record; a
/// transcript that is gone keeps the cursor the replay wrote, and its session
/// stays, read from the ledger.
#[test]
fn after_a_rebuild_a_grown_source_is_read_from_its_end_and_a_gone_one_stays() {
    let home = Home::new();
    let root = home.root("other", &["basic-chat", "tool-use"]);
    home.write_record(json!([
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": root }] },
    ]));
    succeeded(&home.serve_once(&[]));
    succeeded(&home.serve_once(&[]));
    let folder = home.store("beta");
    let before = ledger_totals(&folder);
    let raw = |totals: &serde_json::Value| totals["total"]["rawRecords"].as_u64().unwrap();

    let db = folder.join("store.db");
    let current = schema_version(&db);
    rusqlite::Connection::open(&db)
        .unwrap()
        .pragma_update(None, "user_version", current - 1)
        .unwrap();
    // Moved out of the root, not removed: the agent no longer has it.
    let gone = transcript(&root, BASIC_SESSION);
    std::fs::rename(&gone, home.path().join("moved-away.jsonl")).unwrap();
    append_picture_and_long_text(&transcript(&root, TOOL_SESSION));
    succeeded(&home.serve_once(&[]));
    assert_eq!(schema_version(&db), current);

    let after = ledger_totals(&folder);
    assert_eq!(
        raw(&after),
        raw(&before) + 1,
        "before {before}, after {after}"
    );
    let mut both = vec![BASIC_SESSION, TOOL_SESSION];
    both.sort_unstable();
    assert_eq!(projection_native_sessions(&db), both);
    let files = ledger_files(&folder);
    succeeded(&home.serve_once(&[]));
    assert_eq!(ledger_files(&folder), files);
}

/// Codex's `basic-chat` fixture: the folder its own root holds.
fn codex_fixture() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../groundtruth/codex/fixtures/0.149.1/basic-chat/codex-home")
}

/// The one rollout file under `dir`, at any depth.
fn rollout(dir: &Path) -> Option<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .find_map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                rollout(&path)
            } else {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("rollout-")
                    .then_some(path)
            }
        })
}

/// A Codex rollout is opened where the adapter keeps it: the file of its
/// logical path (`sessions/YYYY/MM/DD/rollout-….jsonl`) may sit under
/// `archived_sessions/`. A rebuild gives its cursor the tail of the file
/// the pass reads, wherever it sits, so the start after the rebuild reads
/// no rollout again, archived or not.
#[test]
fn the_start_after_a_rebuild_reads_no_codex_rollout_again_where_it_is_kept() {
    for archived in [false, true] {
        let home = Home::new();
        let root = home.path().join("roots/codex");
        copy_tree(&codex_fixture(), &root);
        if archived {
            let file = rollout(&root.join("sessions")).unwrap();
            let folder = root.join("archived_sessions");
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::rename(&file, folder.join(file.file_name().unwrap())).unwrap();
        }
        home.write_record(json!([
            { "name": "beta", "sources": [{ "kind": "codex", "root": root }] },
        ]));
        succeeded(&home.serve_once(&[]));
        succeeded(&home.serve_once(&[]));
        let folder = home.store("beta");
        let files = ledger_files(&folder);
        let totals = ledger_totals(&folder);
        assert!(
            totals["total"]["rawRecords"].as_u64().unwrap() > 0,
            "archived {archived}: {totals}"
        );

        let db = folder.join("store.db");
        let current = schema_version(&db);
        rusqlite::Connection::open(&db)
            .unwrap()
            .pragma_update(None, "user_version", current - 1)
            .unwrap();
        succeeded(&home.serve_once(&[]));
        assert_eq!(schema_version(&db), current);
        assert_eq!(
            ledger_totals(&folder),
            totals,
            "archived {archived}: the start after the rebuild read the rollout again"
        );
        assert_eq!(ledger_files(&folder), files, "archived {archived}");
    }
}

/// A record the adapter cannot read is in the ledger for good. Codex writes
/// one: a tool's output that names no call. Refusing it would keep the store
/// closed at every start, so its rebuild goes past it, as its first build did.
#[test]
fn a_store_with_a_record_no_reader_understands_rebuilds() {
    let home = Home::new();
    let root = home.path().join("roots/codex");
    copy_tree(&codex_fixture(), &root);
    let file = rollout(&root).unwrap();
    let mut text = std::fs::read_to_string(&file).unwrap();
    let unread = json!({
        "timestamp": "2026-12-12T18:07:34.000Z",
        "type": "response_item",
        "payload": { "type": "function_call_output", "id": "fco_1", "name": "wait", "output": "done" },
    });
    text.push_str(&format!("{unread}\n"));
    std::fs::write(&file, text).unwrap();
    home.write_record(json!([
        { "name": "beta", "sources": [{ "kind": "codex", "root": root }] },
    ]));
    succeeded(&home.serve_once(&[]));
    let db = home.store("beta").join("store.db");
    let held = projection_native_sessions(&db);
    assert_eq!(held.len(), 1);

    let current = schema_version(&db);
    rusqlite::Connection::open(&db)
        .unwrap()
        .pragma_update(None, "user_version", current - 1)
        .unwrap();
    succeeded(&home.serve_once(&[]));
    assert_eq!(schema_version(&db), current);
    assert_eq!(projection_native_sessions(&db), held);
}

/// A store of two sessions, `BASIC_SESSION` and `TOOL_SESSION`, built whole:
/// the agent's root and the store's folder.
fn two_sessions(home: &Home) -> (std::path::PathBuf, std::path::PathBuf) {
    let root = home.root("other", &["basic-chat", "tool-use"]);
    home.write_record(json!([
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": root }] },
    ]));
    succeeded(&home.serve_once(&[]));
    (root, home.store("beta"))
}

/// Start the daemon on a store whose projection is another version's: it
/// rebuilds the store, then reads what its files hold beyond the ledger.
fn start_after_an_update(home: &Home, folder: &Path) {
    let db = folder.join("store.db");
    let current = schema_version(&db);
    rusqlite::Connection::open(&db)
        .unwrap()
        .pragma_update(None, "user_version", current - 1)
        .unwrap();
    succeeded(&home.serve_once(&[]));
    assert_eq!(schema_version(&db), current);
}

/// A daemon that quit while it read a file for the first time leaves records
/// with no seal. The rebuild shows nothing of them, and the start after it
/// reads the file from its first byte.
#[test]
fn a_store_with_a_source_still_being_read_rebuilds_and_then_reads_it() {
    let home = Home::new();
    let (_, folder) = two_sessions(&home);
    let db = folder.join("store.db");
    let whole = projection_messages(&db);
    half_read(&only_runtime(&folder.join("store.ledger")), TOOL_SESSION);

    let mut read = whole.clone();
    read.retain(|(session, _)| session == BASIC_SESSION);
    assert!(!read.is_empty() && read.len() < whole.len());
    let said = succeeded(&rebuild_store(&home, "beta"));
    assert!(
        said.contains("tolerated interrupted first reads (unsealed_sources=1)"),
        "{said}"
    );
    assert_eq!(projection_messages(&db), read);

    start_after_an_update(&home, &folder);
    assert_eq!(projection_messages(&db), whole);
}

/// A kill can cut the ledger's last record. The rebuild replays every record
/// before it, and the start after it reads on from the last whole one: only
/// the cut record is read again.
#[test]
fn a_store_with_a_torn_ledger_rebuilds_and_reads_on_from_its_last_whole_record() {
    let home = Home::new();
    let (root, folder) = two_sessions(&home);
    let db = folder.join("store.db");
    let mut whole = projection_messages(&db);
    let end = 1 + whole
        .iter()
        .rposition(|(session, _)| session == TOOL_SESSION)
        .unwrap();
    whole.splice(
        end..end,
        ["written whole", "cut short"].map(|text| (TOOL_SESSION.into(), Some(text.into()))),
    );
    let ledger = only_runtime(&folder.join("store.ledger"));
    torn(&ledger, &transcript(&root, TOOL_SESSION));
    let held = raw_records(&ledger, TOOL_SESSION).len();

    start_after_an_update(&home, &folder);
    assert_eq!(projection_messages(&db), whole);
    assert_eq!(raw_records(&ledger, TOOL_SESSION).len(), held + 1);
}

/// A rebuild that was killed leaves the file it built in, as large as the
/// store. The next one clears it, whatever its name ends in, and nothing else.
#[test]
fn a_rebuild_clears_what_a_killed_one_left() {
    let home = Home::new();
    let (_, folder) = two_sessions(&home);
    let ends = [".sqlite", ".sqlite-wal", ".sqlite-shm"];
    let left = ends.map(|end| folder.join(format!(".rosetta-rebuild-0a1B2c{end}")));
    let other = folder.join("rosetta-rebuild-notes.sqlite");
    for path in left.iter().chain([&other]) {
        std::fs::write(path, "half a store").unwrap();
    }

    start_after_an_update(&home, &folder);
    assert_eq!(left.each_ref().map(|path| path.exists()), [false; 3]);
    assert!(other.exists());
}

/// The ledger can be the only copy: the agent's files are gone, and one was
/// still being read. The store opens with everything else in it, and the
/// ledger keeps what was read of that one.
#[test]
fn a_store_whose_files_are_gone_opens_with_everything_its_ledger_holds_whole() {
    let home = Home::new();
    let (root, folder) = two_sessions(&home);
    let db = folder.join("store.db");
    let ledger = only_runtime(&folder.join("store.ledger"));
    let mut read = projection_messages(&db);
    read.retain(|(session, _)| session == BASIC_SESSION);
    assert!(!read.is_empty());
    half_read(&ledger, TOOL_SESSION);
    for session in [BASIC_SESSION, TOOL_SESSION] {
        std::fs::rename(transcript(&root, session), home.path().join(session)).unwrap();
    }

    start_after_an_update(&home, &folder);
    assert_eq!(projection_messages(&db), read);
    assert_eq!(raw_records(&ledger, TOOL_SESSION).len(), 1);
}

/// The tail a rebuild gives a cursor only saves a read: a file it cannot open
/// keeps the cursor the replay wrote, and refuses nothing.
#[cfg(unix)]
#[test]
fn a_store_with_a_file_it_cannot_open_rebuilds() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    let (root, folder) = two_sessions(&home);
    let db = folder.join("store.db");
    let whole = projection_messages(&db);
    let closed = std::fs::Permissions::from_mode(0o000);
    std::fs::set_permissions(transcript(&root, TOOL_SESSION), closed).unwrap();

    succeeded(&rebuild_store(&home, "beta"));
    assert_eq!(projection_messages(&db), whole);
}

/// With the daemon down, `rosettad rebuild --store` rebuilds one store from
/// its ledger. A session another store now takes and holds has moved: it is
/// not read back into the store that gave it up. The other store is left as
/// it was.
#[test]
fn a_session_that_moved_to_another_store_does_not_return_after_a_rebuild() {
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code", "root": root }] },
    ]));
    succeeded(&home.serve_once(&[]));
    let alpha_db = home.store("alpha").join("store.db");
    let mut both = vec![BASIC_SESSION, TOOL_SESSION];
    both.sort_unstable();
    assert_eq!(projection_native_sessions(&alpha_db), both);

    // beta, first in the record, now takes the same root whole: both
    // sessions are beta's, and beta reads and holds them.
    home.write_record(json!([
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": root }] },
        { "name": "alpha", "sources": [{ "kind": "claude-code", "root": root }] },
    ]));
    succeeded(&home.serve_once(&[]));
    let beta_db = home.store("beta").join("store.db");
    assert_eq!(projection_native_sessions(&beta_db), both);
    let beta_before = std::fs::read(&beta_db).unwrap();

    let output = rebuild_store(&home, "alpha");
    let stdout = succeeded(&output);
    assert!(
        stdout.contains("alpha: rebuilt from 1 runtime ledgers, 0 sessions; 2 given up"),
        "{stdout}"
    );
    assert!(projection_native_sessions(&alpha_db).is_empty());
    assert_eq!(std::fs::read(&beta_db).unwrap(), beta_before);
    // A start after it keeps alpha as the rebuild left it.
    succeeded(&home.serve_once(&[]));
    assert!(projection_native_sessions(&alpha_db).is_empty());
}

/// Nothing is purged without a move: a session no store takes any more stays
/// in the store that holds it, through a rebuild too.
#[test]
fn a_session_no_store_takes_stays_through_a_rebuild() {
    let home = Home::new();
    let first = home.root("first", &["basic-chat"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code", "root": first }] },
    ]));
    succeeded(&home.serve_once(&[]));
    let other = home.root("other", &["tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code", "root": other }] },
    ]));
    succeeded(&home.serve_once(&[]));
    let alpha_db = home.store("alpha").join("store.db");
    let mut both = vec![BASIC_SESSION, TOOL_SESSION];
    both.sort_unstable();
    assert_eq!(projection_native_sessions(&alpha_db), both);

    let stdout = succeeded(&rebuild_store(&home, "alpha"));
    assert!(stdout.contains("2 sessions; 0 given up"), "{stdout}");
    assert_eq!(projection_native_sessions(&alpha_db), both);
}

/// The flag is a record of stores' alone, and names one of its stores.
#[test]
fn rebuild_store_refuses_what_it_cannot_rebuild() {
    let home = Home::new();
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code" }] },
    ]));
    let output = rebuild_store(&home, "gamma");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("names no store \"gamma\""),
        "{output:?}"
    );
    std::fs::write(
        &home.record,
        serde_json::to_vec(&json!({ "format": 1, "enabled_kinds": ["claude-code"] })).unwrap(),
    )
    .unwrap();
    let output = rebuild_store(&home, "alpha");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("not a record of stores"),
        "{output:?}"
    );
}

/// A store that holds sessions and whose ledger is not there is not rebuilt:
/// an empty projection would replace the only copy of what it held. The
/// offline rebuild refuses and exits non-zero; the daemon lists the store
/// `failed` with the refusal, goes on serving the other store, and the
/// projection keeps every session.
#[test]
fn a_store_with_no_ledger_keeps_its_projection_and_reads_failed() {
    let home = Home::new();
    let root = home.root("other", &["tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code" }] },
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": root }] },
    ]));
    succeeded(&home.serve_once(&[]));
    let folder = home.store("beta");
    let db = folder.join("store.db");
    assert_eq!(projection_native_sessions(&db), [TOOL_SESSION]);
    // The store's ledger is gone, and so is the agent's own file.
    std::fs::rename(
        folder.join("store.ledger"),
        home.path().join("ledger-aside"),
    )
    .unwrap();
    std::fs::rename(&root, home.path().join("root-aside")).unwrap();
    let current = schema_version(&db);
    rusqlite::Connection::open(&db)
        .unwrap()
        .pragma_update(None, "user_version", current - 1)
        .unwrap();

    let output = rebuild_store(&home, "beta");
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no ledger at"),
        "{output:?}"
    );
    assert_eq!(projection_native_sessions(&db), [TOOL_SESSION]);

    let daemon = home.spawn(&[]);
    let stores = daemon.wait_for("/api/stores", "beta failed, alpha live", |stores| {
        state_of(stores, "beta") == "failed" && state_of(stores, "alpha") == "live"
    });
    let beta = stores["stores"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "beta")
        .unwrap();
    assert!(
        beta["error"]
            .as_str()
            .is_some_and(|error| error.contains("no ledger at")),
        "{stores}"
    );
    let listed = daemon.get("/api/sessions");
    let natives: Vec<&str> = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["native_session_id"].as_str().unwrap())
        .collect();
    assert_eq!(natives, [BASIC_SESSION], "{listed}");
    drop(daemon);
    assert_eq!(projection_native_sessions(&db), [TOOL_SESSION]);
    assert_eq!(schema_version(&db), current - 1);

    // A runtime ledger that holds no entry is no ledger to rebuild from.
    std::fs::rename(
        home.path().join("ledger-aside"),
        folder.join("store.ledger"),
    )
    .unwrap();
    for runtime in std::fs::read_dir(folder.join("store.ledger")).unwrap() {
        let runtime = runtime.unwrap().path();
        if !runtime.is_dir() {
            continue;
        }
        for file in std::fs::read_dir(&runtime).unwrap() {
            let file = file.unwrap().path();
            let segment = file
                .file_name()
                .is_some_and(|name| name.to_string_lossy().contains(".rledger"));
            if segment {
                std::fs::rename(&file, home.path().join(file.file_name().unwrap())).unwrap();
            }
        }
    }
    let output = rebuild_store(&home, "beta");
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(projection_native_sessions(&db), [TOOL_SESSION]);
}

/// A session is given up only once the store that takes it holds it listed
/// and published. One it holds only as pending (its read not finished) is not
/// a copy yet, so the rebuild purges nothing and the session stays.
#[test]
fn a_session_the_other_store_holds_only_pending_is_not_given_up() {
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code", "root": root }] },
    ]));
    succeeded(&home.serve_once(&[]));
    home.write_record(json!([
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": root }] },
        { "name": "alpha", "sources": [{ "kind": "claude-code", "root": root }] },
    ]));
    succeeded(&home.serve_once(&[]));
    let alpha_db = home.store("alpha").join("store.db");
    let beta_db = home.store("beta").join("store.db");
    let changed = rusqlite::Connection::open(&beta_db)
        .unwrap()
        .execute(
            "UPDATE session SET stream_state = 'pending' WHERE native_session_id = ?1",
            [TOOL_SESSION],
        )
        .unwrap();
    assert_eq!(changed, 1);

    let stdout = succeeded(&rebuild_store(&home, "alpha"));
    assert!(stdout.contains("1 sessions; 1 given up"), "{stdout}");
    assert_eq!(projection_native_sessions(&alpha_db), [TOOL_SESSION]);
}

/// A store's rebuild leaves no member nothing names: neither one of a kind
/// the rows never named (a stray PDF, a video, a page) nor the picture and
/// the long text of a session the rebuild gave up to an earlier store. That
/// store holds its own copy of both.
#[test]
fn a_store_rebuilt_alone_keeps_no_member_nothing_names() {
    let home = Home::new();
    let root = home.root("both", &["basic-chat", "tool-use"]);
    append_picture_and_long_text(&transcript(&root, TOOL_SESSION));
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code", "root": root }] },
    ]));
    succeeded(&home.serve_once(&[]));
    let moving = store_members(&home.store("alpha"));
    assert!(
        moving.iter().any(|name| name.ends_with(".png"))
            && moving.iter().any(|name| name.ends_with(".txt")),
        "the session's members: {moving:?}"
    );
    let assets = home.store("alpha").join("store.db.assets");
    let strays: Vec<String> = ["pdf", "mp4", "html", "json", "txt"]
        .iter()
        .enumerate()
        .map(|(at, extension)| format!("{}.{extension}", at.to_string().repeat(64)))
        .collect();
    for name in &strays {
        std::fs::write(assets.join(name), b"left behind").unwrap();
    }

    // beta, first in the record, now takes the session with the members.
    home.write_record(json!([
        { "name": "beta", "sources": [
            { "kind": "claude-code", "root": root, "include": { "sessions": [TOOL_SESSION] } },
        ] },
        { "name": "alpha", "sources": [{ "kind": "claude-code", "root": root }] },
    ]));
    succeeded(&home.serve_once(&[]));
    assert_eq!(store_members(&home.store("beta")), moving);

    let output = rebuild_store(&home, "alpha");
    let stdout = succeeded(&output);
    assert!(stdout.contains("1 given up"), "{stdout}");
    let left = store_members(&home.store("alpha"));
    for name in moving.iter().chain(&strays) {
        assert!(
            !left.contains(name),
            "{name} is left in the rebuilt store: {left:?}"
        );
    }
    assert_eq!(
        projection_native_sessions(&home.store("alpha").join("store.db")),
        [BASIC_SESSION]
    );
    assert_eq!(store_members(&home.store("beta")), moving);
}
