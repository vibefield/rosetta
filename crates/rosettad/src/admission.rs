//! History storage admission over a private child pipe. A sequence is local
//! to one spawn, never recovered or reused by a replacement process. Neither
//! paths nor captured content belong on this channel. A conventional launch
//! does not install the provider and keeps its normal stdin/stdout contract.
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use rosetta_admission::Permit;
use same_file::Handle;

mod sqlite;

static SQLITE_BUILD: OnceLock<(String, String)> = OnceLock::new();

/// Check the engine linked into this process before touching a store. The
/// WAL reset fix is required even when the daemon is the sole writer, since
/// checkpointing can involve another connection. Require the exact bundled
/// source from the build headers so a different package cannot pass silently.
fn verify_sqlite_build() -> io::Result<()> {
    use rusqlite::{Connection, ffi};
    if rusqlite::version_number() < 3_051_003 {
        return Err(unavailable());
    }
    let (version, source): (String, String) = Connection::open_in_memory()
        .and_then(|conn| {
            conn.query_row("SELECT sqlite_version(), sqlite_source_id()", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
        })
        .map_err(|_| unavailable())?;
    if version.as_bytes() != ffi::SQLITE_VERSION.to_bytes()
        || source.as_bytes() != ffi::SQLITE_SOURCE_ID.to_bytes()
    {
        return Err(unavailable());
    }
    SQLITE_BUILD
        .set((version, source))
        .map_err(|_| unavailable())
}

pub(crate) fn sqlite_build() -> Option<&'static (String, String)> {
    SQLITE_BUILD.get()
}

// The standing grant covers startup and filesystem metadata. SQLite file
// growth and the other known byte paths use additional shared windows.
const OPEN: u64 = 64 * 1024 * 1024;
const WINDOW: u64 = 8 * 1024 * 1024;
const INTERVAL: Duration = Duration::from_secs(1);
const DEADLINE: Duration = Duration::from_secs(15);
static STOP: AtomicBool = AtomicBool::new(false);

pub(crate) fn stopping() -> bool {
    STOP.load(Ordering::Acquire)
}
fn unavailable() -> io::Error {
    io::Error::other("managed History storage unavailable")
}

/// Keep handles to all three roots. Checking the directory name alone would
/// silently re-enable a writer on a different mount at the original path.
struct Directory(PathBuf, Handle);
impl Directory {
    fn open(path: &Path) -> io::Result<Self> {
        if !path.is_absolute() || !path.symlink_metadata()?.is_dir() {
            return Err(unavailable());
        }
        Ok(Self(path.to_owned(), Handle::from_path(path)?))
    }
    fn check(&self) -> io::Result<()> {
        if !self.0.symlink_metadata()?.is_dir() || Handle::from_path(&self.0)? != self.1 {
            return Err(unavailable());
        }
        Ok(())
    }
}

struct Window {
    remaining: u64,
    ticket: Permit,
}
#[derive(Default)]
struct Account {
    sequence: u64,
    window: Option<Window>,
    // A permit may be held across a concurrent write into a previous
    // window. Send its retirement only after the last reference is gone.
    loans: Vec<(u64, Weak<dyn Send + Sync>)>,
}
impl Account {
    fn request(
        &mut self,
        peak: u64,
        exchange: impl FnOnce(u64, u64, &[u64]) -> io::Result<()>,
    ) -> io::Result<()> {
        let seq = self.sequence.checked_add(1).ok_or_else(unavailable)?;
        let retired: Vec<_> = self
            .loans
            .iter()
            .filter(|(_, token)| token.strong_count() == 0)
            .map(|(id, _)| *id)
            .collect();
        exchange(seq, peak, &retired)?;
        self.sequence = seq;
        self.loans.retain(|(id, _)| !retired.contains(id));
        Ok(())
    }
    fn grant(
        &mut self,
        bytes: u64,
        exchange: impl FnOnce(u64, u64, &[u64]) -> io::Result<()>,
    ) -> io::Result<Permit> {
        if self.window.as_ref().is_none_or(|w| w.remaining < bytes) {
            self.window = None;
            let peak = bytes.max(WINDOW);
            self.request(peak, exchange)?;
            let ticket: Permit = Arc::new(());
            self.loans.push((self.sequence, Arc::downgrade(&ticket)));
            self.window = Some(Window {
                remaining: peak,
                ticket,
            });
        }
        let window = self.window.as_mut().ok_or_else(unavailable)?;
        window.remaining -= bytes;
        let grant = window.ticket.clone();
        if window.remaining == 0 {
            self.window = None;
        }
        Ok(grant)
    }
}

/// The parent answers every request on this child's private stdin. Hold one
/// complete record under stdout's lock so ordinary JSON reports may interleave.
fn exchange(seq: u64, bytes: u64, retired: &[u64]) -> io::Result<()> {
    {
        let mut out = io::stdout().lock();
        write!(out, "@vf-capacity/2 {seq} {bytes}")?;
        for id in retired {
            write!(out, " {id}")?;
        }
        writeln!(out)?;
        out.flush()?;
    }
    // The parent may request a graceful drain while a grant is in flight.
    // Keep servicing the last flushes until the daemon has actually exited.
    loop {
        let mut response = String::new();
        io::stdin().lock().take(64).read_line(&mut response)?;
        if response == format!("allow {seq}\n") {
            return Ok(());
        }
        if response != "stop\n" || STOP.swap(true, Ordering::AcqRel) {
            return Err(unavailable());
        }
    }
}

struct Channel {
    roots: Vec<Directory>,
    account: Mutex<Account>,
    last_response: Mutex<Instant>,
    failed: AtomicBool,
}
impl Channel {
    fn request<T>(&self, act: impl FnOnce(&mut Account) -> io::Result<T>) -> io::Result<T> {
        if self.failed.load(Ordering::Acquire) {
            return Err(unavailable());
        }
        let mut account = self.account.lock().map_err(|_| unavailable())?;
        if self.failed.load(Ordering::Acquire) {
            return Err(unavailable());
        }
        let result = (|| {
            for dir in &self.roots {
                dir.check()?;
            }
            let before = account.sequence;
            let result = act(&mut account)?;
            if before != account.sequence {
                for dir in &self.roots {
                    dir.check()?;
                }
                *self.last_response.lock().map_err(|_| unavailable())? = Instant::now();
            }
            Ok(result)
        })();
        if result.is_err() {
            self.failed.store(true, Ordering::Release);
        }
        result
    }
}

pub(crate) fn install(data: &Path, scratch: &Path, export: Option<&Path>) -> io::Result<()> {
    let roots = [Some(data), Some(scratch), export]
        .into_iter()
        .flatten()
        .map(Directory::open)
        .collect::<io::Result<Vec<_>>>()?;
    let channel = Arc::new(Channel {
        roots,
        account: Mutex::default(),
        last_response: Mutex::new(Instant::now()),
        failed: AtomicBool::new(false),
    });
    let monitor = Arc::clone(&channel);
    // Independent watchdog also bounds a stalled supervisor pipe. A
    // disconnected child must not serve stale reads, finalize a migration or
    // run path-based cleanup. Let restart recovery inspect unfinished stages.
    std::thread::Builder::new()
        .name("history-fence".into())
        .spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(250));
                if monitor.failed.load(Ordering::Acquire)
                    || monitor
                        .last_response
                        .lock()
                        .map_or(true, |last| last.elapsed() > DEADLINE)
                {
                    eprintln!("managed History capacity channel expired");
                    std::process::exit(74);
                }
            }
        })?;
    channel.request(|a| a.request(OPEN, exchange))?;
    let watch = Arc::clone(&channel);
    std::thread::Builder::new()
        .name("history-heartbeat".into())
        .spawn(move || {
            loop {
                std::thread::sleep(INTERVAL);
                if watch.request(|a| a.request(0, exchange)).is_err() {
                    return;
                }
            }
        })?;
    rosetta_admission::install(Box::new(move |peak| {
        channel.request(|a| a.grant(peak, exchange))
    }))?;
    sqlite::install(scratch)?;
    verify_sqlite_build()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn completion_cannot_release_an_overlapping_write() {
        let mut a = Account::default();
        let first = a
            .grant(1, |seq, n, r| {
                assert_eq!((seq, n, r), (1, WINDOW, &[][..]));
                Ok(())
            })
            .unwrap();
        let other = a
            .grant(4, |_, _, _| panic!("must share the window"))
            .unwrap();
        drop(first);
        let large = a
            .grant(WINDOW + 1, |seq, n, r| {
                assert_eq!((seq, n, r), (2, WINDOW + 1, &[][..]));
                Ok(())
            })
            .unwrap();
        drop(other);
        a.request(0, |_, _, r| {
            assert_eq!(r, &[1]);
            Ok(())
        })
        .unwrap();
        drop(large);
        a.request(0, |_, _, r| {
            assert_eq!(r, &[2]);
            Ok(())
        })
        .unwrap();
        assert!(a.loans.is_empty());
    }
    #[test]
    fn refused_grant_cannot_supply_a_permit() {
        let mut a = Account::default();
        assert!(a.grant(1, |_, _, _| Err(unavailable())).is_err());
        assert!(a.window.is_none() && a.loans.is_empty());
    }
}
