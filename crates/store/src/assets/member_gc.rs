//! Reclaim every projection member nothing names any more: after a purge took
//! sessions out of a projection, after an atomic ledger rebuild, and after a
//! fresh or resumed RAM projection is installed, before its live runners
//! write. Run it only while no writer can commit a new reference: a writer
//! places a member before the commit that names it, so a sweep beside a
//! running writer could take a member its next commit names.
//!
//! A member is a file `<64 hex>.<ext>` of the asset root whose extension is one
//! of the member table's (`rosetta_core::assets::MEMBER_TYPES`): an image, a
//! video, a PDF, a canonical document, a text or an HTML page. It stays while
//! anything names it:
//! - a URL anywhere in `message.detail` or `message.tool_detail` (attachments,
//!   text members, a tool row's sent files once they are captured, rendition
//!   maps) or in `workflow_run.detail`;
//! - the captured page of an `html_artifact` row, by its digest (the routes
//!   that read a page find its member by digest);
//! - a URL inside a canonical document something above names, followed to
//!   every document it names in turn. A named document that is missing, is not
//!   a regular file, fails its content hash or is not JSON defers the WHOLE
//!   sweep: nothing is removed, so a document's own members are never taken
//!   for unnamed.
//!
//! A rendition cache `<64 hex>.image-v<N>-<variant>.webp` goes when its recipe
//! or variant is not this build's, or when no image member something names is
//! its base, as image GC decides (`image_gc.rs`).
//!
//! Nothing else in the root is touched: `.live-images-v1/`, tempfiles, and any
//! name of another shape. The raw ledger keeps every member's bytes, so a
//! rebuild or a replay writes a removed member again where a row names it.

use std::collections::BTreeSet;
use std::path::Path;

use rosetta_core::assets::{IMAGE_ASSET_URL_PREFIX, MEMBER_TYPES};
use rusqlite::Connection;

use super::image_refs::referenced_names;
use super::renditions::{image_base, is_current_cache_name, is_digest, parse_cache_name};
use crate::StoreError;

/// Remove the members and rendition caches of the projection at `projection`
/// that nothing in `conn` names, as the module says. Answers how many files
/// went. An error removes nothing.
pub fn prune_unreferenced_members(conn: &Connection, projection: &Path) -> Result<u64, StoreError> {
    let root = super::asset_root(projection);
    if !root.exists() {
        return Ok(0);
    }
    if !std::fs::symlink_metadata(&root)?.file_type().is_dir() {
        return Err(StoreError::AssetInvalid {
            message: "member root is not a regular directory".into(),
        });
    }
    let mut members = Vec::new();
    let mut stale = Vec::new();
    let mut current = Vec::new();
    for entry in std::fs::read_dir(&root)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if is_member_name(name) {
            members.push(name.to_owned());
        } else if parse_cache_name(name).is_some() {
            if is_current_cache_name(name) {
                current.push(name.to_owned());
            } else {
                stale.push(name.to_owned());
            }
        }
    }
    // Stale caches alone need no reference scan: no row makes one current.
    let mut doomed = stale;
    if !members.is_empty() || !current.is_empty() {
        let live = named_members(conn, &root)?;
        let bases: BTreeSet<&str> = live
            .iter()
            .filter_map(|name| image_base(name))
            .map(|(digest, _)| digest)
            .collect();
        let orphans: Vec<String> = current
            .into_iter()
            .filter(|name| {
                !parse_cache_name(name).is_some_and(|(digest, ..)| bases.contains(digest))
            })
            .collect();
        doomed.extend(members.into_iter().filter(|name| !live.contains(name)));
        doomed.extend(orphans);
    }
    for name in &doomed {
        std::fs::remove_file(root.join(name))?;
    }
    Ok(doomed.len() as u64)
}

/// Check every referenced canonical member of a closed projection. Logical
/// URLs never supply a path until the filename matches the member grammar.
/// The caller has already validated the tree and excluded symlinks.
pub fn verify_referenced_members(conn: &Connection, projection: &Path) -> Result<u64, StoreError> {
    let root = super::asset_root(projection);
    let live = named_members(conn, &root)?;
    let mut checked = 0;
    for name in live {
        // Some document links describe rendition caches or non-member URLs.
        if !is_member_name(&name) {
            continue;
        }
        let path = root.join(&name);
        if !path.symlink_metadata()?.is_file() {
            return Err(StoreError::AssetInvalid {
                message: "invalid canonical member".into(),
            });
        }
        let mut hash = blake3::Hasher::new();
        hash.update_reader(std::fs::File::open(path)?)?;
        if hash.finalize().to_hex().as_str() != &name[..64] {
            return Err(StoreError::AssetInvalid {
                message: "canonical member failed its content hash".into(),
            });
        }
        checked += 1;
    }
    Ok(checked)
}

/// Whether `name` is a member's: a digest, then one extension of the member
/// table, and nothing more.
fn is_member_name(name: &str) -> bool {
    name.split_once('.').is_some_and(|(digest, extension)| {
        is_digest(digest) && MEMBER_TYPES.iter().any(|(_, known)| *known == extension)
    })
}

/// Every member name the projection's rows name, and every name the canonical
/// documents among them name in turn. A named document that cannot be read
/// whole is an error, never "names nothing".
fn named_members(conn: &Connection, root: &Path) -> Result<BTreeSet<String>, StoreError> {
    let mut live = referenced_names(conn)?;
    live.extend(captured_pages(conn)?);
    let mut pending: Vec<String> = live
        .iter()
        .filter(|name| name.ends_with(".json"))
        .cloned()
        .collect();
    let mut visited = BTreeSet::new();
    while let Some(name) = pending.pop() {
        if !visited.insert(name.clone()) {
            continue;
        }
        let Some(digest) = name.strip_suffix(".json").filter(|value| is_digest(value)) else {
            continue;
        };
        let path = root.join(&name);
        if !std::fs::symlink_metadata(&path)?.file_type().is_file() {
            return Err(StoreError::AssetInvalid {
                message: "canonical document is not a regular member".into(),
            });
        }
        let bytes = std::fs::read(path)?;
        if blake3::hash(&bytes).to_hex().as_str() != digest {
            return Err(StoreError::AssetInvalid {
                message: "canonical document failed its content hash".into(),
            });
        }
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|error| StoreError::AssetInvalid {
                message: format!("invalid canonical document: {error}"),
            })?;
        collect_urls(&value, &mut live, &mut pending);
    }
    Ok(live)
}

/// The member of every captured page: `<digest>.html` from an `html_artifact`
/// row's `asset`, and the member its URL names when it names one.
fn captured_pages(conn: &Connection) -> Result<Vec<String>, StoreError> {
    let mut statement = conn.prepare(
        "SELECT json_extract(asset, '$.digest'), json_extract(asset, '$.url')
           FROM html_artifact WHERE asset IS NOT NULL",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
        ))
    })?;
    let mut names = Vec::new();
    for row in rows {
        let (digest, url) = row?;
        if let Some(digest) = digest.filter(|digest| is_digest(digest)) {
            names.push(format!("{digest}.html"));
        }
        if let Some(name) = url
            .as_deref()
            .and_then(|url| url.strip_prefix(IMAGE_ASSET_URL_PREFIX))
        {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

fn collect_urls(value: &serde_json::Value, live: &mut BTreeSet<String>, pending: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(object) => {
            if let Some(name) = object
                .get("url")
                .and_then(|url| url.as_str())
                .and_then(|url| url.strip_prefix(IMAGE_ASSET_URL_PREFIX))
                && live.insert(name.to_owned())
                && name.ends_with(".json")
            {
                pending.push(name.to_owned());
            }
            for value in object.values() {
                collect_urls(value, live, pending);
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                collect_urls(value, live, pending);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_check_follows_referenced_pages_and_rejects_corrupt_or_missing_members() {
        let temp = tempfile::tempdir().unwrap();
        let projection = temp.path().join("test.db");
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE html_artifact (asset TEXT);
            CREATE TABLE message (id INTEGER, detail TEXT, tool_detail TEXT);
            CREATE TABLE workflow_run (detail TEXT);",
        )
        .unwrap();
        let bytes = b"<!doctype html><title>Private</title>";
        let digest = blake3::hash(bytes).to_hex();
        let asset = serde_json::json!({"digest":digest.as_str()});
        db.execute("INSERT INTO html_artifact VALUES (?1)", [asset.to_string()])
            .unwrap();
        assert!(verify_referenced_members(&db, &projection).is_err());
        let root = super::super::asset_root(&projection);
        std::fs::create_dir(&root).unwrap();
        let page = root.join(format!("{digest}.html"));
        std::fs::write(&page, bytes).unwrap();
        assert_eq!(verify_referenced_members(&db, &projection).unwrap(), 1);
        std::fs::write(&page, b"corrupt").unwrap();
        assert!(verify_referenced_members(&db, &projection).is_err());
        assert_eq!(std::fs::read(page).unwrap(), b"corrupt");
    }

    #[test]
    fn a_member_name_is_a_digest_and_one_extension_of_the_table() {
        let digest = "a".repeat(64);
        for (_, extension) in MEMBER_TYPES {
            assert!(
                is_member_name(&format!("{digest}.{extension}")),
                "{extension}"
            );
        }
        for name in [
            format!("{digest}.image-v1-tile.webp"),
            format!("{digest}.webm"),
            format!("{digest}.txt.tmp"),
            format!("{}.txt", "A".repeat(64)),
            format!("{}.txt", "a".repeat(63)),
            ".rosetta-asset-in-flight".to_string(),
            digest.clone(),
        ] {
            assert!(!is_member_name(&name), "{name}");
        }
    }
}
