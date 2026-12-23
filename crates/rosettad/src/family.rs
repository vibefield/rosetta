//! Private, offline handoff of a closed History family. No daemon boot,
//! discovery, schema migration, cleanup, network or parsing of live sources.
//! Only rebind-family can write, and only after an exact source digest match.

mod projection;
mod tree;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::ingestion_control::ClosedReceipt;
use crate::stores::{
    Record,
    paths::{self, LegacyPaths, StorePaths},
    split,
};
use serde::Serialize;
use tree::{Digests, Tree, checked_bytes};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    version: u32,
    #[serde(flatten)]
    digests: Digests,
    entries: BTreeSet<String>,
    stores: Vec<projection::StoreReport>,
    archives: u64,
    receipts: usize,
    enrollment_format: Option<u32>,
}

struct Checkpoint {
    report: Report,
    controls: Vec<ClosedReceipt>,
}

pub(crate) fn run(args: &[String], rebind: bool) -> std::result::Result<(), String> {
    let mut db = None;
    let mut enroll = None;
    let mut expected = None;
    let mut json = false;
    let mut args = args.iter();
    while let Some(key) = args.next() {
        match key.as_str() {
            "--db" if db.is_none() => {
                db = Some(PathBuf::from(args.next().ok_or("missing --db value")?))
            }
            "--enroll" if enroll.is_none() => {
                enroll = Some(PathBuf::from(args.next().ok_or("missing --enroll value")?))
            }
            "--json" if !json => json = true,
            "--expect-digest" if rebind && expected.is_none() => {
                let hex = args.next().ok_or("missing digest")?;
                if hex.len() != 64
                    || !hex
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                {
                    return Err("expected a lowercase BLAKE3 digest".into());
                }
                expected = Some(hex.as_str());
            }
            _ => return Err("unexpected or repeated family verification argument".into()),
        }
    }
    if !json || rebind != expected.is_some() {
        return Err(
            "family verification needs --json and rebinding requires --expect-digest".into(),
        );
    }
    let db = db.ok_or("family verification needs --db PATH")?;
    let report = execute(&db, enroll.as_deref(), expected).map_err(|e| e.to_string())?;
    println!(
        "{}",
        serde_json::to_string(&report).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn execute(db: &Path, enroll: Option<&Path>, expected: Option<&str>) -> Result<Report> {
    if !tree::name(db)?.ends_with(".db") {
        return Err("expected a .db projection name".into());
    }
    let tree = Tree::scan(db)?;
    let mut fences = vec![projection::fence(db, &tree)?];
    for name in &tree.store_names {
        fences.push(projection::fence(&StorePaths::of(db, name).db, &tree)?);
    }
    let check = inspect(db, &tree, enroll, expected.is_some())?;
    let Some(source) = expected else {
        return Ok(check.report);
    };
    if check.report.digests.digest != source {
        return Err("staged History bytes do not match the source checkpoint".into());
    }
    for control in check.controls {
        control.rebind()?;
    }
    let rebound = inspect(db, &Tree::scan(db)?, enroll, false)?;
    if check.report.digests.content_digest != rebound.report.digests.content_digest {
        return Err("History evidence changed during receipt rebinding".into());
    }
    Ok(rebound.report)
}

fn read_record(path: Option<&Path>) -> Result<Option<Vec<u8>>> {
    path.map(|path| {
        tree::check_parent(path)?;
        checked_bytes(path, 64 * 1024 * 1024)
    })
    .transpose()
}

fn inspect(
    db: &Path,
    tree: &Tree,
    enroll: Option<&Path>,
    allow_rebind: bool,
) -> Result<Checkpoint> {
    let root = db.parent().ok_or("missing History directory")?;
    let enrollment = read_record(enroll)?;
    let record = match (enroll, &enrollment) {
        (Some(path), Some(bytes)) => Some(
            Record::parse_with_probes(
                std::str::from_utf8(bytes)?,
                path,
                &crate::registry(),
                &root.join(".offline"),
                false,
            )
            .map_err(|_| "invalid History enrollment")?,
        ),
        _ => None,
    };
    let record = record.as_ref();
    let mut stores = Vec::new();
    let mut controls = Vec::new();
    let stores_root = paths::stores_root(db);
    let ledger = split::legacy_ledger(db);
    let legacy = LegacyPaths::of(db, &ledger);
    let home = legacy.moves.iter().any(|(from, _)| tree.present(from));
    // With no agent to read, a daemon leaves only the control of a first
    // index that never began. A split takes nothing from that, and it stays.
    let control = crate::sidecar(db, ".ingestion.json");
    let begun = legacy
        .moves
        .iter()
        .any(|(from, _)| *from != control && tree.present(from));
    let named = tree.present(&stores_root);
    if begun && (named || record.is_some_and(|r| r.format == 2)) {
        return Err("finish the one-way History split on the original machine".into());
    }
    if named && record.is_some_and(|r| r.format == 1) {
        return Err("a format-1 record cannot activate a split History family".into());
    }
    let archives = if tree.present(&root.join(crate::recovery::RECOVERY_ROOT)) {
        crate::recovery::verify_archives(db, &ledger)
            .map_err(|_| "invalid History recovery archive")?
    } else {
        0
    };
    let mut active = Vec::new();
    if home {
        active.push((paths::HOME, StorePaths::home(db, ledger)));
    }
    let end = stores_root.join(split::SPLIT_FILE);
    let ended = tree.present(&end);
    if ended {
        let marker: serde_json::Value =
            serde_json::from_slice(&checked_bytes(&end, 8 * 1024 * 1024)?)?;
        if marker["format"] != 1
            || !marker["unassigned_sessions"].is_u64()
            || !marker["stores"].as_array().is_some_and(|s| {
                s.iter()
                    .all(|v| v.as_str().is_some_and(paths::is_store_name))
            })
        {
            return Err("invalid History split marker".into());
        }
    }
    if tree.present(&legacy.folder) {
        if !ended {
            return Err("incomplete History split".into());
        }
        let archived = legacy.folder.join(tree::name(db)?);
        let paths = StorePaths::home(&archived, split::legacy_ledger(&archived));
        // The archived control is historical evidence and never activated.
        stores.extend(projection::check(&paths, tree, record, paths::LEGACY)?);
    }
    for name in &tree.store_names {
        let store = StorePaths::of(db, name);
        let folder = store.folder.as_deref().ok_or("store folder missing")?;
        let started = tree.present(&folder.join("split-started"));
        let done = tree.present(&folder.join("split-done"));
        if (started && !done) || (done && !ended) {
            return Err("finish the interrupted store split first".into());
        }
        if record.is_some_and(|r| r.delete.contains(name)) {
            return Err("finish pending store deletion before relocation".into());
        }
        active.push((name.as_str(), store));
    }
    if let Some(r) = record
        && r.format == 2
        && r.stores.iter().any(|s| !tree.store_names.contains(&s.name))
    {
        return Err("an enrolled History store has no closed projection".into());
    }
    for (name, paths) in active {
        let store = projection::check(&paths, tree, record, name)?;
        if tree.present(&crate::sidecar(&paths.db, ".ingestion.json")) {
            controls.push(ClosedReceipt::check(
                &paths.db,
                &paths.ledger,
                allow_rebind,
            )?);
        }
        stores.extend(store);
    }
    let digests = tree.hash(&controls, enrollment.as_deref())?;
    if &Tree::scan(db)? != tree || read_record(enroll)? != enrollment {
        return Err("History changed during verification".into());
    }
    Ok(Checkpoint {
        report: Report {
            version: 1,
            digests,
            entries: tree.top.clone(),
            stores,
            archives,
            receipts: controls.len(),
            enrollment_format: record.map(|r| r.format),
        },
        controls,
    })
}
