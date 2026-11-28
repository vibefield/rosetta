//! Stores on the wire: the answers of the store routes and the store rows of
//! `/api/status`.
//!
//! A store is a named set of sources (an agent kind, an optional root, filters
//! by project and by session) with its own folder: ledger, projection,
//! search, media and lock. One daemon serves every store, and its list routes
//! merge them. Store names mean nothing to rosetta. A format 1 enrollment reads
//! as one store, `_home`.
//!
//! Routes (bearer only; a session grant is refused):
//! `GET /api/stores` answers [`StoresResponse`],
//! `GET /api/stores/{name}/sessions` a [`StoreSessionsResponse`],
//! `POST /api/enrollment/reload` a [`ReloadResponse`] and
//! `POST /api/stores/{name}/delete` a [`DeleteStoreResponse`].
//!
//! Every state below is a closed set on the writer's side. A reader keeps the
//! rest of a row when a state is one it does not know.

use serde::{Deserialize, Serialize};

use crate::{IngestPhase, Ms, SearchState};

macro_rules! wire_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        #[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
        pub enum $name { $($variant),+ }
    };
}

wire_enum!(
    /// Where a store is in its life. `retired`: the record no longer names it
    /// and does not ask to delete it; its engine is stopped and its folder is
    /// served read-only. `deleting`: the record names it in `delete` and its
    /// folder is not gone yet.
    StoreState {
        Starting,
        Building,
        Splitting,
        Rebuilding,
        Live,
        Retired,
        Deleting,
        Failed,
    }
);

wire_enum!(
    /// A source whose root does not exist reads `missing`; it is a warning,
    /// never a refusal.
    StoreSourceState { Active, Missing }
);

wire_enum!(
    /// The remnant of a format 1 index after the split: still `serving` while
    /// the split runs, then `kept` until it is deleted by name (`_legacy`).
    LegacyState { Serving, Kept }
);

wire_enum!(
    /// The one-way split of a format 1 index into stores.
    SplitState { Running, Done }
);

wire_enum!(
    /// What a reload did to one store. Only `deleted` carries the deleted
    /// store's figures.
    StoreChange {
        Added,
        Updated,
        Unchanged,
        Retired,
        Deleted,
    }
);

wire_enum!(
    /// A session newly named by a source's `include.sessions`: `listed` (in the
    /// lists now), `pending` (accepted, not listed within the wait, or its store
    /// is still splitting) or `absent` (no file or row of that name under the
    /// root).
    SelectionState { Listed, Pending, Absent }
);

/// `GET /api/stores`: every store folder the daemon holds, named by the
/// record or not, in record order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct StoresResponse {
    /// The enrollment format the daemon runs: 1 or 2.
    pub format: u32,
    pub stores: Vec<StoreRow>,
    /// The split's remnant, or `None` when there is none.
    pub legacy: Option<LegacyStore>,
    /// The split, or `None` when none ran or it finished long ago.
    pub split: Option<StoreSplit>,
}

/// One store of [`StoresResponse`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct StoreRow {
    pub name: String,
    pub state: StoreState,
    /// The record names it in `stores`.
    pub named: bool,
    pub sources: Vec<StoreSource>,
    /// Top-level sessions the store owns.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub sessions: u64,
    /// The store folder's size on disk; `None` until measured.
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub bytes: Option<u64>,
    /// When `bytes` was measured.
    pub measured_at: Option<Ms>,
    pub canonical_ready: bool,
    pub search: SearchState,
    /// Why a `failed` store failed; `None` otherwise.
    pub error: Option<String>,
}

/// One source of a store, as the record spelled it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct StoreSource {
    pub kind: String,
    /// `None` for the kind's own root.
    pub root: Option<String>,
    pub runtime_id: String,
    pub label: Option<String>,
    pub state: StoreSourceState,
}

/// The remnant of a format 1 index (`_legacy`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct LegacyStore {
    pub state: LegacyState,
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub bytes: Option<u64>,
}

/// The split's progress.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct StoreSplit {
    pub state: SplitState,
    pub stores_done: u32,
    pub stores_total: u32,
    /// Sessions no store selects: they stay only in the remnant.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub unassigned_sessions: u64,
}

/// `GET /api/stores/{name}/sessions?limit=&cursor=`: the top-level sessions
/// one store owns, ordered by `session_id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct StoreSessionsResponse {
    pub name: String,
    pub sessions: Vec<StoreSession>,
    /// Opaque continuation, or `None` after the last page.
    pub next: Option<String>,
}

/// One top-level session a store owns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct StoreSession {
    pub kind: String,
    /// `None` for the kind's own root.
    pub root: Option<String>,
    pub runtime_id: String,
    /// The agent's own id for the session.
    pub native_session_id: String,
    pub session_id: String,
    pub cwd: Option<String>,
    /// The session tree's first and last activity; `None` when the store
    /// cannot say.
    pub first_at: Option<Ms>,
    pub last_at: Option<Ms>,
    /// The size of the agent files read for the session's tree, when the
    /// store can say it without a scan.
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub bytes: Option<u64>,
}

/// `POST /api/enrollment/reload?wait_ms=`: what re-reading the enrollment
/// record changed while running.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ReloadResponse {
    pub format: u32,
    pub stores: Vec<ReloadedStore>,
    /// Every session newly named by an `include.sessions`.
    pub selected: Vec<SelectedSession>,
    /// Sessions purged from a store because another store now holds them.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub removed_sessions: u64,
    /// As [`StoresResponse::split`], while a split runs.
    pub split: Option<StoreSplit>,
}

/// One store's change in a [`ReloadResponse`]. A `deleted` store carries its
/// figures as the delete door answers them; no other change carries them. A
/// figure the door answers `null` (`bytes` of a store never measured) is left
/// out here instead: a reader takes absent and `null` as one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ReloadedStore {
    pub name: String,
    pub change: StoreChange,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional, type = "number"))]
    pub sessions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional, type = "number"))]
    pub bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub removed: Option<bool>,
}

/// A session a reload newly selects by name, with rosetta's id for it in
/// every state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SelectedSession {
    pub store: String,
    pub kind: String,
    /// `None` for the kind's own root.
    pub root: Option<String>,
    pub native_session_id: String,
    pub session_id: String,
    pub state: SelectionState,
}

/// `POST /api/stores/{name}/delete`, and a reload's `deleted` change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct DeleteStoreResponse {
    /// The store's name.
    pub deleted: String,
    /// Top-level sessions it owned.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub sessions: u64,
    /// Its folder's size; `None` when it was never measured.
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub bytes: Option<u64>,
    /// `false` when the folder, already out of every list, was still being
    /// removed when the answer left; removal continues in the background and
    /// at the next start.
    pub removed: bool,
}

/// One store on `/api/status` (`daemon.stores`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct StoreStatus {
    pub name: String,
    pub state: StoreState,
    pub phase: IngestPhase,
    pub canonical_ready: bool,
    /// As [`crate::IngestProgress::metadata_ready_at`], for this store.
    pub metadata_ready_at: Option<Ms>,
}
