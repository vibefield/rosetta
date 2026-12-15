//! Materialization of content-addressed members of the canonical projection.
//!
//! SQLite stores only stable `/api/assets/<digest>.<ext>` references. Recorded
//! media (an image's verified original bytes) and oversized canonical text live
//! in a content-addressed sibling directory. A file is durable before a live
//! SQLite commit may expose its URL; private rebuilds defer file and directory
//! barriers until their pre-publication gate.
//!
//! Projection ops never carry display renditions: those are a disposable cache
//! derived after ingestion. Rows written before that switch may still name a
//! legacy WebP bundle (a WebP member plus four WebP variant members); those
//! member files stay valid references, but no new op writes one.

mod image_gc;
pub mod image_refs;
mod member_gc;
mod place;
pub mod renditions;
pub use image_gc::prune_unreferenced_images;
pub use member_gc::{prune_unreferenced_members, verify_referenced_members};
pub use place::{PlaceError, Placed, VerifiedMember, place_bytes};

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rosetta_core::timeline::AssetRef;
use rosetta_core::{IngestOp, ProjectionAsset};

use crate::{Batch, StoreError, elapsed_nanos};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AssetWriteStats {
    pub assets: u64,
    pub files_written: u64,
    pub files_reused: u64,
    pub bytes: u64,
    pub nanos: u64,
}

/// `<projection>.assets`, preserving the full projection filename just as the
/// detached search sidecar preserves it in `<projection>.search`.
pub fn asset_root(projection: &Path) -> PathBuf {
    let mut root: OsString = projection.as_os_str().to_owned();
    root.push(".assets");
    PathBuf::from(root)
}

/// Where a captured HTML page lives in the asset root: `<digest>.html`, the
/// member a library entry's `asset` names. The content read and the export
/// door both read it here and nowhere else.
pub fn html_member_path(projection: &Path, digest: &str) -> PathBuf {
    asset_root(projection).join(format!("{digest}.html"))
}

/// Resolve one already-committed canonical UTF-8 member for detached search.
/// A missing or corrupted member fails the build rather than silently
/// indexing only its preview.
pub fn read_text_member(projection: &Path, asset: &AssetRef) -> Result<String, StoreError> {
    asset.validate().map_err(|error| StoreError::AssetInvalid {
        message: format!("invalid canonical text member: {error}"),
    })?;
    if asset.media_type != "text/plain; charset=utf-8" {
        return Err(StoreError::AssetInvalid {
            message: format!(
                "search prose member has unsupported media type {}",
                asset.media_type
            ),
        });
    }
    let file_name = asset
        .url
        .strip_prefix(rosetta_core::assets::IMAGE_ASSET_URL_PREFIX)
        .ok_or_else(|| StoreError::AssetInvalid {
            message: format!("unsafe canonical member URL {}", asset.url),
        })?;
    let path = asset_root(projection).join(file_name);
    let metadata = fs::symlink_metadata(&path)?;
    if !metadata.file_type().is_file() || metadata.len() != asset.byte_len {
        return Err(StoreError::AssetInvalid {
            message: format!(
                "canonical text member {} has the wrong shape",
                path.display()
            ),
        });
    }
    let bytes = fs::read(&path)?;
    if blake3::hash(&bytes).to_hex().as_str() != asset.digest {
        return Err(StoreError::AssetInvalid {
            message: format!("canonical text member {} failed its hash", path.display()),
        });
    }
    String::from_utf8(bytes).map_err(|error| StoreError::AssetInvalid {
        message: format!(
            "canonical text member {} is not UTF-8: {error}",
            path.display()
        ),
    })
}

#[derive(Debug)]
pub(crate) struct AssetStore {
    root: Option<PathBuf>,
    pending_sync: BTreeSet<PathBuf>,
    root_created: bool,
    /// Members this store wrote or hash-verified, by file name, with their
    /// length. A repeated occurrence of the same bytes then costs one stat
    /// instead of a re-read and re-hash. The stat still runs: a member pruned
    /// since is written again, and one whose type or length changed is
    /// re-verified (and refused if its bytes differ). Only a same-length
    /// overwrite of a file this store already verified goes unnoticed, until
    /// another store (a later process) verifies it; a first occurrence is
    /// always written or fully hashed.
    verified: BTreeMap<String, u64>,
}

impl AssetStore {
    pub(crate) fn for_projection(projection: &Path) -> Self {
        Self::at(asset_root(projection))
    }

    pub(crate) fn at(root: PathBuf) -> Self {
        Self {
            root: Some(root),
            pending_sync: BTreeSet::new(),
            root_created: false,
            verified: BTreeMap::new(),
        }
    }

    pub(crate) fn in_memory() -> Self {
        Self {
            root: None,
            pending_sync: BTreeSet::new(),
            root_created: false,
            verified: BTreeMap::new(),
        }
    }

    pub(crate) fn materialize_batch(
        &mut self,
        batch: &Batch,
        durable_now: bool,
    ) -> Result<AssetWriteStats, StoreError> {
        let started = Instant::now();
        let mut stats = AssetWriteStats::default();
        for op in &batch.ops {
            let IngestOp::ProjectionAsset { asset } = op else {
                continue;
            };
            stats.assets += 1;
            stats.bytes = stats
                .bytes
                .saturating_add(u64::try_from(asset.materialized_byte_len()).unwrap_or(u64::MAX));
            self.materialize(asset, durable_now, &mut stats)?;
        }
        stats.nanos = elapsed_nanos(started);
        Ok(stats)
    }

    fn materialize(
        &mut self,
        asset: &ProjectionAsset,
        durable_now: bool,
        stats: &mut AssetWriteStats,
    ) -> Result<(), StoreError> {
        validate_asset(asset)?;
        let file_name = asset.file_name().ok_or_else(|| StoreError::AssetInvalid {
            message: format!(
                "unsupported projection member media type {}",
                asset.media_type
            ),
        })?;
        match self.materialize_member(&file_name, &asset.bytes, &asset.digest, durable_now)? {
            Materialized::Written => stats.files_written += 1,
            Materialized::Reused => stats.files_reused += 1,
        }
        Ok(())
    }

    fn materialize_member(
        &mut self,
        file_name: &str,
        bytes: &[u8],
        digest: &str,
        durable_now: bool,
    ) -> Result<Materialized, StoreError> {
        let Some(root) = self.root.clone() else {
            // In-memory projections are test-only. Validate the canonical
            // contract but deliberately have no filesystem materialization.
            return Ok(Materialized::Reused);
        };

        match fs::symlink_metadata(&root) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(StoreError::AssetInvalid {
                    message: format!("asset root {} is not a directory", root.display()),
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir_all(&root)?;
                self.root_created = true;
            }
            Err(error) => return Err(error.into()),
        }

        let destination = root.join(file_name);
        match fs::symlink_metadata(&destination) {
            Ok(metadata)
                if metadata.file_type().is_file()
                    && self.verified.get(file_name) == Some(&metadata.len()) =>
            {
                return Ok(Materialized::Reused);
            }
            Ok(_) => {
                verify_existing(&destination, bytes.len(), digest)?;
                self.verified
                    .insert(file_name.to_owned(), bytes.len() as u64);
                return Ok(Materialized::Reused);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        let mut temporary = tempfile::Builder::new()
            .prefix(".rosetta-asset-")
            .tempfile_in(&root)?;
        let _permit = rosetta_admission::reserve(bytes.len() as u64 + 8192)?;
        temporary.write_all(bytes)?;
        if durable_now {
            temporary.as_file().sync_all()?;
        }
        match temporary.persist_noclobber(&destination) {
            Ok(_) => {}
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                verify_existing(&destination, bytes.len(), digest)?;
                self.verified
                    .insert(file_name.to_owned(), bytes.len() as u64);
                return Ok(Materialized::Reused);
            }
            Err(error) => return Err(error.error.into()),
        }
        self.verified
            .insert(file_name.to_owned(), bytes.len() as u64);

        if durable_now {
            sync_directory(&root)?;
            if self.root_created {
                sync_parent(&root)?;
                self.root_created = false;
            }
        } else {
            self.pending_sync.insert(destination);
        }
        Ok(Materialized::Written)
    }

    pub(crate) fn finish_pending(&mut self) -> Result<u64, StoreError> {
        let started = Instant::now();
        for path in &self.pending_sync {
            File::options()
                .read(true)
                .write(cfg!(windows))
                .open(path)?
                .sync_all()?;
        }
        if !self.pending_sync.is_empty()
            && let Some(root) = &self.root
        {
            sync_directory(root)?;
            if self.root_created {
                sync_parent(root)?;
            }
        }
        self.pending_sync.clear();
        self.root_created = false;
        Ok(elapsed_nanos(started))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Materialized {
    Written,
    Reused,
}

fn validate_asset(asset: &ProjectionAsset) -> Result<(), StoreError> {
    if !asset.image_variants.is_empty() {
        return Err(StoreError::AssetInvalid {
            message: format!(
                "projection asset {} carries image variants; display renditions are a \
                 disposable cache, never a projection op",
                asset.digest
            ),
        });
    }
    if asset.bytes.is_empty() {
        return Err(StoreError::AssetInvalid {
            message: format!(
                "projection asset {} has no materialization bytes",
                asset.digest
            ),
        });
    }
    let actual = blake3::hash(&asset.bytes).to_hex().to_string();
    if actual != asset.digest {
        return Err(StoreError::AssetInvalid {
            message: format!(
                "projection asset digest mismatch: declared {}, decoded {actual}",
                asset.digest
            ),
        });
    }
    if !magic_matches(&asset.media_type, &asset.bytes) {
        return Err(StoreError::AssetInvalid {
            message: format!(
                "projection asset {} does not match media type {}",
                asset.digest, asset.media_type
            ),
        });
    }
    asset
        .reference()
        .validate()
        .map_err(|error| StoreError::AssetInvalid {
            message: error.to_string(),
        })?;

    Ok(())
}

fn verify_existing(path: &Path, len: usize, digest: &str) -> Result<(), StoreError> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() || metadata.len() != len as u64 {
        return Err(StoreError::AssetInvalid {
            message: format!(
                "projection asset {} is not the expected regular file",
                path.display()
            ),
        });
    }
    let existing = fs::read(path)?;
    if blake3::hash(&existing).to_hex().as_str() != digest {
        return Err(StoreError::AssetInvalid {
            message: format!(
                "projection asset {} failed its content hash",
                path.display()
            ),
        });
    }
    Ok(())
}

fn magic_matches(media_type: &str, bytes: &[u8]) -> bool {
    match media_type {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "image/webp" => bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP",
        "image/bmp" => bytes.starts_with(b"BM"),
        "image/x-icon" => bytes.starts_with(&[0, 0, 1, 0]),
        "video/mp4" | "video/quicktime" => {
            rosetta_media::video_media_type(bytes) == Some(media_type)
        }
        "application/pdf" => bytes.starts_with(b"%PDF-"),
        "application/vnd.rosetta.canonical-document+json" => {
            serde_json::from_slice::<serde_json::Value>(bytes).is_ok()
        }
        "text/plain; charset=utf-8" | "text/html; charset=utf-8" => {
            std::str::from_utf8(bytes).is_ok()
        }
        _ => false,
    }
}

fn sync_directory(path: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn sync_parent(path: &Path) -> Result<(), StoreError> {
    if let Some(parent) = path.parent() {
        sync_directory(parent)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use rosetta_core::{IngestOp, ProjectionAsset};

    use super::{AssetStore, asset_root, magic_matches};
    use crate::{Batch, StoreError};

    fn png() -> ProjectionAsset {
        ProjectionAsset::new("image/png", b"\x89PNG\r\n\x1a\nbody".to_vec()).unwrap()
    }

    #[test]
    fn writes_once_and_reuses_by_content_hash() {
        let root = tempfile::tempdir().unwrap();
        let projection = root.path().join("rosetta.db");
        let asset = png();
        let batch = Batch {
            ops: vec![IngestOp::ProjectionAsset {
                asset: asset.clone(),
            }],
            ..Batch::default()
        };
        let mut store = AssetStore::for_projection(&projection);
        let first = store.materialize_batch(&batch, true).unwrap();
        let second = store.materialize_batch(&batch, true).unwrap();

        assert_eq!(first.files_written, 1);
        assert_eq!(second.files_reused, 1);
        assert_eq!(
            std::fs::read(asset_root(&projection).join(asset.file_name().unwrap())).unwrap(),
            asset.bytes
        );
    }

    #[test]
    fn refuses_a_hash_named_file_with_different_bytes() {
        let root = tempfile::tempdir().unwrap();
        let projection = root.path().join("rosetta.db");
        let asset = png();
        let assets = asset_root(&projection);
        std::fs::create_dir(&assets).unwrap();
        std::fs::write(assets.join(asset.file_name().unwrap()), b"same length!!").unwrap();
        let batch = Batch {
            ops: vec![IngestOp::ProjectionAsset { asset }],
            ..Batch::default()
        };

        assert!(
            AssetStore::for_projection(&projection)
                .materialize_batch(&batch, true)
                .is_err()
        );
    }

    #[test]
    fn materializes_utf8_text_members() {
        let root = tempfile::tempdir().unwrap();
        let projection = root.path().join("rosetta.db");
        let asset = ProjectionAsset::text("oversized canonical prose");
        let batch = Batch {
            ops: vec![IngestOp::ProjectionAsset {
                asset: asset.clone(),
            }],
            ..Batch::default()
        };
        AssetStore::for_projection(&projection)
            .materialize_batch(&batch, true)
            .unwrap();
        assert_eq!(
            std::fs::read(asset_root(&projection).join(asset.file_name().unwrap())).unwrap(),
            asset.bytes
        );
    }

    fn batch(asset: ProjectionAsset) -> Batch {
        Batch {
            ops: vec![IngestOp::ProjectionAsset { asset }],
            ..Batch::default()
        }
    }

    /// A member this store already verified is not re-read or re-hashed on its
    /// next occurrence; one stat still notices a member that is gone.
    #[test]
    fn a_verified_member_is_trusted_by_its_store_until_it_disappears() {
        let root = tempfile::tempdir().unwrap();
        let projection = root.path().join("rosetta.db");
        let asset = png();
        let path = asset_root(&projection).join(asset.file_name().unwrap());
        let mut store = AssetStore::for_projection(&projection);
        assert_eq!(
            store
                .materialize_batch(&batch(asset.clone()), false)
                .unwrap()
                .files_written,
            1
        );
        // Same length, other bytes: only a re-read could tell, and the store
        // that verified the member does not re-read it.
        std::fs::write(&path, b"same length!").unwrap();
        assert_eq!(
            store
                .materialize_batch(&batch(asset.clone()), false)
                .unwrap()
                .files_reused,
            1
        );
        assert!(
            AssetStore::for_projection(&projection)
                .materialize_batch(&batch(asset.clone()), false)
                .is_err(),
            "a store that never verified the member re-hashes it"
        );
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            store
                .materialize_batch(&batch(asset.clone()), false)
                .unwrap()
                .files_written,
            1,
            "a pruned member is written again, never trusted"
        );
        assert_eq!(std::fs::read(&path).unwrap(), asset.bytes);
        store.finish_pending().unwrap();
    }

    #[test]
    fn refuses_ops_that_carry_image_variants() {
        let root = tempfile::tempdir().unwrap();
        let projection = root.path().join("rosetta.db");
        let webp = b"RIFF\x04\0\0\0WEBPVP8L".to_vec();
        let mut bundle = ProjectionAsset::new("image/webp", webp.clone()).unwrap();
        bundle.image_variants = rosetta_core::assets::ImageVariant::DERIVED
            .into_iter()
            .map(|variant| rosetta_core::assets::ImageVariantBytes {
                variant,
                bytes: webp.clone(),
            })
            .collect();
        assert!(bundle.reference().validate().is_ok());
        let error = AssetStore::for_projection(&projection)
            .materialize_batch(&batch(bundle), true)
            .unwrap_err();
        assert!(error.to_string().contains("image variants"), "{error}");
        assert!(!asset_root(&projection).exists(), "nothing is written");
    }

    #[test]
    fn bmp_and_ico_are_recorded_image_members() {
        let root = tempfile::tempdir().unwrap();
        let projection = root.path().join("rosetta.db");
        let mut store = AssetStore::for_projection(&projection);
        for (media_type, bytes, extension) in [
            ("image/bmp", b"BM bitmap".to_vec(), "bmp"),
            ("image/x-icon", b"\0\0\x01\0icon".to_vec(), "ico"),
        ] {
            let asset = ProjectionAsset::new(media_type, bytes).unwrap();
            assert!(asset.file_name().unwrap().ends_with(extension));
            store
                .materialize_batch(&batch(asset.clone()), true)
                .unwrap();
            assert_eq!(
                std::fs::read(asset_root(&projection).join(asset.file_name().unwrap())).unwrap(),
                asset.bytes
            );
            let mislabeled = ProjectionAsset::new(media_type, b"\x89PNG".to_vec()).unwrap();
            assert!(store.materialize_batch(&batch(mislabeled), true).is_err());
        }
    }

    /// A leading `ftyp` box with one compatible brand, then a `moov` header.
    fn video(major: &[u8; 4], compatible: &[u8; 4]) -> Vec<u8> {
        let mut bytes = 20_u32.to_be_bytes().to_vec();
        bytes.extend_from_slice(b"ftyp");
        bytes.extend_from_slice(major);
        bytes.extend_from_slice(&[0, 0, 2, 0]);
        bytes.extend_from_slice(compatible);
        bytes.extend_from_slice(b"\0\0\0\x08moov");
        bytes
    }

    #[test]
    fn mp4_and_mov_are_recorded_video_members() {
        let root = tempfile::tempdir().unwrap();
        let projection = root.path().join("rosetta.db");
        let mut store = AssetStore::for_projection(&projection);
        let mp4 = video(b"isom", b"mp41");
        let mov = video(b"qt  ", b"qt  ");
        for (media_type, bytes, extension) in [
            ("video/mp4", mp4.clone(), "mp4"),
            ("video/quicktime", mov.clone(), "mov"),
        ] {
            let asset = ProjectionAsset::new(media_type, bytes).unwrap();
            assert!(asset.file_name().unwrap().ends_with(extension));
            let stats = store
                .materialize_batch(&batch(asset.clone()), true)
                .unwrap();
            assert_eq!(stats.files_written, 1);
            assert_eq!(
                std::fs::read(asset_root(&projection).join(asset.file_name().unwrap())).unwrap(),
                asset.bytes
            );
            // The in-memory store has no files but holds the same contract.
            AssetStore::in_memory()
                .materialize_batch(&batch(asset), true)
                .unwrap();
        }
        // Wrong magic is refused before anything is written, on disk and in
        // memory alike: another container, an image, an image-brand file.
        let heic = video(b"heic", b"mif1");
        let before = std::fs::read_dir(asset_root(&projection)).unwrap().count();
        for (media_type, bytes) in [
            ("video/mp4", mov),
            ("video/quicktime", mp4),
            ("video/mp4", b"\x89PNG\r\n\x1a\nbody".to_vec()),
            ("video/mp4", heic),
            ("video/quicktime", b"\0\0\0\x08wide".to_vec()),
        ] {
            let mislabeled = ProjectionAsset::new(media_type, bytes).unwrap();
            for store in [&mut store, &mut AssetStore::in_memory()] {
                let error = store
                    .materialize_batch(&batch(mislabeled.clone()), true)
                    .unwrap_err();
                assert!(
                    matches!(error, StoreError::AssetInvalid { .. }),
                    "{media_type}: {error}"
                );
            }
        }
        assert_eq!(
            std::fs::read_dir(asset_root(&projection)).unwrap().count(),
            before
        );
    }

    /// Every member type core can name has a signature this store accepts:
    /// a supported asset can never be refused for lacking a magic arm.
    #[test]
    fn every_supported_member_type_passes_its_signature_check() {
        let sample = |media_type: &str| -> Vec<u8> {
            match media_type {
                "image/png" => b"\x89PNG\r\n\x1a\nbody".to_vec(),
                "image/jpeg" => b"\xff\xd8\xffbody".to_vec(),
                "image/gif" => b"GIF89abody".to_vec(),
                "image/webp" => b"RIFF\x04\0\0\0WEBPVP8L".to_vec(),
                "image/bmp" => b"BM bitmap".to_vec(),
                "image/x-icon" => b"\0\0\x01\0icon".to_vec(),
                "video/mp4" => video(b"isom", b"mp41"),
                "video/quicktime" => video(b"qt  ", b"qt  "),
                "application/pdf" => b"%PDF-1.7 body".to_vec(),
                "application/vnd.rosetta.canonical-document+json" => b"{\"blocks\":[]}".to_vec(),
                "text/plain; charset=utf-8" => b"plain text".to_vec(),
                "text/html; charset=utf-8" => b"<h1>html</h1>".to_vec(),
                other => panic!("no sample for member type {other}: add one and its magic arm"),
            }
        };
        let root = tempfile::tempdir().unwrap();
        let projection = root.path().join("rosetta.db");
        let mut store = AssetStore::for_projection(&projection);
        for (media_type, extension) in rosetta_core::assets::MEMBER_TYPES {
            assert_eq!(
                ProjectionAsset::supported_extension(media_type),
                Some(extension)
            );
            let bytes = sample(media_type);
            assert!(magic_matches(media_type, &bytes), "{media_type}");
            let asset = ProjectionAsset::new(media_type, bytes).unwrap();
            store
                .materialize_batch(&batch(asset.clone()), true)
                .unwrap_or_else(|error| panic!("{media_type}: {error}"));
            assert!(
                asset_root(&projection)
                    .join(format!("{}.{extension}", asset.digest))
                    .is_file(),
                "{media_type}"
            );
        }
        assert!(!magic_matches("video/webm", &video(b"isom", b"mp41")));
    }
}
