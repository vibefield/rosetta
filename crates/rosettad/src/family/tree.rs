//! Only History-owned paths may leave a mixed profile. Keep a deterministic,
//! logical inventory and reject unstable or unrepresentable entries.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, Metadata};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use super::Result;
use crate::ingestion_control::ClosedReceipt;
use crate::stores::paths::{LegacyPaths, is_store_name};

#[derive(Debug, PartialEq)]
struct Entry {
    file: bool,
    bytes: u64,
    changed: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl Entry {
    fn inspect(meta: &Metadata, root: &Metadata) -> Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(unix)]
        if meta.dev() != root.dev() {
            return Err("nested History volume".into());
        }
        #[cfg(not(unix))]
        let _ = root;
        real_entry(meta)?;
        Ok(Self {
            file: meta.is_file(),
            bytes: meta.len(),
            changed: meta.modified()?,
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }
}

fn real_entry(meta: &Metadata) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err("History path has a reparse point".into());
        }
    }
    if !meta.is_file() && !meta.is_dir() {
        return Err("History path contains a link or special entry".into());
    }
    Ok(())
}

pub(super) fn check_parent(path: &Path) -> Result<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err("History verification requires absolute paths without parent traversal".into());
    }
    for dir in path.ancestors().skip(1) {
        let meta = dir.symlink_metadata()?;
        real_entry(&meta)?;
        if !meta.is_dir() {
            return Err("History requires real parent directories".into());
        }
    }
    Ok(())
}

pub(super) fn checked_bytes(path: &Path, max: u64) -> Result<Vec<u8>> {
    let meta = path.symlink_metadata()?;
    real_entry(&meta)?;
    if !meta.is_file() || meta.len() > max {
        return Err("invalid or oversized History metadata".into());
    }
    Ok(fs::read(path)?)
}

pub(super) fn name(path: &Path) -> Result<&str> {
    Ok(path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("invalid History entry name")?)
}

#[derive(Debug, PartialEq)]
pub(super) struct Tree {
    pub(super) top: BTreeSet<String>,
    pub(super) store_names: BTreeSet<String>,
    entries: BTreeMap<String, Entry>,
    locks: BTreeSet<String>,
    root: PathBuf,
}

impl Tree {
    pub(super) fn scan(db: &Path) -> Result<Self> {
        check_parent(db)?;
        let parent = db.parent().ok_or("database path needs a parent")?;
        let root = parent.symlink_metadata()?;
        let ledger = db.with_extension("ledger");
        let mut allowed = LegacyPaths::of(db, &ledger)
            .moves
            .into_iter()
            .map(|(src, _)| src)
            .collect::<BTreeSet<_>>();
        let stores = crate::stores::paths::stores_root(db);
        allowed.insert(stores.clone());
        allowed.insert(parent.join(crate::recovery::RECOVERY_ROOT));
        let mut tree = Tree {
            top: BTreeSet::new(),
            store_names: BTreeSet::new(),
            entries: BTreeMap::new(),
            locks: BTreeSet::new(),
            root: parent.to_owned(),
        };
        let db_name = name(db)?;
        let ledger_name = name(&ledger)?;
        let home_lock = crate::sidecar(db, ".lock");
        for entry in fs::read_dir(parent)? {
            let path = entry?.path();
            if !allowed.contains(&path) && path != home_lock {
                let file_name = path.file_name().unwrap_or_default().to_string_lossy();
                if file_name.starts_with(&format!("{db_name}.lock-")) {
                    return Err("History is busy or has an unprocessed lock journal".into());
                }
                if file_name.starts_with(db_name) || file_name.starts_with(ledger_name) {
                    return Err("unknown or pending History recovery entry".into());
                }
                continue;
            }
            let key = name(&path)?.to_string();
            if path == home_lock {
                tree.locks.insert(key.clone());
            } else {
                tree.top.insert(key.clone());
            }
            tree.walk(&root, &path, &key, &stores, 1)?;
        }
        Ok(tree)
    }

    fn walk(
        &mut self,
        root: &Metadata,
        path: &Path,
        key: &str,
        stores: &Path,
        depth: usize,
    ) -> Result<()> {
        if depth > 128
            || name(path)?
                .chars()
                .any(|c| c.is_control() || c == '\\' || c == ':')
        {
            return Err("unsupported History entry".into());
        }
        let info = Entry::inspect(&path.symlink_metadata()?, root)?;
        if depth == 3 && name(path)?.starts_with("store.db.lock-") {
            return Err("History is busy or has an unprocessed lock journal".into());
        }
        if path == stores && info.file {
            return Err("stores root is not a directory".into());
        }
        if path.parent() == Some(stores) {
            let store = name(path)?;
            if !info.file && is_store_name(store) {
                self.store_names.insert(store.to_owned());
                self.locks.insert(format!("{key}/store.db.lock"));
            } else if !((!info.file && store == ".legacy")
                || (info.file && store == crate::stores::split::SPLIT_FILE))
            {
                return Err("unrecognized store or interrupted store operation".into());
            }
        }
        if !info.file {
            if self.locks.contains(key) {
                return Err("invalid projection lock".into());
            }
            for child in fs::read_dir(path)? {
                let child = child?.path();
                self.walk(
                    root,
                    &child,
                    &format!("{key}/{}", name(&child)?),
                    stores,
                    depth + 1,
                )?;
            }
        }
        self.entries.insert(key.to_owned(), info);
        Ok(())
    }

    pub(super) fn present(&self, path: &Path) -> bool {
        path.strip_prefix(&self.root)
            .ok()
            .and_then(|p| p.to_str())
            .is_some_and(|p| self.entries.contains_key(&p.replace('\\', "/")))
    }

    pub(super) fn hash(
        &self,
        receipts: &[ClosedReceipt],
        enrollment: Option<&[u8]>,
    ) -> Result<Digests> {
        let mut exact = blake3::Hasher::new_derive_key("rosettad closed family v1");
        match enrollment {
            Some(bytes) => exact.update(blake3::hash(bytes).as_bytes()),
            None => exact.update(&[0; 32]),
        };
        let mut content = exact.clone();
        let mut files = 0_u64;
        let mut bytes = 0_u64;
        let records = receipts
            .iter()
            .map(|r| (&r.path, r))
            .collect::<BTreeMap<_, _>>();
        for (key, entry) in &self.entries {
            if self.locks.contains(key) {
                continue;
            }
            for hash in [&mut exact, &mut content] {
                hash.update(&[u8::from(entry.file)]);
                hash.update(&(key.len() as u64).to_le_bytes());
                hash.update(key.as_bytes());
            }
            if !entry.file {
                continue;
            }
            let path = self.root.join(key);
            let mut hash = blake3::Hasher::new();
            hash.update_reader(File::open(&path)?)?;
            let hash = hash.finalize();
            files += 1;
            bytes = bytes
                .checked_add(entry.bytes)
                .ok_or("History family too large")?;
            exact.update(hash.as_bytes());
            match records.get(&path) {
                Some(receipt) => content.update(blake3::hash(&receipt.normalized()?).as_bytes()),
                None => content.update(hash.as_bytes()),
            };
        }
        Ok(Digests {
            digest: exact.finalize().to_hex().to_string(),
            content_digest: content.finalize().to_hex().to_string(),
            files,
            bytes,
        })
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Digests {
    pub(super) digest: String,
    pub(super) content_digest: String,
    files: u64,
    bytes: u64,
}
