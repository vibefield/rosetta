//! A media member by its address, `/api/assets/<digest>.<ext>`: answered from
//! the open file, whole or by one byte range (RFC 9110 §14), and checked
//! against its name once rather than at every request.
//!
//! - [`member_path`] is the one place a member's file is looked up. Every read
//!   here goes through it.
//! - [`VerifiedMembers`] remembers, by absolute path, the file stamp (device,
//!   inode, length, mtime, ctime) a member had when its content last hashed to
//!   its name. A later request whose open descriptor shows that same stamp,
//!   with both times older than that check by [`TRUST_AFTER`], streams without
//!   hashing again. It holds no bytes and no descriptors.
//! - Every request opens the file again, so a member that left the disk
//!   answers 404 whatever was remembered.
//! - The server decodes nothing. A video's first frame is the client's to draw
//!   from small ranged reads; no duration is read here.
//!
//! The `?image=` renditions are not served here and ignore `Range`.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, Read, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, SystemTime};

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rosetta_protocol::{ApiError, ErrorCode};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use super::{AppState, Failure, images};

/// How much older than a check a member's mtime and ctime must be before an
/// equal stamp is trusted (the racy-clean rule). A write that lands in the
/// same clock tick as the stamp's times could leave the stamp unchanged; two
/// seconds is wider than the coarsest file-system tick.
pub const TRUST_AFTER: Duration = Duration::from_secs(2);
/// Stamps remembered at once. The map is cleared when it is full.
const MAX_REMEMBERED: usize = 4_096;
/// A member is hashed in reads of this size, never into one buffer.
const HASH_READ: usize = 1024 * 1024;
/// A body is streamed from the descriptor in reads of this size.
const BODY_READ: usize = 256 * 1024;
const IMMUTABLE: &str = "private, max-age=31536000, immutable";

/// What time it is, for the trust rule. A test gives its own.
pub type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// Where the member `name` lives on disk, as an absolute path: today the one
/// projection's media folder. `name` is a member name the route admitted
/// (`<64 hex>.<ext>`). This is the one lookup of a member's file, so it is
/// the one function that changes when members are kept in more than one
/// folder.
pub(crate) fn member_path(state: &AppState, name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.starts_with('.') || name.contains(['/', '\\']) {
        return None;
    }
    std::path::absolute(rosetta_store::assets::asset_root(&state.db).join(name)).ok()
}

/// The answer to one member request: `name` is admitted and `media_type` is
/// its type. A 304 for a matching `If-None-Match`, a 206 for one satisfiable
/// range, a 416 for a range that holds no byte of the member, and otherwise
/// 200 with the whole member. HEAD answers the same headers with no body.
pub(super) async fn serve(
    state: &AppState,
    name: &str,
    media_type: &'static str,
    method: &Method,
    request: &HeaderMap,
) -> Result<Response, Failure> {
    let path =
        member_path(state, name).ok_or_else(|| Failure::not_found("no such projection asset"))?;
    let digest = name
        .get(..64)
        .ok_or_else(|| Failure::not_found("no such projection asset"))?
        .to_owned();
    let members = state.members.clone();
    let expected = digest.clone();
    let (file, len) = tokio::task::spawn_blocking(move || members.open_verified(&path, &expected))
        .await
        .map_err(|error| Failure::internal(format!("asset read task failed: {error}")))??;

    let etag = format!("\"{digest}\"");
    let mut response = Response::new(Body::empty());
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(media_type));
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(
        header::ETAG,
        HeaderValue::from_str(&etag).expect("a hex digest is a header value"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(IMMUTABLE));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // `If-None-Match` is weighed before any range (RFC 9110 §13.2.2).
    let mut response = images::conditional(response, request);
    if response.status() == StatusCode::NOT_MODIFIED {
        return Ok(response);
    }
    let range = request.get(header::RANGE);
    let (first, count) = match plan(range, request.get(header::IF_RANGE), &etag, len) {
        Plan::Whole => (0, len),
        Plan::Part { first, last } => {
            *response.status_mut() = StatusCode::PARTIAL_CONTENT;
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes {first}-{last}/{len}"))
                    .expect("a byte range is a header value"),
            );
            (first, last - first + 1)
        }
        Plan::Unsatisfiable => return Ok(unsatisfiable(len)),
    };
    response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from(count));
    if method != Method::HEAD {
        *response.body_mut() = stream(file, first, count);
    }
    Ok(response)
}

/// 416: the `Content-Range` names the member's length, and the body is the
/// usual `bad_request` error.
fn unsatisfiable(len: u64) -> Response {
    let mut response = Failure(
        StatusCode::RANGE_NOT_SATISFIABLE,
        ApiError {
            details: None,
            code: ErrorCode::BadRequest,
            message: "the requested range holds no byte of this member".into(),
        },
    )
    .into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_RANGE,
        HeaderValue::from_str(&format!("bytes */{len}")).expect("a length is a header value"),
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    response
}

/// What a request's `Range` asks of a member `len` bytes long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Plan {
    /// 200: no range, or one this route ignores.
    Whole,
    /// 206: bytes `first..=last`, both inside the member.
    Part { first: u64, last: u64 },
    /// 416: a range that holds no byte of the member.
    Unsatisfiable,
}

/// The range rules (RFC 9110 §14), with no IO. One `bytes=` range is
/// answered: `a-b`, `a-` or the suffix `-n`, with `b` past the end clamped;
/// `a` at or past the end, or `-0`, is unsatisfiable. Several ranges, another
/// unit or bad syntax is ignored, and so is a range whose `If-Range` is
/// anything but the member's strong `etag` (a date or another tag).
pub(crate) fn plan(
    range: Option<&HeaderValue>,
    if_range: Option<&HeaderValue>,
    etag: &str,
    len: u64,
) -> Plan {
    let Some(range) = range else {
        return Plan::Whole;
    };
    if let Some(validator) = if_range
        && trim_ows(validator.as_bytes()) != etag.as_bytes()
    {
        return Plan::Whole;
    }
    let Ok(text) = range.to_str() else {
        return Plan::Whole;
    };
    let Some((unit, set)) = text.split_once('=') else {
        return Plan::Whole;
    };
    if !unit.eq_ignore_ascii_case("bytes") {
        return Plan::Whole;
    }
    // A list may carry empty elements and spaces around its commas.
    let mut specs = set
        .split(',')
        .map(|spec| spec.trim_matches([' ', '\t']))
        .filter(|spec| !spec.is_empty());
    let (Some(spec), None) = (specs.next(), specs.next()) else {
        return Plan::Whole;
    };
    let Some((first, last)) = spec.split_once('-') else {
        return Plan::Whole;
    };
    if first.is_empty() {
        let Some(suffix) = position(last) else {
            return Plan::Whole;
        };
        if suffix == 0 || len == 0 {
            return Plan::Unsatisfiable;
        }
        return Plan::Part {
            first: len - suffix.min(len),
            last: len - 1,
        };
    }
    let Some(first) = position(first) else {
        return Plan::Whole;
    };
    let last = if last.is_empty() {
        None
    } else {
        match position(last) {
            Some(last) if last >= first => Some(last),
            _ => return Plan::Whole,
        }
    };
    if first >= len {
        return Plan::Unsatisfiable;
    }
    Plan::Part {
        first,
        last: last.map_or(len - 1, |last| last.min(len - 1)),
    }
}

/// A byte position: one or more ASCII digits. A number past `u64` saturates,
/// which keeps its meaning here (past any member's end).
fn position(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(text.bytes().fold(0_u64, |value, digit| {
        value
            .saturating_mul(10)
            .saturating_add(u64::from(digit - b'0'))
    }))
}

fn trim_ows(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| !matches!(byte, b' ' | b'\t'))
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|byte| !matches!(byte, b' ' | b'\t'))
        .map_or(start, |end| end + 1);
    &bytes[start..end]
}

/// The body: `count` bytes from `first`, read from the verified descriptor
/// as the client takes them. A dropped client drops the stream and the file.
fn stream(file: File, first: u64, count: u64) -> Body {
    let reader = Reader {
        file: tokio::fs::File::from_std(file),
        seek: Some(first),
        left: count,
    };
    Body::from_stream(futures_util::stream::unfold(
        reader,
        |mut reader| async move {
            if reader.left == 0 {
                return None;
            }
            let chunk = reader.read_chunk().await;
            if chunk.is_err() {
                // The answer is cut short; nothing more is read.
                reader.left = 0;
            }
            Some((chunk, reader))
        },
    ))
}

struct Reader {
    file: tokio::fs::File,
    seek: Option<u64>,
    left: u64,
}

impl Reader {
    async fn read_chunk(&mut self) -> io::Result<Bytes> {
        if let Some(first) = self.seek.take() {
            self.file.seek(SeekFrom::Start(first)).await?;
        }
        let size = usize::try_from(self.left).map_or(BODY_READ, |left| left.min(BODY_READ));
        let mut chunk = vec![0; size];
        // A member that shrank under the answer ends it with an error rather
        // than a short body.
        self.file.read_exact(&mut chunk).await?;
        self.left -= size as u64;
        Ok(Bytes::from(chunk))
    }
}

/// A member file's identity and times, read from its open descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    len: u64,
    modified: Option<SystemTime>,
    changed: Option<SystemTime>,
}

impl Stamp {
    fn of(metadata: &fs::Metadata) -> Self {
        let modified = metadata.modified().ok();
        #[cfg(unix)]
        let (device, inode, changed) = {
            use std::os::unix::fs::MetadataExt;
            (
                metadata.dev(),
                metadata.ino(),
                unix_time(metadata.ctime(), metadata.ctime_nsec()),
            )
        };
        // Without a change time the modification time stands in for it.
        #[cfg(not(unix))]
        let (device, inode, changed) = (0, 0, modified);
        Self {
            device,
            inode,
            len: metadata.len(),
            modified,
            changed,
        }
    }
}

#[cfg(unix)]
fn unix_time(seconds: i64, nanos: i64) -> Option<SystemTime> {
    let nanos = u32::try_from(nanos)
        .ok()
        .filter(|nanos| *nanos < 1_000_000_000)?;
    let whole = Duration::from_secs(seconds.unsigned_abs());
    let at = if seconds >= 0 {
        SystemTime::UNIX_EPOCH.checked_add(whole)?
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(whole)?
    };
    at.checked_add(Duration::from_nanos(u64::from(nanos)))
}

#[derive(Debug, Clone, Copy)]
struct Verified {
    stamp: Stamp,
    /// When the stamp was read, just before the content hashed to the name.
    at: SystemTime,
}

/// Whether a remembered check still vouches for a descriptor's content: the
/// stamp is unchanged, and both its times are older than the check by
/// `trust_after`, so no write after the check can have kept them.
fn trusted(known: &Verified, now: &Stamp, trust_after: Duration) -> bool {
    known.stamp == *now
        && settled(now.modified, known.at, trust_after)
        && settled(now.changed, known.at, trust_after)
}

fn settled(time: Option<SystemTime>, check: SystemTime, by: Duration) -> bool {
    time.and_then(|time| time.checked_add(by))
        .is_some_and(|settled| settled <= check)
}

/// The members whose content was checked against their names, remembered by
/// absolute path and file stamp (at most 4,096; the map is cleared when it is
/// full). Two requests for one member check it once: the second waits for the
/// first.
pub struct VerifiedMembers {
    trust_after: Duration,
    clock: Clock,
    locks: Mutex<BTreeMap<PathBuf, Weak<Mutex<()>>>>,
    verified: Mutex<HashMap<PathBuf, Verified>>,
    hashes: AtomicU64,
}

impl Default for VerifiedMembers {
    fn default() -> Self {
        Self::new(TRUST_AFTER)
    }
}

impl VerifiedMembers {
    /// Trust an equal stamp once both its times are `trust_after` older than
    /// the check that saw it, by the system clock.
    pub fn new(trust_after: Duration) -> Self {
        Self::with_clock(trust_after, Arc::new(SystemTime::now))
    }

    /// As [`VerifiedMembers::new`], reading the time from `clock`.
    pub fn with_clock(trust_after: Duration, clock: Clock) -> Self {
        Self {
            trust_after,
            clock,
            locks: Mutex::default(),
            verified: Mutex::default(),
            hashes: AtomicU64::new(0),
        }
    }

    /// How many times a whole member was hashed since this map was made.
    pub fn hashes(&self) -> u64 {
        self.hashes.load(Ordering::Relaxed)
    }

    fn lock(&self, key: &Path) -> Arc<Mutex<()>> {
        let mut locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(key).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(key.to_owned(), Arc::downgrade(&lock));
        lock
    }

    /// Open the member at `path` and return the descriptor and its length,
    /// having hashed its content to `digest` unless a remembered check still
    /// vouches for it. A file that is gone, or is not a regular file at that
    /// path (a link included), is 404; content that does not hash to its name
    /// is 500 and is forgotten.
    fn open_verified(&self, path: &Path, digest: &str) -> Result<(File, u64), Failure> {
        let lock = self.lock(path);
        let _guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let checked_at = (self.clock)();
        let (file, stamp) = open_member(path)?;
        let known = self
            .verified
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(path)
            .copied();
        if known.is_some_and(|known| trusted(&known, &stamp, self.trust_after)) {
            return Ok((file, stamp.len));
        }
        let verdict = self.hash(&file, digest, &stamp);
        let mut verified = self.verified.lock().unwrap_or_else(PoisonError::into_inner);
        match verdict {
            Ok(()) => {
                if verified.len() >= MAX_REMEMBERED && !verified.contains_key(path) {
                    verified.clear();
                }
                verified.insert(
                    path.to_owned(),
                    Verified {
                        stamp,
                        at: checked_at,
                    },
                );
                Ok((file, stamp.len))
            }
            Err(failure) => {
                verified.remove(path);
                Err(failure)
            }
        }
    }

    /// Hash the whole descriptor in 1 MiB reads and hold it to `digest`. A
    /// stamp that moved while it was read fails the check too.
    fn hash(&self, file: &File, digest: &str, stamp: &Stamp) -> Result<(), Failure> {
        self.hashes.fetch_add(1, Ordering::Relaxed);
        let read_failed =
            |error: io::Error| Failure::internal(format!("reading projection asset: {error}"));
        let mut hasher = blake3::Hasher::new();
        let mut buffer = vec![0; HASH_READ];
        let mut reader: &File = file;
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    hasher.update(&buffer[..read]);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(read_failed(error)),
            }
        }
        let after = file.metadata().map_err(read_failed)?;
        if Stamp::of(&after) != *stamp {
            return Err(Failure::internal(
                "projection asset changed while it was checked",
            ));
        }
        if hasher.finalize().to_hex().as_str() != digest {
            return Err(Failure::internal(
                "projection asset failed its content hash",
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    fn remembered(&self) -> usize {
        self.verified
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

/// Open a member and read its stamp. Only a regular file at `path` itself is
/// a member: the descriptor must be the very file the path named before it
/// was opened, so a link is never followed out of the media folder.
fn open_member(path: &Path) -> Result<(File, Stamp), Failure> {
    let missing = || Failure::not_found("no such projection asset");
    let named = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(missing()),
        Err(error) => {
            return Err(Failure::internal(format!(
                "stating projection asset: {error}"
            )));
        }
    };
    if !named.file_type().is_file() {
        return Err(missing());
    }
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(missing()),
        Err(error) => {
            return Err(Failure::internal(format!(
                "opening projection asset: {error}"
            )));
        }
    };
    let opened = file
        .metadata()
        .map_err(|error| Failure::internal(format!("stating projection asset: {error}")))?;
    let stamp = Stamp::of(&opened);
    let before = Stamp::of(&named);
    if !opened.is_file() || (stamp.device, stamp.inode) != (before.device, before.inode) {
        return Err(missing());
    }
    Ok((file, stamp))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, Write};

    const FIXTURE: &str = include_str!("../../tests/fixtures/ranges.json");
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
}
