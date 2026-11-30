//! Where a store lives on disk, under the projection path `--db` names.
//!
//! A store named in the enrollment record is ONE folder, `<db>.stores/<name>/`:
//! its projection is `store.db` there and its raw ledger `store.ledger`. Every
//! other path of a store (its search sidecar, media members, lock, cold
//! control, staged ledger and recovery archive) is today's function of that
//! projection path, applied to [`StorePaths::db`]. Nothing else names a path
//! inside a store's folder, so deleting the folder deletes the store whole.
//!
//! A format-1 record is one store, `_home`, at today's paths
//! ([`StorePaths::home`]): nothing moves. When an index kept at today's paths
//! becomes stores, its set ([`LegacyPaths`]) is served read-only as `_legacy`
//! only WHILE the split runs, from today's paths; once every store is built
//! it is moved under `<db>.stores/.legacy/`, and after the move it is kept,
//! not served, until it is deleted.

use std::path::{Path, PathBuf};

/// The one store of a format-1 record, at today's paths.
pub(crate) const HOME: &str = "_home";
/// What an index kept at today's paths leaves once it became stores.
pub(crate) const LEGACY: &str = "_legacy";

/// The folder `_legacy` lives in, inside [`stores_root`].
const LEGACY_FOLDER: &str = ".legacy";
/// A store's projection, inside its folder.
const STORE_DB: &str = "store.db";
/// A store's raw ledger, inside its folder: the projection's name with the
/// extension `ledger`, as `rosettad` derives a ledger from `--db` today.
const STORE_LEDGER: &str = "store.ledger";
/// The head of the name a store's folder takes while it is being removed.
const DELETING: &str = ".deleting-";

/// The grammar of a store name the enrollment record may hold:
/// `^[a-z0-9][a-z0-9-]{0,62}$`. Names beginning `_` are rosetta's own.
pub(crate) fn is_store_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9')
        && bytes[1..]
            .iter()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

/// `<db>.stores`: the projection's file name with `.stores` appended.
pub(crate) fn stores_root(db: &Path) -> PathBuf {
    crate::sidecar(db, ".stores")
}

/// A store's projection and ledger, and its folder when it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StorePaths {
    /// `<db>.stores/<name>`; `None` for `_home`, which lives at today's paths.
    pub folder: Option<PathBuf>,
    pub db: PathBuf,
    pub ledger: PathBuf,
}

impl StorePaths {
    /// The paths of the store `name`, a name the record's grammar admits:
    /// `<db>.stores/<name>/store.db` and `<db>.stores/<name>/store.ledger`.
    pub fn of(db: &Path, name: &str) -> Self {
        debug_assert!(is_store_name(name), "not a store name: {name:?}");
        let folder = stores_root(db).join(name);
        Self {
            db: folder.join(STORE_DB),
            ledger: folder.join(STORE_LEDGER),
            folder: Some(folder),
        }
    }

    /// `_home`'s paths: today's projection and today's ledger, unmoved.
    // A daemon of one store names these paths by its own flags today; the
    // tests hold that they are today's.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn home(db: &Path, ledger: PathBuf) -> Self {
        Self {
            folder: None,
            db: db.to_path_buf(),
            ledger,
        }
    }
}

/// The name a store's folder is renamed to before it is removed:
/// `.deleting-<name>-<ms>`, `<ms>` the time of the rename in milliseconds.
/// `_legacy` keeps its own name here (`.deleting-_legacy-<ms>`).
pub(crate) fn deleting_name(name: &str, at_ms: u64) -> String {
    format!("{DELETING}{name}-{at_ms}")
}

/// The store and the time a `.deleting-<name>-<ms>` folder name carries, or
/// `None` for any other name.
pub(crate) fn deleting_of(file_name: &str) -> Option<(String, u64)> {
    let rest = file_name.strip_prefix(DELETING)?;
    let (name, at_ms) = rest.rsplit_once('-')?;
    if at_ms.is_empty() || !at_ms.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if !(is_store_name(name) || name == LEGACY) {
        return None;
    }
    Some((name.to_owned(), at_ms.parse().ok()?))
}

/// What an index kept at today's paths is made of, and where each part goes
/// when it becomes stores: under `<db>.stores/.legacy/`, by its own file
/// name. The lock `<db>.lock`, the stores' own folder `<db>.stores` and the
/// projection's parent are never part of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LegacyPaths {
    /// `<db>.stores/.legacy`
    pub folder: PathBuf,
    /// `(from, to)`: the projection, its `-wal`, `-shm` and `-journal`, the
    /// ledger and its `.staged`, the search sidecar, the media members and
    /// the cold control, in that order.
    pub moves: Vec<(PathBuf, PathBuf)>,
}

impl LegacyPaths {
    pub fn of(db: &Path, ledger: &Path) -> Self {
        let folder = stores_root(db).join(LEGACY_FOLDER);
        let mut parts = vec![
            db.to_path_buf(),
            crate::sidecar(db, "-wal"),
            crate::sidecar(db, "-shm"),
            crate::sidecar(db, "-journal"),
            ledger.to_path_buf(),
        ];
        parts.extend(crate::cold_stage::staged_path(ledger).ok());
        parts.extend([
            // The search sidecar (`SidecarLayout::new`) and the cold control
            // (`ColdControl::open`) append to the projection's file name.
            crate::sidecar(db, ".search"),
            rosetta_store::assets::asset_root(db),
            crate::sidecar(db, ".ingestion.json"),
        ]);
        let moves = parts
            .into_iter()
            .filter_map(|from| {
                let to = folder.join(from.file_name()?);
                Some((from, to))
            })
            .collect();
        Self { folder, moves }
    }
}

/// The folder of the store `name` under `stores_root`, checked for a delete:
/// the name is the record's grammar or exactly `_legacy` (which lives in
/// `.legacy`); `_home` and every other name are refused. The folder must
/// exist as a real directory, never a symbolic link, whose canonical parent
/// is the canonical `stores_root`. Answers the canonical path.
pub(crate) fn resolve_folder(stores_root: &Path, name: &str) -> Result<PathBuf, String> {
    let folder = if name == LEGACY {
        stores_root.join(LEGACY_FOLDER)
    } else if name == HOME {
        return Err(format!(
            "store {name:?} is the daemon's own home store; it is never deleted"
        ));
    } else if is_store_name(name) {
        stores_root.join(name)
    } else {
        return Err(format!(
            "store {name:?}: a store name matches ^[a-z0-9][a-z0-9-]{{0,62}}$"
        ));
    };
    let metadata = std::fs::symlink_metadata(&folder)
        .map_err(|error| format!("store {name:?}: no folder at {}: {error}", folder.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "store {name:?}: {} is a symbolic link, not the store's folder",
            folder.display()
        ));
    }
    if !metadata.is_dir() {
        return Err(format!(
            "store {name:?}: {} is not a directory",
            folder.display()
        ));
    }
    let canonical = std::fs::canonicalize(&folder)
        .map_err(|error| format!("store {name:?}: resolving {}: {error}", folder.display()))?;
    let root = std::fs::canonicalize(stores_root).map_err(|error| {
        format!(
            "store {name:?}: resolving {}: {error}",
            stores_root.display()
        )
    })?;
    if canonical.parent() != Some(root.as_path()) {
        return Err(format!(
            "store {name:?}: {} is not a folder of {}",
            canonical.display(),
            root.display()
        ));
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_names_follow_the_grammar() {
        let longest = "a".repeat(63);
        let too_long = "a".repeat(64);
        for name in ["a", "0", "alpha", "delta-g2", "a-", longest.as_str()] {
            assert!(is_store_name(name), "{name:?}");
        }
        for name in [
            "",
            "-a",
            "_x",
            "_home",
            "Alpha",
            "a_b",
            "a/b",
            "..",
            ".",
            "a.b",
            "a b",
            "é",
            too_long.as_str(),
        ] {
            assert!(!is_store_name(name), "{name:?}");
        }
    }

    #[test]
    fn a_store_is_one_folder_under_the_stores_root_and_home_is_today() {
        let db = Path::new("/data/index/rosetta.db");
        assert_eq!(stores_root(db), Path::new("/data/index/rosetta.db.stores"));
        let beta = StorePaths::of(db, "beta");
        let folder = Path::new("/data/index/rosetta.db.stores/beta");
        assert_eq!(beta.folder.as_deref(), Some(folder));
        assert_eq!(beta.db, folder.join("store.db"));
        assert_eq!(beta.ledger, folder.join("store.ledger"));
        // The ledger is what `--db store.db` alone derives today.
        assert_eq!(beta.ledger, beta.db.with_extension("ledger"));
        // Every path today's functions derive from the store's projection
        // stays inside its folder.
        for path in [
            beta.db.clone(),
            beta.ledger.clone(),
            crate::sidecar(&beta.db, "-wal"),
            crate::sidecar(&beta.db, ".lock"),
            crate::sidecar(&beta.db, ".search"),
            crate::sidecar(&beta.db, ".ingestion.json"),
            rosetta_store::assets::asset_root(&beta.db),
            crate::cold_stage::staged_path(&beta.ledger).unwrap(),
        ] {
            assert_eq!(path.parent(), Some(folder), "{}", path.display());
        }

        let home = StorePaths::home(db, PathBuf::from("/data/index/rosetta.ledger"));
        assert_eq!(home.folder, None);
        assert_eq!(home.db, db);
        assert_eq!(home.ledger, Path::new("/data/index/rosetta.ledger"));
    }

    #[test]
    fn a_deleting_name_round_trips_and_nothing_else_reads_as_one() {
        for (name, at_ms) in [
            ("beta", 1_764_000_000_123),
            ("delta-g2", 0),
            ("a", u64::MAX),
            (LEGACY, 42),
        ] {
            let folder = deleting_name(name, at_ms);
            assert!(folder.starts_with(".deleting-"), "{folder}");
            assert_eq!(deleting_of(&folder), Some((name.to_owned(), at_ms)));
        }
        assert_eq!(deleting_name(LEGACY, 7), ".deleting-_legacy-7");
        for other in [
            "beta",
            ".legacy",
            ".deleting-",
            ".deleting-beta",
            ".deleting-beta-",
            ".deleting-beta-12x",
            ".deleting-beta-+12",
            ".deleting--12",
            ".deleting-Beta-12",
            ".deleting-_home-12",
            ".deleting-a/b-12",
            ".deleting-beta-99999999999999999999999",
        ] {
            assert_eq!(deleting_of(other), None, "{other:?}");
        }
    }

    #[test]
    fn the_legacy_set_moves_by_file_name_and_never_names_the_lock_or_the_stores() {
        let db = Path::new("/data/index/rosetta.db");
        let ledger = Path::new("/data/index/rosetta.ledger");
        let legacy = LegacyPaths::of(db, ledger);
        let folder = Path::new("/data/index/rosetta.db.stores/.legacy");
        assert_eq!(legacy.folder, folder);
        let from: Vec<&Path> = legacy
            .moves
            .iter()
            .map(|(from, _)| from.as_path())
            .collect();
        assert_eq!(
            from,
            [
                "/data/index/rosetta.db",
                "/data/index/rosetta.db-wal",
                "/data/index/rosetta.db-shm",
                "/data/index/rosetta.db-journal",
                "/data/index/rosetta.ledger",
                "/data/index/rosetta.ledger.staged",
                "/data/index/rosetta.db.search",
                "/data/index/rosetta.db.assets",
                "/data/index/rosetta.db.ingestion.json",
            ]
            .map(Path::new)
        );
        for (from, to) in &legacy.moves {
            assert_eq!(to.parent(), Some(folder));
            assert_eq!(to.file_name(), from.file_name());
        }
        let named = |path: &Path| {
            legacy
                .moves
                .iter()
                .any(|(from, to)| from == path || to == path)
        };
        assert!(!named(Path::new("/data/index/rosetta.db.lock")));
        assert!(!named(&stores_root(db)));
        assert!(!named(Path::new("/data/index")));
        assert!(
            legacy
                .moves
                .iter()
                .all(|(from, _)| !from.starts_with(stores_root(db)))
        );
    }

    #[test]
    fn resolve_folder_refuses_every_name_and_folder_but_a_real_store_folder() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("index/rosetta.db");
        let root = stores_root(&db);
        std::fs::create_dir_all(root.join("beta")).unwrap();
        std::fs::create_dir_all(root.join(".legacy")).unwrap();
        std::fs::write(root.join("file"), b"x").unwrap();
        // A store name whose folder is a link to a folder elsewhere.
        let elsewhere = temp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&elsewhere, root.join("linked")).unwrap();

        let canonical_root = std::fs::canonicalize(&root).unwrap();
        assert_eq!(
            resolve_folder(&root, "beta").unwrap(),
            canonical_root.join("beta")
        );
        let legacy = resolve_folder(&root, LEGACY).unwrap();
        assert_eq!(legacy, canonical_root.join(".legacy"));
        assert_eq!(legacy.file_name().unwrap(), ".legacy");

        for name in ["..", "a/b", "Alpha", "_x", HOME, "", ".legacy", "../index"] {
            let error = resolve_folder(&root, name).unwrap_err();
            assert!(error.contains(&format!("store {name:?}")), "{error}");
        }
        assert!(
            resolve_folder(&root, HOME)
                .unwrap_err()
                .contains("never deleted")
        );
        let error = resolve_folder(&root, "missing").unwrap_err();
        assert!(error.contains("no folder at"), "{error}");
        let error = resolve_folder(&root, "file").unwrap_err();
        assert!(error.contains("is not a directory"), "{error}");
        #[cfg(unix)]
        {
            let error = resolve_folder(&root, "linked").unwrap_err();
            assert!(error.contains("symbolic link"), "{error}");
            assert!(elsewhere.is_dir(), "nothing was touched");
        }
    }
}
