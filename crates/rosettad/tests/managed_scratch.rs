use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;

fn refused(db: &Path, scratch: &OsStr, extra: &[&str]) {
    // An intentionally invalid listen address bounds this test even if the
    // scratch check regresses and the daemon reaches transport setup.
    let output = Command::new(env!("CARGO_BIN_EXE_rosettad"))
        .arg("serve")
        .arg("--db")
        .arg(db)
        .args(["--addr", "invalid", "--scratch-root"])
        .arg(scratch)
        .args(extra)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("--scratch-root"), "{error}");
    assert!(!db.exists());
}

#[test]
fn managed_launch_rejects_missing_roots_before_discovery_or_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path();
    let scratch = path.join("work");
    let data = path.join("data");
    let db = data.join("history.db");
    refused(&db, scratch.as_os_str(), &[]);
    assert!(!data.exists());
    std::fs::create_dir(&data).unwrap();
    refused(&db, scratch.as_os_str(), &[]);
    assert!(!scratch.exists());
    refused(&db, OsStr::new("relative"), &[]);
    std::fs::create_dir(&scratch).unwrap();
    refused(&db, scratch.as_os_str(), &["--scratch-root", "other"]);
    refused(Path::new("relative.db"), scratch.as_os_str(), &[]);
    assert_eq!(std::fs::read_dir(&data).unwrap().count(), 0);
}

#[test]
fn managed_rebuild_checks_scratch_before_opening_the_ledger() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("missing");
    let output = Command::new(env!("CARGO_BIN_EXE_rosettad"))
        .args(["rebuild", "--db"])
        .arg(tmp.path().join("store.db"))
        .arg("--scratch-root")
        .arg(&missing)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("--scratch-root"), "{error}");
    assert!(!missing.exists());
}
