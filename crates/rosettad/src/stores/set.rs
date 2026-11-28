//! The daemon's stores as its transport reads and changes them: the list of
//! store folders, the sessions one store owns, and the reload and the delete,
//! which it hands on (`reload.rs`, `delete.rs`) under the enrollment mutex.
//!
//! The list is of FOLDERS, not of the record: every folder under
//! `<db>.stores` whose name does not begin with a dot is a row. The record's
//! stores come first in its order, then the folders it neither names nor
//! deletes (retired: served read-only, no engine), in name order. A folder the
//! record names in `delete` reads `deleting` until it is gone.
//!
//! A daemon of one store has a control too ([`Stores::home`]): it lists its
//! one store in format 1 with the sources its engine reads (what the file, the
//! flags and the roll call made of the agents' roots, as the engine says it in
//! [`Reading`]), lists that store's sessions, and refuses a reload and a
//! delete, as a state with no control would.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rosetta_protocol::{
    DeleteStoreResponse, ReloadResponse, StoreRow, StoreSession, StoreSessionsResponse,
    StoreSource, StoreSourceState, StoreState, StoresResponse,
};
use rosetta_search::{SearchBackend, SearchState};
use rosetta_server::{
    ControlError, DaemonHealth, FootprintSource, HOME_STORE, Hub, IngestPhase, ProjectionReader,
    StoreControl,
};

use crate::engine::now_ms;
use crate::enroll::RuntimeTarget;
use crate::runtime_ledger::is_layout_root;
use crate::stores::Record;
use crate::stores::paths::stores_root;
use crate::stores::spec::StoreSpec;

/// The most sessions one page of [`StoreControl::sessions`] answers.
pub(crate) const MAX_SESSIONS_PAGE: usize = 5_000;

/// Where a store's engine is in its life, as the daemon saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Life {
    /// Its engine runs and has not handed the transport its parts yet.
    Starting,
    /// Its engine serves; its state is its ingest's (`building` or `live`).
    Serving,
    /// Its engine returned an error; the text is the error.
    Failed(String),
    /// Its projection is rebuilt from its ledger before its engine opens it,
    /// while the other stores serve.
    Rebuilding,
}

/// What the daemon keeps of a store it serves, to answer for it.
#[derive(Clone)]
pub(crate) struct Served {
    pub(crate) projection: Arc<ProjectionReader>,
    pub(crate) search: Arc<dyn SearchBackend>,
    /// `None` for a retired store, which runs no engine.
    pub(crate) health: Option<Arc<DaemonHealth>>,
    pub(crate) footprint: Option<FootprintSource>,
}

struct Entry {
    life: Life,
    served: Option<Served>,
}

/// The sources an engine reads, as it says them once this start's consent is
/// settled (and again when a roll call grants more): one per runtime it
/// reads, in its census order. Empty until then.
#[derive(Default)]
pub(crate) struct Reading(Mutex<Vec<StoreSource>>);

impl Reading {
    /// What the engine reads now: `targets` it was given consent for.
    pub(crate) fn say<'a>(&self, targets: impl Iterator<Item = &'a RuntimeTarget>) {
        let sources = targets
            .map(|target| StoreSource {
                kind: target.kind().to_string(),
                root: target
                    .is_enrolled()
                    .then(|| target.runtime.data_root.clone()),
                runtime_id: target.id().to_string(),
                label: target.label.clone(),
                state: if target.root.is_dir() {
                    StoreSourceState::Active
                } else {
                    StoreSourceState::Missing
                },
            })
            .collect();
        *lock(&self.0) = sources;
    }

    fn sources(&self) -> Vec<StoreSource> {
        lock(&self.0).clone()
    }
}

/// The store set's controller, which the transport holds as its
/// [`StoreControl`].
pub(crate) struct Stores {
    /// `<db>.stores`.
    root: PathBuf,
    record: Mutex<Record>,
    hub: Arc<Hub>,
    entries: Mutex<BTreeMap<String, Entry>>,
    /// Held by a reload and a delete for as long as they change the set.
    enrollment: Mutex<()>,
    /// A daemon of one store: what its engine reads, which its one row lists
    /// as its sources. `None` for a record of stores, whose rows list the
    /// record's sources.
    reading: Option<Arc<Reading>>,
}

impl Stores {
    /// The one store of a daemon of one store, `_home`, served into `hub`;
    /// its sources are what its engine says it reads.
    pub(crate) fn home(db: &Path, hub: Arc<Hub>, reading: Arc<Reading>) -> Self {
        let record = Record {
            path: PathBuf::new(),
            format: crate::enroll::ENROLLMENT_FORMAT,
            stores: vec![StoreSpec {
                name: HOME_STORE.to_string(),
                sources: Vec::new(),
            }],
            delete: Vec::new(),
            warnings: Vec::new(),
            format1: None,
        };
        Self {
            reading: Some(reading),
            ..Self::new(db, record, hub)
        }
    }

    /// The stores of `record`, served from `db`'s store folder into `hub`.
    pub(crate) fn new(db: &Path, record: Record, hub: Arc<Hub>) -> Self {
        let entries = record
            .stores
            .iter()
            .map(|store| {
                (
                    store.name.clone(),
                    Entry {
                        life: Life::Starting,
                        served: None,
                    },
                )
            })
            .collect();
        Self {
            root: stores_root(db),
            record: Mutex::new(record),
            hub,
            entries: Mutex::new(entries),
            enrollment: Mutex::new(()),
            reading: None,
        }
    }

    /// Whether this is a daemon of one store, which reads its sets from no
    /// record of stores.
    fn one_store(&self) -> bool {
        lock(&self.record).format == crate::enroll::ENROLLMENT_FORMAT
    }

    /// The record the daemon runs.
    pub(crate) fn record(&self) -> Record {
        lock(&self.record).clone()
    }

    /// The enrollment mutex: a reload and a delete hold it while they change
    /// the set.
    pub(crate) fn enrollment(&self) -> MutexGuard<'_, ()> {
        lock(&self.enrollment)
    }

    pub(crate) fn hub(&self) -> &Arc<Hub> {
        &self.hub
    }

    pub(crate) fn set_life(&self, name: &str, life: Life) {
        lock(&self.entries)
            .entry(name.to_string())
            .or_insert(Entry {
                life: Life::Starting,
                served: None,
            })
            .life = life;
    }

    /// `name` serves: its engine handed the transport its parts, or (a
    /// retired folder) it was opened read-only.
    pub(crate) fn serve(&self, name: &str, served: Served) {
        let mut entries = lock(&self.entries);
        let entry = entries.entry(name.to_string()).or_insert(Entry {
            life: Life::Serving,
            served: None,
        });
        if matches!(entry.life, Life::Starting | Life::Rebuilding) {
            entry.life = Life::Serving;
        }
        entry.served = Some(served);
    }

    /// Store folders under `<db>.stores` whose names begin with no dot, in
    /// name order. A missing root has none.
    pub(crate) fn folders(root: &Path) -> Vec<String> {
        let Ok(read) = std::fs::read_dir(root) else {
            return Vec::new();
        };
        let mut names: Vec<String> = read
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| !name.starts_with('.'))
            .collect();
        names.sort();
        names
    }

    /// Folders the record neither names in `stores` nor in `delete`: served
    /// read-only, with no engine.
    pub(crate) fn retired(root: &Path, record: &Record) -> Vec<String> {
        Self::folders(root)
            .into_iter()
            .filter(|name| record.store(name).is_none() && !record.delete.contains(name))
            .collect()
    }

    fn row(&self, name: &str, record: &Record, entries: &BTreeMap<String, Entry>) -> StoreRow {
        let spec = record.store(name);
        let entry = entries.get(name);
        let served = entry.and_then(|entry| entry.served.as_ref());
        let state = if record.delete.iter().any(|deleted| deleted == name) {
            StoreState::Deleting
        } else if spec.is_none() && record.format != crate::enroll::ENROLLMENT_FORMAT {
            StoreState::Retired
        } else {
            match entry.map(|entry| &entry.life) {
                None | Some(Life::Starting) => StoreState::Starting,
                Some(Life::Rebuilding) => StoreState::Rebuilding,
                Some(Life::Failed(_)) => StoreState::Failed,
                Some(Life::Serving) => match served.and_then(|served| served.health.as_ref()) {
                    Some(health)
                        if health.snapshot(&self.hub, now_ms()).ingest.phase
                            != IngestPhase::Live =>
                    {
                        StoreState::Building
                    }
                    _ => StoreState::Live,
                },
            }
        };
        let sources = match &self.reading {
            Some(reading) if name == HOME_STORE => Some(reading.sources()),
            _ => None,
        };
        let sources = sources.unwrap_or_else(|| {
            spec.map(|spec| {
                spec.sources
                    .iter()
                    .map(|source| StoreSource {
                        kind: source.kind().to_string(),
                        root: source.root.clone(),
                        runtime_id: source.runtime_id.clone(),
                        label: source.label.clone(),
                        state: if source.missing {
                            StoreSourceState::Missing
                        } else {
                            StoreSourceState::Active
                        },
                    })
                    .collect()
            })
            .unwrap_or_default()
        });
        let storage = served
            .and_then(|served| served.footprint.as_ref())
            .and_then(|footprint| footprint().storage);
        StoreRow {
            name: name.to_string(),
            state,
            named: spec.is_some(),
            sources,
            sessions: self.hub.owned_count(name) as u64,
            bytes: storage.as_ref().map(|storage| {
                storage.record_bytes
                    + storage.archive_bytes
                    + storage.search_bytes
                    + storage.media_bytes
            }),
            measured_at: storage.as_ref().map(|storage| storage.measured_at),
            canonical_ready: served.is_some_and(|served| served.projection.is_published()),
            search: served.map_or_else(SearchState::building, |served| served.search.state()),
            error: match entry.map(|entry| &entry.life) {
                Some(Life::Failed(error)) => Some(error.clone()),
                _ => None,
            },
        }
    }

    /// Whether `name` is a store this daemon answers for.
    fn knows(&self, name: &str, record: &Record) -> bool {
        if record.format == crate::enroll::ENROLLMENT_FORMAT {
            return name == HOME_STORE;
        }
        record.store(name).is_some() || Self::folders(&self.root).iter().any(|it| it == name)
    }
}

impl StoreControl for Stores {
    fn list(&self) -> StoresResponse {
        let record = lock(&self.record);
        let entries = lock(&self.entries);
        let names: Vec<String> = if record.format == crate::enroll::ENROLLMENT_FORMAT {
            vec![HOME_STORE.to_string()]
        } else {
            let folders = Self::folders(&self.root);
            let mut names: Vec<String> = record
                .stores
                .iter()
                .map(|store| store.name.clone())
                .collect();
            names.extend(
                folders
                    .into_iter()
                    .filter(|name| record.store(name).is_none()),
            );
            names
        };
        StoresResponse {
            format: record.format,
            stores: names
                .iter()
                .map(|name| self.row(name, &record, &entries))
                .collect(),
            legacy: None,
            split: None,
        }
    }

    fn sessions(
        &self,
        name: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<StoreSessionsResponse, ControlError> {
        if !(1..=MAX_SESSIONS_PAGE).contains(&limit) {
            return Err(ControlError::Invalid(format!(
                "limit must be 1 to {MAX_SESSIONS_PAGE}"
            )));
        }
        let after = match cursor {
            None => None,
            Some(cursor) => Some(
                cursor
                    .strip_prefix(CURSOR)
                    .filter(|after| !after.is_empty())
                    .ok_or_else(|| ControlError::Invalid("bad cursor".to_string()))?
                    .to_string(),
            ),
        };
        if !self.knows(name, &lock(&self.record)) {
            return Err(ControlError::NotFound(format!("no store named {name:?}")));
        }
        let runtimes: BTreeMap<String, (String, String)> = self
            .hub
            .runtimes()
            .into_iter()
            .map(|runtime| (runtime.id, (runtime.kind, runtime.data_root)))
            .collect();
        let mut owned: Vec<_> = self
            .hub
            .sessions()
            .into_iter()
            .filter(|session| session.id == session.root_session_id)
            .filter(|session| {
                after
                    .as_deref()
                    .is_none_or(|after| session.id.as_str() > after)
            })
            .filter(|session| self.hub.owner(&session.id).as_deref() == Some(name))
            .collect();
        owned.sort_by(|left, right| left.id.cmp(&right.id));
        let more = owned.len() > limit;
        owned.truncate(limit);
        let next = more
            .then(|| owned.last().map(|last| format!("{CURSOR}{}", last.id)))
            .flatten();
        let sessions = owned
            .into_iter()
            .map(|session| {
                let (kind, data_root) = runtimes
                    .get(&session.runtime_id)
                    .cloned()
                    .unwrap_or_default();
                StoreSession {
                    kind,
                    root: (!data_root.is_empty() && !is_layout_root(&data_root))
                        .then_some(data_root),
                    runtime_id: session.runtime_id,
                    native_session_id: session.native_session_id,
                    session_id: session.id,
                    cwd: session.cwd,
                    first_at: (session.started_at > 0).then_some(session.started_at),
                    last_at: (session.updated_at > 0).then_some(session.updated_at),
                    bytes: None,
                }
            })
            .collect();
        Ok(StoreSessionsResponse {
            name: name.to_string(),
            sessions,
            next,
        })
    }

    fn reload(&self, wait: Duration) -> Result<ReloadResponse, ControlError> {
        if self.one_store() {
            return Err(ControlError::Invalid(
                "this daemon reads its sets from a file of format 1; a reload needs a record of stores"
                    .to_string(),
            ));
        }
        crate::stores::reload::apply(self, wait)
    }

    fn delete(&self, name: &str) -> Result<DeleteStoreResponse, ControlError> {
        if self.one_store() {
            return Err(if name == HOME_STORE {
                ControlError::Invalid(
                    "the home store is deleted with its data root, never alone".to_string(),
                )
            } else {
                ControlError::NotFound(format!("no store named {name:?}"))
            });
        }
        crate::stores::delete::delete(self, name)
    }
}

/// A sessions cursor: this prefix, then the last session id answered.
const CURSOR: &str = "after:";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
#[path = "set_tests.rs"]
mod tests;
