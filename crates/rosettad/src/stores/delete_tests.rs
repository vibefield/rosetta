#[cfg(unix)]
use std::os::unix::fs::symlink as symlink_dir;
use std::sync::Arc;

use rosetta_server::{Hub, HubConfig, StoreControl};

use super::*;

// A directory junction exercises the Windows link boundary without
// requiring Developer Mode or an elevated symlink privilege.
#[cfg(windows)]
fn symlink_dir(target: &std::path::Path, link: std::path::PathBuf) -> std::io::Result<()> {
    let status = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command",
            "New-Item -ItemType Junction -Path $env:TEST_LINK -Target $env:TEST_TARGET -ErrorAction Stop | Out-Null"])
        .env("TEST_LINK", link)
        .env("TEST_TARGET", target)
        .status()?;
    if !status.success() {
        return Err(std::io::Error::other("creating test junction"));
    }
    Ok(())
}

/// A data root whose record (at `<home>/record.json`) is `stores` and
/// `delete`, with a folder under `<db>.stores` for each of `folders`.
struct Root {
    temp: tempfile::TempDir,
}

impl Root {
    fn new(folders: &[&str]) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = Self { temp };
        for name in folders {
            root.folder(name);
        }
        root
    }

    fn db(&self) -> std::path::PathBuf {
        self.temp.path().join("rosetta.db")
    }

    fn stores_root(&self) -> std::path::PathBuf {
        crate::stores::paths::stores_root(&self.db())
    }

    /// A store folder holding a file, as an engine leaves one.
    fn folder(&self, name: &str) -> std::path::PathBuf {
        let folder = self.stores_root().join(name);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("store.db"), b"projection").unwrap();
        folder
    }

    fn record(&self, stores: &[&str], delete: &[&str]) -> Record {
        let text = serde_json::json!({
            "format": 2,
            "stores": stores
                .iter()
                .map(|name| serde_json::json!({ "name": name, "sources": [] }))
                .collect::<Vec<_>>(),
            "delete": delete,
        })
        .to_string();
        let path = self.temp.path().join("record.json");
        std::fs::write(&path, &text).unwrap();
        crate::stores::parse(&text, &path, &crate::registry(), self.temp.path()).unwrap()
    }

    /// The daemon's controller over this root, running `record`.
    fn stores(&self, record: Record) -> Stores {
        let hub = Arc::new(Hub::new(HubConfig::default(), 1));
        Stores::new(&self.db(), record, hub).with_home(self.temp.path())
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.stores_root())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

#[test]
fn the_start_removes_a_store_named_in_delete_and_every_folder_a_delete_left() {
    let root = Root::new(&["alpha", "beta"]);
    // A daemon that died after its rename (step 5), and one that died part of
    // the way through the removal (step 6).
    root.folder(".deleting-gamma-17");
    let partial = root.folder(".deleting-delta-18");
    std::fs::remove_file(partial.join("store.db")).unwrap();
    let record = root.record(&["alpha"], &["beta"]);

    sweep_at_start(&root.stores_root(), &record).unwrap();

    assert_eq!(root.names(), ["alpha"]);
}

#[test]
fn the_start_never_follows_a_link_and_leaves_what_is_not_a_store_folder() {
    let root = Root::new(&["alpha"]);
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("keep"), b"keep").unwrap();
    symlink_dir(outside.path(), root.stores_root().join("beta")).unwrap();
    symlink_dir(
        outside.path(),
        root.stores_root().join(".deleting-gamma-17"),
    )
    .unwrap();
    std::fs::write(root.stores_root().join("delta"), b"a file").unwrap();
    let record = root.record(&["alpha"], &["beta", "delta", "missing"]);

    sweep_at_start(&root.stores_root(), &record).unwrap();

    assert_eq!(
        root.names(),
        [".deleting-gamma-17", "alpha", "beta", "delta"]
    );
    assert!(outside.path().join("keep").is_file());
}

#[test]
fn the_door_refuses_a_named_store_the_home_store_an_unknown_name_and_a_link() {
    let root = Root::new(&["alpha", "beta"]);
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("keep"), b"keep").unwrap();
    symlink_dir(outside.path(), root.stores_root().join("gamma")).unwrap();
    let stores = root.stores(root.record(&["alpha", "beta"], &[]));

    assert!(matches!(
        stores.delete("beta"),
        Err(ControlError::Conflict(line)) if line.contains("still named")
    ));
    assert!(matches!(
        stores.delete("_home"),
        Err(ControlError::Invalid(_))
    ));
    assert!(matches!(
        stores.delete("nope"),
        Err(ControlError::NotFound(_))
    ));
    assert!(matches!(
        stores.delete("../alpha"),
        Err(ControlError::NotFound(_))
    ));
    assert!(
        matches!(stores.delete("gamma"), Err(ControlError::Invalid(line)) if line.contains("symbolic link"))
    );
    assert_eq!(root.names(), ["alpha", "beta", "gamma"]);
    assert!(outside.path().join("keep").is_file());
}

#[test]
fn the_door_deletes_a_store_the_record_on_disk_no_longer_names() {
    let root = Root::new(&["alpha", "beta"]);
    // The daemon runs a record that names both; the record on disk now names
    // alpha alone.
    let stores = root.stores(root.record(&["alpha", "beta"], &[]));
    root.record(&["alpha"], &[]);

    let answer = stores.delete("beta").unwrap();

    assert_eq!(answer.deleted, "beta");
    assert_eq!(answer.sessions, 0);
    assert!(answer.removed);
    assert_eq!(root.names(), ["alpha"]);
    let listed: Vec<String> = stores
        .list()
        .stores
        .into_iter()
        .map(|row| row.name)
        .collect();
    assert_eq!(listed, ["alpha"]);
}

#[test]
fn an_unreadable_record_deletes_nothing() {
    let root = Root::new(&["alpha", "beta"]);
    let stores = root.stores(root.record(&["alpha"], &[]));
    std::fs::write(root.temp.path().join("record.json"), b"{ not json").unwrap();

    assert!(matches!(
        stores.delete("beta"),
        Err(ControlError::Conflict(_))
    ));
    assert_eq!(root.names(), ["alpha", "beta"]);
}
