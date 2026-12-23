//! server::stores — what a daemon of several stores hands the transport.
//!
//! A store is a named folder of its own: a projection, a search sidecar, a
//! media folder with its renditions. One daemon serves every store it holds.
//! Lists, `/ws/meta` and the meta snapshot read the hub's merged mirror
//! ([`crate::hub::Hub`]), and a session is read from the store that OWNS it
//! ([`crate::hub::Hub::owner`]): the first store in record order that holds
//! it listed and published. A daemon whose record names no store serves one,
//! [`HOME_STORE`], at its own `--db`.
//!
//! Two traits are the daemon's side of the seam. [`StoreSelection`] answers
//! whether a store's sources select a session; it decides what a reload
//! copies, never which store is read. [`StoreControl`] answers the store
//! routes: the list, one store's sessions, a reload and a delete. Neither is
//! implemented here: the transport only holds them.

use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rosetta_protocol::{
    DeleteStoreResponse, ReloadResponse, StoreSessionsResponse, StoresResponse,
};
use rosetta_search::SearchBackend;

use crate::consent::BoostLedger;
use crate::health::DaemonHealth;
use crate::http::images::ImageCache;
use crate::http::{ProjectionReader, RawCommandReader};

/// The one store of a daemon whose record names none: today's `--db`.
pub const HOME_STORE: &str = "_home";

/// Whether a store's sources select a session of a runtime. A store selects;
/// it owns a session only once it holds it listed and published.
pub trait StoreSelection: Send + Sync {
    fn selects(&self, runtime_id: &str, native_session_id: &str, cwd: Option<&str>) -> bool;
}

/// The store routes' answers, from the daemon that runs the stores. Each
/// call is synchronous: the transport runs it off its async workers.
pub trait StoreControl: Send + Sync {
    /// `GET /api/stores`: every store folder the daemon holds, in record
    /// order.
    fn list(&self) -> StoresResponse;
    /// `GET /api/stores/{name}/sessions`: the top-level sessions the store
    /// owns, by session id, at most `limit` after `cursor`.
    fn sessions(
        &self,
        name: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<StoreSessionsResponse, ControlError>;
    /// `POST /api/enrollment/reload`: re-read the record and apply it,
    /// answering once every newly selected session is listed or `wait` ends.
    fn reload(&self, wait: Duration) -> Result<ReloadResponse, ControlError>;
    /// `POST /api/stores/{name}/delete`: delete one store and its folder.
    fn delete(&self, name: &str) -> Result<DeleteStoreResponse, ControlError>;
    /// `POST /api/pricing`: put a price file in use and keep it for the next
    /// start.
    fn adopt_prices(&self, file: &str) -> Result<(), ControlError>;
}

/// Why a store call was refused. The transport maps each variant to the
/// status its doc names; nothing here speaks HTTP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlError {
    /// 400: the request, or the record it asked to apply, is refused. The
    /// text says why.
    Invalid(String),
    /// 409: the store's state does not allow it now (the record still names
    /// it, a split is running, the record's format differs).
    Conflict(String),
    /// 404: no store of that name.
    NotFound(String),
    /// 503: the daemon is stopping.
    ShuttingDown,
    /// 500: the daemon failed to do what it should have.
    Internal(String),
}

impl fmt::Display for ControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(why)
            | Self::Conflict(why)
            | Self::NotFound(why)
            | Self::Internal(why) => f.write_str(why),
            Self::ShuttingDown => f.write_str("the daemon is shutting down"),
        }
    }
}

impl std::error::Error for ControlError {}

/// One store, as the transport reads it: where its folder is, its canonical
/// read target, its search, and what a live engine attaches.
pub struct StoreHandle {
    pub name: String,
    /// The store's projection path; its media and search folders derive
    /// from it.
    pub db: Arc<PathBuf>,
    pub projection: Arc<ProjectionReader>,
    pub search: Arc<dyn SearchBackend>,
    pub raw_commands: Option<Arc<dyn RawCommandReader>>,
    pub health: Option<Arc<DaemonHealth>>,
    pub boost: Option<Arc<BoostLedger>>,
    /// Display renditions, built on this store's own media folder, so they
    /// live and go with its folder.
    pub(crate) images: Arc<ImageCache>,
}

impl StoreHandle {
    /// A store over `db`, its renditions cached beside its own media.
    pub fn new(
        name: impl Into<String>,
        db: PathBuf,
        projection: Arc<ProjectionReader>,
        search: Arc<dyn SearchBackend>,
    ) -> Self {
        let images = Arc::new(ImageCache::new(&db));
        Self::sharing(name, Arc::new(db), projection, search, images)
    }

    /// A store over objects the caller already holds (the one store a
    /// single-store [`crate::http::AppState`] builds over its own).
    pub(crate) fn sharing(
        name: impl Into<String>,
        db: Arc<PathBuf>,
        projection: Arc<ProjectionReader>,
        search: Arc<dyn SearchBackend>,
        images: Arc<ImageCache>,
    ) -> Self {
        Self {
            name: name.into(),
            db,
            projection,
            search,
            raw_commands: None,
            health: None,
            boost: None,
            images,
        }
    }

    /// Take no more renditions of this store's pictures and send no more of
    /// its members (it is being deleted), and wait at most `wait` for what is
    /// under way to end, each piece when its bytes have been written. `false`
    /// when some was still under way at the end of the wait. A rendition that
    /// ends after this was called answers 404, and a member being sent is cut
    /// short.
    pub fn close_renditions(&self, wait: std::time::Duration) -> bool {
        self.images.close(wait)
    }

    /// This handle over `other`'s image cache when both are over the same
    /// folder: a store keeps one cache whatever handle serves it (its engine
    /// started again, its reads held on disk meanwhile), so closing it at a
    /// delete waits for every rendition of the store under way.
    pub fn sharing_renditions_of(mut self, other: &StoreHandle) -> Self {
        if self.db == other.db {
            self.images = other.images.clone();
        }
        self
    }

    /// Attach the store's append-only-ledger reader.
    pub fn with_raw_commands(mut self, reader: Arc<dyn RawCommandReader>) -> Self {
        self.raw_commands = Some(reader);
        self
    }

    /// Attach the store engine's health surface.
    pub fn with_health(mut self, health: Arc<DaemonHealth>) -> Self {
        self.health = Some(health);
        self
    }

    /// Attach the store engine's boost queue.
    pub fn with_boost(mut self, boost: Arc<BoostLedger>) -> Self {
        self.boost = Some(boost);
        self
    }
}

/// The stores a daemon serves, in record order. Names are unique: a handle
/// of a name already held replaces it in place.
///
/// The set keeps a generation: it moves by one at every add, every remove
/// and every change of the order, and at nothing else, so a value it had is
/// never read again in this daemon's life. The artifact library's revision
/// can come back to a value it had once a store comes and goes; a cursor
/// that binds the generation beside it refuses what was read before.
#[derive(Default)]
pub struct StoreSet {
    stores: RwLock<Vec<Arc<StoreHandle>>>,
    generation: AtomicU64,
}

impl StoreSet {
    /// A set of the stores given, in that order: each is an add, so the
    /// generation starts at the number of names.
    pub fn new(stores: Vec<Arc<StoreHandle>>) -> Self {
        let set = Self::default();
        for store in stores {
            set.insert(store);
        }
        set
    }

    /// The set's generation. A reader that binds it beside a value read from
    /// the stores (the library's revision) reads it FIRST: a change that falls
    /// between the two reads then leaves the older generation bound, which the
    /// next read refuses, and never the newer one beside an older value. A
    /// writer changes the hub first and this set last (a reorder sets the
    /// hub's order before the set's); an add is the exception, putting its
    /// handle here before the hub learns the store, so that a handle exists
    /// before its partition can own a session.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Every store, in record order.
    pub fn all(&self) -> Vec<Arc<StoreHandle>> {
        self.read().clone()
    }

    pub fn get(&self, name: &str) -> Option<Arc<StoreHandle>> {
        self.read().iter().find(|store| store.name == name).cloned()
    }

    /// Add a store at the end of the order, or replace the handle of the
    /// same name where it stands (a reload restarts a store's engine). Only
    /// an add moves the generation.
    pub fn insert(&self, store: Arc<StoreHandle>) {
        let mut stores = self.write();
        match stores.iter_mut().find(|held| held.name == store.name) {
            Some(held) => *held = store,
            None => {
                stores.push(store);
                self.next_generation();
            }
        }
    }

    /// Put the named stores first, in the order given; a store the list does
    /// not name keeps its place after them, in its old order. A name the set
    /// does not hold is skipped. The generation moves when the order did.
    pub fn set_order(&self, names: &[String]) {
        let mut stores = self.write();
        let was: Vec<Arc<StoreHandle>> = stores.clone();
        let mut rest = std::mem::take(&mut *stores);
        for name in names {
            if let Some(at) = rest.iter().position(|store| &store.name == name) {
                stores.push(rest.remove(at));
            }
        }
        stores.append(&mut rest);
        if stores
            .iter()
            .zip(&was)
            .any(|(now, before)| now.name != before.name)
        {
            self.next_generation();
        }
    }

    /// Take a store out; a remove that removed one moves the generation.
    pub fn remove(&self, name: &str) -> Option<Arc<StoreHandle>> {
        let mut stores = self.write();
        let at = stores.iter().position(|store| store.name == name)?;
        let removed = stores.remove(at);
        self.next_generation();
        Some(removed)
    }

    /// Called with the write guard held, so a reader of the set never sees
    /// a change without its generation once the guard is gone.
    fn next_generation(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Vec<Arc<StoreHandle>>> {
        self.stores.read().expect("store set poisoned")
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Vec<Arc<StoreHandle>>> {
        self.stores.write().expect("store set poisoned")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handle(db: &str) -> StoreHandle {
        let db = PathBuf::from(db);
        StoreHandle::new(
            "alpha",
            db.clone(),
            Arc::new(ProjectionReader::file(db.clone())),
            Arc::new(rosetta_search::Fts5SidecarSearch::new(db)),
        )
    }

    #[test]
    fn a_handle_over_the_same_folder_shares_the_image_cache_and_closes_it() {
        let first = handle("/stores/alpha/store.db");
        let next = handle("/stores/alpha/store.db").sharing_renditions_of(&first);
        assert!(Arc::ptr_eq(&next.images, &first.images));
        // Closed through the handle that serves now, the cache the first
        // handle made takes no more work.
        assert!(next.close_renditions(Duration::from_millis(10)));
        assert!(first.images.enter_for_test().is_none());

        // Over another folder, a handle keeps its own cache.
        let moved = handle("/elsewhere/alpha/store.db").sharing_renditions_of(&first);
        assert!(!Arc::ptr_eq(&moved.images, &first.images));
        assert!(moved.images.enter_for_test().is_some());
    }
}
