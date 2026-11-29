//! A media member by its address, `/api/assets/<digest>.<ext>`: answered from
//! the open file, whole or by one byte range (RFC 9110 §14), and checked
//! against its name once rather than at every request.
//!
//! - [`member_at`] is the one place a member's file is looked up. Every read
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
//! - A member is opened and sent as work of the store whose folder holds it
//!   (`images::ImageCache`, the store's one count of what it is answering).
//!   A store being deleted takes no more: a member asked of it is 404, a
//!   member being sent is cut short at its next read, and the delete waits,
//!   within its bound, for the reads already handed to a connection to be
//!   written. A HEAD, a 304 and a 416 send nothing of the member and hold
//!   nothing once they are answered.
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

/// Where the member `name` lives on disk, as an absolute path: the media
/// folder of the first store, in store order, that holds a file of that name
/// (a member is named by its content, so any store's copy is the right
/// bytes), else where the first store would keep it. With it, the store whose
/// folder holds the member (`None` when no store holds it, or the state
/// serves no store). A store that takes no more work (it is being deleted)
/// is passed over, so a member it shares with another store is the other's
/// to answer. `name` is a member name the route admitted
/// (`<64 hex>.<ext>`). This is the asset route's one lookup of a member's
/// file.
pub(crate) fn member_at(
    state: &AppState,
    name: &str,
) -> Option<(PathBuf, Option<Arc<crate::stores::StoreHandle>>)> {
    if name.is_empty() || name.starts_with('.') || name.contains(['/', '\\']) {
        return None;
    }
    let at = |db: &Path| std::path::absolute(rosetta_store::assets::asset_root(db).join(name)).ok();
    let mut stores = state.stores.all();
    stores.retain(|store| !store.images.is_closed());
    for store in &stores {
        if let Some(path) = at(&store.db)
            && path.is_file()
        {
            return Some((path, Some(store.clone())));
        }
    }
    let first = stores
        .first()
        .map_or(state.db.as_path(), |store| store.db.as_path());
    at(first).map(|path| (path, None))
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
    let missing = || Failure::not_found("no such projection asset");
    let digest = name.get(..64).ok_or_else(missing)?.to_owned();
    // Opened and checked as work of the store that holds it: a store being
    // deleted takes none, and waits for a check under way. One that closes
    // between the lookup and the work is looked past once, for another store
    // that holds the member.
    let (mut path, mut store) = member_at(state, name).ok_or_else(missing)?;
    let mut opening = store.as_ref().map(|store| store.images.enter());
    if matches!(opening, Some(None)) {
        (path, store) = member_at(state, name).ok_or_else(missing)?;
        opening = store.as_ref().map(|store| store.images.enter());
    }
    let opening = opening.map(|begun| begun.ok_or_else(missing)).transpose()?;
    let store = store.map(|store| store.images.clone());
    let members = state.members.clone();
    let expected = digest.clone();
    let (file, len) = tokio::task::spawn_blocking(move || {
        let _opening = opening;
        members.open_verified(&path, &expected)
    })
    .await
    .map_err(|error| Failure::internal(format!("asset read task failed: {error}")))??;
    // A store that closed while its member was being opened and checked
    // answers nothing of it: no head of a 200 for a body that would be cut
    // at its first read.
    if store.as_ref().is_some_and(|store| store.is_closed()) {
        return Err(missing());
    }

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
        *response.body_mut() = stream(file, first, count, store);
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
/// Each read is work of `store`, the cache of the store that holds the
/// member: once it is closed the body ends with an error, so the connection
/// ends short of the length it announced.
fn stream(file: File, first: u64, count: u64, store: Option<Arc<images::ImageCache>>) -> Body {
    let reader = Reader {
        file: tokio::fs::File::from_std(file),
        seek: Some(first),
        left: count,
        store,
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
    store: Option<Arc<images::ImageCache>>,
}

impl Reader {
    async fn read_chunk(&mut self) -> io::Result<Bytes> {
        // Under way from here until the connection has written these bytes.
        // The open descriptor would read on after its store's folder is
        // gone, so a closed store's member is read no further.
        let closed = || io::Error::other("the store of this member was deleted");
        let reading = match &self.store {
            Some(store) => Some(store.enter().ok_or_else(closed)?),
            None => None,
        };
        if let Some(first) = self.seek.take() {
            self.file.seek(SeekFrom::Start(first)).await?;
        }
        let size = usize::try_from(self.left).map_or(BODY_READ, |left| left.min(BODY_READ));
        let mut chunk = vec![0; size];
        // A member that shrank under the answer ends it with an error rather
        // than a short body.
        self.file.read_exact(&mut chunk).await?;
        self.left -= size as u64;
        match reading {
            Some(reading) => reading.bytes(chunk).ok_or_else(closed),
            None => Ok(Bytes::from(chunk)),
        }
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
mod tests;
