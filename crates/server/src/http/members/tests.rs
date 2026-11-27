//! The member reader's own tests: range plans, stamps, verification.

use super::*;
use std::io::{Seek, Write};

const FIXTURE: &str = include_str!("../../../tests/fixtures/ranges.json");
const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn etag() -> String {
    format!("\"{DIGEST}\"")
}

fn value(text: &str) -> HeaderValue {
    HeaderValue::from_str(text).unwrap()
}

fn fixture() -> serde_json::Value {
    serde_json::from_str(FIXTURE).unwrap()
}

/// The status and `Content-Range` a plan answers with.
fn answer(plan: Plan, len: u64) -> (u16, Option<String>) {
    match plan {
        Plan::Whole => (200, None),
        Plan::Part { first, last } => (206, Some(format!("bytes {first}-{last}/{len}"))),
        Plan::Unsatisfiable => (416, Some(format!("bytes */{len}"))),
    }
}

#[test]
fn every_fixture_range_plans_as_written() {
    let fixture = fixture();
    let len = fixture["member_len"].as_u64().unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 8);
    for case in cases {
        let range = case["range"].as_str().unwrap();
        let planned = plan(Some(&value(range)), None, &etag(), len);
        let (status, content_range) = answer(planned, len);
        assert_eq!(
            u64::from(status),
            case["status"].as_u64().unwrap(),
            "{range}"
        );
        assert_eq!(
            content_range.as_deref(),
            case["content_range"].as_str(),
            "{range}"
        );
        if let Plan::Part { first, last } = planned {
            assert_eq!(Some(first), case["first"].as_u64(), "{range}");
            assert_eq!(Some(last), case["last"].as_u64(), "{range}");
        }
    }
}

#[test]
fn if_range_honours_the_range_only_for_the_strong_tag() {
    let fixture = fixture();
    let len = fixture["member_len"].as_u64().unwrap();
    let rows = fixture["if_range"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    for row in rows {
        let validator = match row["value"].as_str().unwrap() {
            "strong" => etag(),
            "other" => "\"another-member\"".to_owned(),
            "date" => "Wed, 21 Oct 2015 07:28:00 GMT".to_owned(),
            other => panic!("an If-Range row this test does not know: {other}"),
        };
        let planned = plan(
            Some(&value("bytes=0-1")),
            Some(&value(&validator)),
            &etag(),
            len,
        );
        let expected = if row["honoured"].as_bool().unwrap() {
            Plan::Part { first: 0, last: 1 }
        } else {
            Plan::Whole
        };
        assert_eq!(planned, expected, "{validator}");
    }
    // A weak form of the same tag is no strong match.
    let weak = format!("W/{}", etag());
    assert_eq!(
        plan(Some(&value("bytes=0-1")), Some(&value(&weak)), &etag(), len),
        Plan::Whole
    );
    // With no range, If-Range changes nothing.
    assert_eq!(plan(None, Some(&value(&etag())), &etag(), len), Plan::Whole);
}

#[test]
fn the_range_grammar_at_its_edges() {
    let len = 1000;
    let part = |first, last| Plan::Part { first, last };
    for (range, expected) in [
        ("BYTES=0-1", part(0, 1)),
        ("bytes=0-1,", part(0, 1)),
        ("bytes= 0-1 , ", part(0, 1)),
        ("bytes=999-", part(999, 999)),
        ("bytes=0-0", part(0, 0)),
        ("bytes=-1000", part(0, 999)),
        ("bytes=-5000", part(0, 999)),
        ("bytes=0-99999999999999999999999", part(0, 999)),
        ("bytes=-99999999999999999999999", part(0, 999)),
        ("bytes=99999999999999999999999-", Plan::Unsatisfiable),
        ("bytes=1000-2000", Plan::Unsatisfiable),
        ("bytes=-", Plan::Whole),
        ("bytes=", Plan::Whole),
        ("bytes=,", Plan::Whole),
        ("bytes=a-b", Plan::Whole),
        ("bytes=0 -1", Plan::Whole),
        ("bytes=+0-1", Plan::Whole),
        ("bytes=0x10-", Plan::Whole),
        ("bytes 0-1", Plan::Whole),
        ("bytes=0-1, 5-9", Plan::Whole),
        ("bytes=-1,-2", Plan::Whole),
        (" bytes=0-1", Plan::Whole),
    ] {
        assert_eq!(
            plan(Some(&value(range)), None, &etag(), len),
            expected,
            "{range:?}"
        );
    }
    // A value that is not visible ASCII is no range.
    let opaque = HeaderValue::from_bytes(b"bytes=0-1\xff").unwrap();
    assert_eq!(plan(Some(&opaque), None, &etag(), len), Plan::Whole);
    // An empty member holds no byte any range could name.
    for range in ["bytes=0-", "bytes=0-0", "bytes=-1"] {
        assert_eq!(
            plan(Some(&value(range)), None, &etag(), 0),
            Plan::Unsatisfiable,
            "{range}"
        );
    }
    assert_eq!(plan(None, None, &etag(), 0), Plan::Whole);
}

/// A clock the test moves by hand.
struct Hands(Arc<Mutex<SystemTime>>);

impl Hands {
    fn at(time: SystemTime) -> Self {
        Self(Arc::new(Mutex::new(time)))
    }

    fn clock(&self) -> Clock {
        let hands = self.0.clone();
        Arc::new(move || *hands.lock().unwrap())
    }

    fn set(&self, time: SystemTime) {
        *self.0.lock().unwrap() = time;
    }
}

const HOUR: Duration = Duration::from_secs(3_600);

/// A member written under its own name in a fresh folder.
fn member(dir: &Path, bytes: &[u8]) -> (PathBuf, String) {
    let digest = blake3::hash(bytes).to_hex().to_string();
    let path = std::path::absolute(dir.join(format!("{digest}.mp4"))).unwrap();
    fs::write(&path, bytes).unwrap();
    (path, digest)
}

fn content(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8).collect()
}

fn status(result: Result<(File, u64), Failure>) -> StatusCode {
    match result {
        Ok(_) => StatusCode::OK,
        Err(failure) => failure.0,
    }
}

fn opened(result: Result<(File, u64), Failure>) -> (File, u64) {
    match result {
        Ok(opened) => opened,
        Err(failure) => panic!("{}: {}", failure.0, failure.1.message),
    }
}

/// Rewrite the member in place with the same length and put its mtime
/// back, so only the change time and the bytes say it moved.
fn rewrite_in_place(path: &Path, bytes: &[u8]) {
    let modified = fs::metadata(path).unwrap().modified().unwrap();
    let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(bytes).unwrap();
    file.set_modified(modified).unwrap();
    file.sync_all().unwrap();
    drop(file);
    let after = fs::metadata(path).unwrap();
    assert_eq!(after.len(), bytes.len() as u64);
    assert_eq!(after.modified().unwrap(), modified);
}

#[test]
fn an_old_member_is_hashed_once_for_many_reads() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = content(3 * HASH_READ + 17);
    let (path, digest) = member(dir.path(), &bytes);
    let hands = Hands::at(SystemTime::now() + HOUR);
    let members = VerifiedMembers::with_clock(TRUST_AFTER, hands.clock());
    for _ in 0..10 {
        let (mut file, len) = opened(members.open_verified(&path, &digest));
        assert_eq!(len, bytes.len() as u64);
        // The descriptor is handed back whole, from any offset.
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut read = Vec::new();
        file.read_to_end(&mut read).unwrap();
        assert!(read == bytes);
    }
    assert_eq!(members.hashes(), 1);
    assert_eq!(members.remembered(), 1);
}

#[test]
fn a_member_checked_inside_the_window_is_hashed_again_though_its_stamp_is_equal() {
    let dir = tempfile::tempdir().unwrap();
    let (path, digest) = member(dir.path(), &content(4096));
    // The check happens at the file's own time: its times are not yet two
    // seconds older than the check, so the stamp vouches for nothing.
    let hands = Hands::at(SystemTime::now());
    let members = VerifiedMembers::with_clock(TRUST_AFTER, hands.clock());
    opened(members.open_verified(&path, &digest));
    opened(members.open_verified(&path, &digest));
    assert_eq!(members.hashes(), 2);
    // An hour on, the stamp last seen inside the window is checked once
    // more, and that check is then trusted.
    hands.set(SystemTime::now() + HOUR);
    opened(members.open_verified(&path, &digest));
    assert_eq!(members.hashes(), 3);
    opened(members.open_verified(&path, &digest));
    opened(members.open_verified(&path, &digest));
    assert_eq!(members.hashes(), 3);
}

#[test]
fn a_same_length_rewrite_inside_the_window_is_caught() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = content(4096);
    let (path, digest) = member(dir.path(), &bytes);
    let hands = Hands::at(SystemTime::now());
    let members = VerifiedMembers::with_clock(TRUST_AFTER, hands.clock());
    opened(members.open_verified(&path, &digest));
    let mut changed = bytes.clone();
    changed[2048] ^= 1;
    rewrite_in_place(&path, &changed);
    assert_eq!(
        status(members.open_verified(&path, &digest)),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(members.hashes(), 2);
    assert_eq!(members.remembered(), 0, "a failed check is forgotten");
    // The recorded bytes back in place verify again.
    rewrite_in_place(&path, &bytes);
    assert_eq!(
        status(members.open_verified(&path, &digest)),
        StatusCode::OK
    );
    assert_eq!(members.hashes(), 3);
}

#[test]
fn a_same_length_rewrite_after_the_window_is_caught() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = content(4096);
    let (path, digest) = member(dir.path(), &bytes);
    let hands = Hands::at(SystemTime::now() + HOUR);
    let members = VerifiedMembers::with_clock(TRUST_AFTER, hands.clock());
    opened(members.open_verified(&path, &digest));
    opened(members.open_verified(&path, &digest));
    assert_eq!(members.hashes(), 1, "the member is trusted");
    let mut changed = bytes.clone();
    changed[0] ^= 1;
    // Same length, same inode, same mtime: the change time moved.
    rewrite_in_place(&path, &changed);
    assert_eq!(
        status(members.open_verified(&path, &digest)),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(members.hashes(), 2);
}

#[test]
fn a_replaced_inode_is_hashed_again() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = content(4096);
    let (path, digest) = member(dir.path(), &bytes);
    let hands = Hands::at(SystemTime::now() + HOUR);
    let members = VerifiedMembers::with_clock(TRUST_AFTER, hands.clock());
    opened(members.open_verified(&path, &digest));
    opened(members.open_verified(&path, &digest));
    assert_eq!(members.hashes(), 1);
    // The same bytes, length and mtime under a new inode.
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    let beside = dir.path().join("replacement");
    fs::write(&beside, &bytes).unwrap();
    fs::File::options()
        .write(true)
        .open(&beside)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    fs::rename(&beside, &path).unwrap();
    assert_eq!(
        status(members.open_verified(&path, &digest)),
        StatusCode::OK
    );
    assert_eq!(members.hashes(), 2);
}

#[test]
fn a_removed_member_is_not_found_though_it_is_remembered() {
    let dir = tempfile::tempdir().unwrap();
    let (path, digest) = member(dir.path(), &content(4096));
    let hands = Hands::at(SystemTime::now() + HOUR);
    let members = VerifiedMembers::with_clock(TRUST_AFTER, hands.clock());
    opened(members.open_verified(&path, &digest));
    fs::remove_file(&path).unwrap();
    assert_eq!(members.remembered(), 1);
    assert_eq!(
        status(members.open_verified(&path, &digest)),
        StatusCode::NOT_FOUND
    );
    assert_eq!(members.hashes(), 1);
}

#[test]
fn content_that_does_not_hash_to_its_name_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("{DIGEST}.mp4"));
    fs::write(&path, b"not the named bytes").unwrap();
    let members = VerifiedMembers::default();
    assert_eq!(
        status(members.open_verified(&path, DIGEST)),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(members.remembered(), 0);
}

#[cfg(unix)]
#[test]
fn a_link_at_a_member_name_is_no_member() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = content(4096);
    let outside = dir.path().join("outside");
    fs::write(&outside, &bytes).unwrap();
    let digest = blake3::hash(&bytes).to_hex().to_string();
    let path = dir.path().join(format!("{digest}.mp4"));
    std::os::unix::fs::symlink(&outside, &path).unwrap();
    let members = VerifiedMembers::default();
    assert_eq!(
        status(members.open_verified(&path, &digest)),
        StatusCode::NOT_FOUND
    );
    // A folder is no member either.
    let folder = dir.path().join(format!("{DIGEST}.mov"));
    fs::create_dir(&folder).unwrap();
    assert_eq!(
        status(members.open_verified(&folder, DIGEST)),
        StatusCode::NOT_FOUND
    );
    assert_eq!(members.hashes(), 0);
}

#[test]
fn the_map_of_checks_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let hands = Hands::at(SystemTime::now() + HOUR);
    let members = VerifiedMembers::with_clock(TRUST_AFTER, hands.clock());
    let mut first = None;
    for index in 0..MAX_REMEMBERED {
        let (path, digest) = member(dir.path(), &(index as u64).to_le_bytes());
        opened(members.open_verified(&path, &digest));
        first.get_or_insert((path, digest));
    }
    assert_eq!(members.remembered(), MAX_REMEMBERED);
    let (path, digest) = member(dir.path(), b"one past the bound");
    opened(members.open_verified(&path, &digest));
    assert_eq!(members.remembered(), 1, "a full map is cleared");
    // What was cleared is checked again at its next read.
    let (path, digest) = first.unwrap();
    let before = members.hashes();
    opened(members.open_verified(&path, &digest));
    assert_eq!(members.hashes(), before + 1);
}

#[test]
fn the_trust_rule_wants_an_equal_stamp_and_two_settled_times() {
    let check = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let old = Some(check - Duration::from_secs(10));
    let stamp = Stamp {
        device: 1,
        inode: 2,
        len: 3,
        modified: old,
        changed: old,
    };
    let known = Verified { stamp, at: check };
    assert!(trusted(&known, &stamp, TRUST_AFTER));
    // Exactly two seconds older is settled; less is not.
    let edge = Some(check - TRUST_AFTER);
    let near = Some(check - TRUST_AFTER + Duration::from_nanos(1));
    for (modified, changed, expected) in [
        (edge, edge, true),
        (near, old, false),
        (old, near, false),
        (None, old, false),
        (old, None, false),
    ] {
        let now = Stamp {
            modified,
            changed,
            ..stamp
        };
        let known = Verified {
            stamp: now,
            at: check,
        };
        assert_eq!(
            trusted(&known, &now, TRUST_AFTER),
            expected,
            "{modified:?} {changed:?}"
        );
    }
    // Any part of the stamp that moved withdraws the trust.
    for moved in [
        Stamp { device: 9, ..stamp },
        Stamp { inode: 9, ..stamp },
        Stamp { len: 9, ..stamp },
        Stamp {
            modified: Some(check - Duration::from_secs(11)),
            ..stamp
        },
        Stamp {
            changed: Some(check - Duration::from_secs(11)),
            ..stamp
        },
    ] {
        assert!(!trusted(&known, &moved, TRUST_AFTER), "{moved:?}");
    }
}
