//! A process owns at most one scratch binding, so the lifetime test has a
//! dedicated integration-test binary (no global state shared with unit tests).

use std::fs;
use std::io::Read;
use std::path::Path;

use rosetta_capture::input::{InputCandidate, InputEncoding, InputSource};
use rosetta_capture::{SnapshotOutcome, configure_scratch_root, snapshot_db};

fn empty(dir: &Path) -> bool {
    fs::read_dir(dir).unwrap().next().is_none()
}

#[test]
fn snapshots_and_decoded_spools_share_one_binding_and_never_fall_back() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("scratch");
    let source = tmp.path().join("source.db");
    rusqlite::Connection::open(&source)
        .unwrap()
        .execute_batch("CREATE TABLE message (id INTEGER); INSERT INTO message VALUES (42);")
        .unwrap();
    let input = InputSource::single(vec![InputCandidate {
        path: "source.zst".into(),
        encoding: InputEncoding::Zstd,
    }]);
    let raw = b"one\ntwo\n";
    fs::write(
        tmp.path().join("source.zst"),
        zstd::stream::encode_all(raw.as_slice(), 1).unwrap(),
    )
    .unwrap();

    assert!(configure_scratch_root(Path::new("relative")).is_err());
    assert!(configure_scratch_root(&source).is_err());
    assert!(configure_scratch_root(&root).is_err());
    assert!(!root.exists());
    fs::create_dir(&root).unwrap();
    assert!(configure_scratch_root(&root.join("../scratch")).is_err());
    #[cfg(unix)]
    {
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        assert!(configure_scratch_root(&link).is_err());
    }

    configure_scratch_root(&root).unwrap();
    assert!(empty(&root), "the startup probe must be removed");
    assert!(configure_scratch_root(tmp.path()).is_err());
    let SnapshotOutcome::Ready(snapshot) = snapshot_db(&source).unwrap() else {
        panic!("expected a snapshot");
    };
    let dir = fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
    assert!(dir.join("snapshot.db").is_file());
    assert_eq!(
        snapshot.query_rows("SELECT id FROM message", None).unwrap(),
        [r#"{"id":42}"#]
    );
    drop(snapshot);
    assert!(empty(&root));
    let mut file = input.open(tmp.path(), || false).unwrap().unwrap().file;
    let mut decoded = Vec::new();
    file.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, raw);
    drop(file);

    fs::rename(&root, tmp.path().join("gone")).unwrap();
    assert!(snapshot_db(&source).is_err());
    assert!(input.open(tmp.path(), || false).is_err());
    assert!(!root.exists(), "capture must not recreate the root");
    fs::create_dir(&root).unwrap();
    assert!(snapshot_db(&source).is_err());
    assert!(input.open(tmp.path(), || false).is_err());
    assert!(empty(&root), "a replacement must never receive the capture");
}
