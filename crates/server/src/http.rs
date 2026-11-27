//! The REST surface: axum over `store::queries` for canonical row reads, the
//! search backend boundary for ranked retrieval, and the hub's resident
//! mirror for list/browse (which therefore never touch the DB).
//! Every SQLite read opens its own connection inside `spawn_blocking`. A
//! fresh daemon attaches to the named canonical RAM projection; after its
//! atomic publication the same router opens the durable file read-only.
//!
//! Pagination follows the exact-watermark rule: the timeline cursor binds
//! `queries::session_watermark` at first page and answers HTTP 410
//! (`cursor_expired`) on any mismatch — never a silent rebase.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use rusqlite::{Connection, OpenFlags};
use serde_json::json;

use rosetta_core::rows::StreamState;
use rosetta_protocol::{
    ApiError, BoostRequest, BoostResponse, CollaborationTimeline, CommandResponse,
    ContributionResponse, DayUsageResponse, DiscoveriesResponse, EnableRequest, EnableResponse,
    ErrorCode, HeatmapResponse, PROTOCOL_VERSION, PricingResponse, PricingSource, ProjectsResponse,
    RuntimesResponse, SearchRequest, SearchResponse, SessionResponse, SessionsResponse,
    StatusResponse, TimelineCursor, TimelineEntryResponse, TimelinePage, UnpricedModel,
    UsageResponse,
};
use rosetta_search::{
    Fts5SidecarSearch, SearchBackend, SearchError, SearchQuery, SearchState, TextQuery,
};
use rosetta_store::{SharedCacheLocks, StoreError, schema};
use rosetta_store::{assets, queries, timeline_meta};

use crate::hub::Hub;

mod activity;
mod artifacts;
pub(crate) mod images;
mod ingestions;
pub mod members;
mod shared_reads;
pub(crate) mod stores;
mod turns;

pub use artifacts::ExportRoot;

const DEFAULT_LIST_LIMIT: i64 = 100;
const DEFAULT_SEARCH_LIMIT: i64 = 50;
const MAX_LIMIT: i64 = 1_000;
/// Reserved transport id for the client-only bucket of sessions whose source
/// format exposes no workspace. It is a query scope, never a canonical row.
const UNASSIGNED_PROJECT_ID: &str = "__rosetta_unassigned__";

#[derive(Clone)]
pub struct AppState {
    pub hub: Arc<Hub>,
    /// Stable projection location for content-addressed assets and the
    /// detached search sidecar.
    pub db: Arc<PathBuf>,
    images: Arc<images::ImageCache>,
    /// The media members whose content was checked against their names,
    /// remembered by file stamp, so a ranged read hashes nothing again.
    pub members: Arc<members::VerifiedMembers>,
    /// Canonical read target. A fresh daemon initially points this at its
    /// named in-memory cold projection, then atomically switches to `db`
    /// after the validated durable copy is installed.
    pub projection: Arc<ProjectionReader>,
    /// Search is deliberately independent from canonical row reads. The
    /// shipped backend points at `db`; a detached backend can report its own
    /// readiness and answer without changing this transport contract.
    pub search: Arc<dyn SearchBackend>,
    /// Daemon liveness, present only when a live ingest loop feeds it.
    pub health: Option<Arc<crate::health::DaemonHealth>>,
    /// The roll call's board and gate, present only on a consent-aware serve.
    pub consent: Option<Arc<crate::consent::ConsentGate>>,
    /// The boost queue, present only while a serve loop drains it.
    pub boost: Option<Arc<crate::consent::BoostLedger>>,
    /// Lossless command bodies stay out of the projection and are recovered
    /// through this synchronous engine boundary only on explicit disclosure.
    pub raw_commands: Option<Arc<dyn RawCommandReader>>,
    /// This start's supervisor-enrolled runtimes: labels and provenance the
    /// mirror does not hold, applied to runtime rows on the way out.
    pub enrolled: Arc<crate::enrolled::EnrolledRuntimes>,
    /// Who may call (docs/AUTH.md): open by default, as the daemon always
    /// was; a bearer, grants and extra origins when the serve loop sets them.
    pub auth: Arc<crate::auth::AuthPolicy>,
    /// Where the artifact export door may place a capture (`--export-root`,
    /// RO-32). Absent, the door answers `not_ready`.
    pub export_root: Option<Arc<ExportRoot>>,
    /// Every store this daemon serves, in record order. A daemon whose
    /// record names no store serves one, `_home`, over the fields above.
    pub stores: Arc<crate::stores::StoreSet>,
    /// The daemon's answers to the store routes; `None` where nothing runs
    /// stores (a one-store daemon, a static reader).
    pub control: Option<Arc<dyn crate::stores::StoreControl>>,
    /// The state serves one store, `_home`, made of its own fields: a builder
    /// that replaces one of them makes the store again, so the routes that
    /// resolve a store read what the builder set.
    home: bool,
}

pub trait RawCommandReader: Send + Sync {
    fn read_command(&self, source: &queries::CommandSource) -> Result<Option<String>, String>;
}

impl AppState {
    /// Build the shipped detached-FTS5 service state. The persistent daemon
    /// also starts its worker; a static reader honestly reports building when
    /// no complete sidecar generation exists.
    pub fn new(hub: Arc<Hub>, db: PathBuf) -> Self {
        let search = Arc::new(Fts5SidecarSearch::new(db.clone()));
        Self {
            hub,
            projection: Arc::new(ProjectionReader::file(db.clone())),
            images: Arc::new(images::ImageCache::new(&db)),
            members: Arc::default(),
            db: Arc::new(db),
            search,
            health: None,
            consent: None,
            boost: None,
            raw_commands: None,
            enrolled: Arc::default(),
            auth: Arc::default(),
            export_root: None,
            stores: Arc::default(),
            control: None,
            home: true,
        }
        .with_home_store()
    }

    /// Inject a backend while retaining the same canonical projection. Used
    /// by sidecars and by readiness/coherence contract tests.
    pub fn with_search(hub: Arc<Hub>, db: PathBuf, search: Arc<dyn SearchBackend>) -> Self {
        Self {
            hub,
            projection: Arc::new(ProjectionReader::file(db.clone())),
            images: Arc::new(images::ImageCache::new(&db)),
            members: Arc::default(),
            db: Arc::new(db),
            search,
            health: None,
            consent: None,
            boost: None,
            raw_commands: None,
            enrolled: Arc::default(),
            auth: Arc::default(),
            export_root: None,
            stores: Arc::default(),
            control: None,
            home: true,
        }
        .with_home_store()
    }

    /// The state of a daemon that serves several stores: `stores` in record
    /// order, the daemon's `control` of them, its home `db` path and the
    /// search merged over every store. Until every route resolves a store of
    /// its own, the single-store fields (`projection`, `raw_commands`,
    /// `health`, `boost`, the renditions) are the first store's in record
    /// order, and a file reader over `db` when the set is empty.
    pub fn with_stores(
        hub: Arc<Hub>,
        stores: Arc<crate::stores::StoreSet>,
        control: Option<Arc<dyn crate::stores::StoreControl>>,
        db: PathBuf,
        search: Arc<dyn SearchBackend>,
    ) -> Self {
        let first = stores.all().into_iter().next();
        let (projection, images) = match &first {
            Some(store) => (store.projection.clone(), store.images.clone()),
            None => (
                Arc::new(ProjectionReader::file(db.clone())),
                Arc::new(images::ImageCache::new(&db)),
            ),
        };
        Self {
            hub,
            projection,
            images,
            members: Arc::default(),
            db: Arc::new(db),
            search,
            health: first.as_ref().and_then(|store| store.health.clone()),
            consent: None,
            boost: first.as_ref().and_then(|store| store.boost.clone()),
            raw_commands: first.as_ref().and_then(|store| store.raw_commands.clone()),
            enrolled: Arc::default(),
            auth: Arc::default(),
            export_root: None,
            stores,
            control,
            home: false,
        }
    }

    /// The one store, `_home`, of a single-store state: its own `db`,
    /// projection, search and renditions, shared as they are now. A later
    /// builder that replaces one of them (`with_projection`) leaves the
    /// store's copy as it was.
    fn with_home_store(mut self) -> Self {
        let mut home = crate::stores::StoreHandle::sharing(
            crate::stores::HOME_STORE,
            self.db.clone(),
            self.projection.clone(),
            self.search.clone(),
            self.images.clone(),
        );
        home.raw_commands = self.raw_commands.clone();
        home.health = self.health.clone();
        home.boost = self.boost.clone();
        self.stores = Arc::new(crate::stores::StoreSet::new(vec![Arc::new(home)]));
        self
    }

    /// A one-store state's `_home`, made again from the fields a builder just
    /// set. A state of several stores is left as it is.
    fn refresh_home(self) -> Self {
        if self.home {
            self.with_home_store()
        } else {
            self
        }
    }

    /// This state as one store answers it: that store's projection, search,
    /// renditions, command reader and boost in place of the state's own.
    pub(crate) fn scoped(&self, store: &crate::stores::StoreHandle) -> Self {
        let mut state = self.clone();
        state.db = store.db.clone();
        state.projection = store.projection.clone();
        state.search = store.search.clone();
        state.images = store.images.clone();
        state.raw_commands = store.raw_commands.clone();
        state.boost = store.boost.clone();
        state
    }

    /// Attach this start's enrolled-runtime presentation (the serve loop
    /// builds it from its enrollment file).
    pub fn with_enrolled(mut self, enrolled: Arc<crate::enrolled::EnrolledRuntimes>) -> Self {
        self.enrolled = enrolled;
        self
    }

    /// Attach the access policy (the serve loop builds it from its flags).
    pub fn with_auth(mut self, auth: Arc<crate::auth::AuthPolicy>) -> Self {
        self.auth = auth;
        self
    }

    /// Open the artifact export door under `root` (the serve loop builds it
    /// from `--export-root` and has already admitted it).
    pub fn with_export_root(mut self, root: ExportRoot) -> Self {
        self.export_root = Some(Arc::new(root));
        self
    }

    /// Attach the daemon's health surface (the serve loop updates it).
    pub fn with_daemon_health(mut self, health: Arc<crate::health::DaemonHealth>) -> Self {
        self.health = Some(health);
        self.refresh_home()
    }

    /// Attach the consent gate (the serve loop arms and awaits it).
    pub fn with_consent(mut self, consent: Arc<crate::consent::ConsentGate>) -> Self {
        self.consent = Some(consent);
        self
    }

    /// Attach the boost ledger (the serve loop drains it between files).
    pub fn with_boost(mut self, boost: Arc<crate::consent::BoostLedger>) -> Self {
        self.boost = Some(boost);
        self.refresh_home()
    }

    /// Attach the daemon's append-only-ledger reader. Static projection
    /// servers omit it and answer honestly that source expansion is absent.
    pub fn with_raw_commands(mut self, reader: Arc<dyn RawCommandReader>) -> Self {
        self.raw_commands = Some(reader);
        self.refresh_home()
    }

    /// Override the canonical read target without changing where durable
    /// assets and detached search live. Used only by fresh cold serve.
    pub fn with_projection(mut self, projection: Arc<ProjectionReader>) -> Self {
        self.projection = projection;
        self.refresh_home()
    }
}

#[derive(Clone)]
enum ProjectionTarget {
    File(Arc<PathBuf>),
    SharedMemory(Arc<SharedMemoryTarget>),
}

/// Keeps a named in-memory SQLite database alive for every reader that
/// captured the old generation while publication switches future reads to
/// disk. The keeper is never queried; its lifetime closes the handoff race.
struct SharedMemoryTarget {
    uri: Arc<str>,
    /// The generation's lock evidence, shared with its writer.
    locks: Arc<SharedCacheLocks>,
    _keeper: Mutex<Connection>,
}

/// Atomic canonical read router. It changes location, never schema: both
/// targets expose the same canonical tables and queries.
pub struct ProjectionReader {
    target: RwLock<ProjectionTarget>,
    /// The RAM generation's lock evidence, kept past publication so the
    /// daemon can report the whole build's reader waits.
    locks: Option<Arc<SharedCacheLocks>>,
}

impl ProjectionReader {
    pub fn file(path: PathBuf) -> Self {
        Self {
            target: RwLock::new(ProjectionTarget::File(Arc::new(path))),
            locks: None,
        }
    }

    /// Attach to a named SQLite memory URI already owned by the cold writer.
    /// A keeper connection makes the target safe to clone across an atomic
    /// switch even if the writer is dropped immediately afterwards.
    pub fn shared_memory(uri: &str) -> Result<Self, String> {
        let keeper = open_shared_memory(uri)
            .map_err(|error| format!("attaching canonical RAM reader: {error}"))?;
        let locks = SharedCacheLocks::for_uri(uri);
        Ok(Self {
            target: RwLock::new(ProjectionTarget::SharedMemory(Arc::new(
                SharedMemoryTarget {
                    uri: Arc::from(uri),
                    locks: locks.clone(),
                    _keeper: Mutex::new(keeper),
                },
            ))),
            locks: Some(locks),
        })
    }

    /// The RAM generation's lock evidence (its writer's session-lock waits,
    /// its readers' prologue waits); `None` for a reader that never served
    /// one.
    pub fn shared_cache_locks(&self) -> Option<Arc<SharedCacheLocks>> {
        self.locks.clone()
    }

    /// Future requests open the installed durable projection. Requests that
    /// already captured the RAM target retain its keeper and finish against
    /// the old, identical generation.
    pub fn publish_file(&self, path: PathBuf) {
        *self.target.write().expect("projection reader poisoned") =
            ProjectionTarget::File(Arc::new(path));
    }

    /// Whether requests read the durable projection on disk (a RAM cold
    /// build's generation is not published until its file is installed).
    pub fn is_published(&self) -> bool {
        matches!(
            &*self.target.read().expect("projection reader poisoned"),
            ProjectionTarget::File(_)
        )
    }

    /// A fresh connection to the current target, with the lock evidence
    /// when that target is the shared RAM generation (whose readers follow
    /// the lock discipline's prologue, `shared_reads`).
    fn open(&self) -> Result<(Connection, Option<Arc<SharedCacheLocks>>), Failure> {
        let target = self
            .target
            .read()
            .expect("projection reader poisoned")
            .clone();
        match target {
            ProjectionTarget::File(path) => Ok((open_read(&path)?, None)),
            ProjectionTarget::SharedMemory(memory) => open_shared_memory(&memory.uri)
                .map(|conn| (conn, Some(memory.locks.clone())))
                .map_err(|error| Failure::internal(format!("opening canonical RAM view: {error}"))),
        }
    }
}

fn open_shared_memory(uri: &str) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_URI;
    let conn = Connection::open_with_flags(uri, flags)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(conn)
}

pub fn router(state: AppState) -> Router {
    let auth = state.auth.clone();
    // The Origin rule where browsers skip CORS (docs/AUTH.md): WebSocket
    // upgrades, writes, and the route that reads a file from disk.
    let origin_guard =
        || axum::middleware::from_fn_with_state(auth.clone(), crate::auth::require_allowed_origin);
    Router::new()
        .route("/api/status", get(status))
        .route("/api/ingestions/{id}", get(ingestions::get))
        .route(
            "/api/ingestions/{id}/pause",
            axum::routing::post(ingestions::pause).route_layer(origin_guard()),
        )
        .route(
            "/api/ingestions/{id}/resume",
            axum::routing::post(ingestions::resume).route_layer(origin_guard()),
        )
        .route("/api/discoveries", get(discoveries))
        // The daemon's stores: bearer only (no grant lists them), and the two
        // writes under the origin guard like every write.
        .route("/api/stores", get(stores::list))
        .route("/api/stores/{name}/sessions", get(stores::sessions))
        .route(
            "/api/enrollment/reload",
            axum::routing::post(stores::reload).route_layer(origin_guard()),
        )
        .route(
            "/api/stores/{name}/delete",
            axum::routing::post(stores::delete).route_layer(origin_guard()),
        )
        // The two writes a reader's intent can make. Both carry the same
        // origin guard the WS upgrades do: a browser page from a foreign
        // origin is refused outright, preflight or not.
        .route(
            "/api/runtimes/enable",
            axum::routing::post(enable).route_layer(origin_guard()),
        )
        .route(
            "/api/ingest/boost",
            axum::routing::post(boost).route_layer(origin_guard()),
        )
        .route("/api/runtimes", get(runtimes))
        .route("/api/projects", get(projects))
        .route("/api/projects/{id}/heatmap", get(heatmap))
        .route("/api/projects/{id}/usage", get(usage))
        .route("/api/projects/{id}/usage/day", get(day_usage))
        .route("/api/projects/{id}/contribution", get(contribution))
        .route("/api/pricing", get(pricing))
        .route("/api/activity", get(activity::activity))
        .route("/api/sessions", get(sessions))
        .route("/api/sessions/{id}", get(session))
        .route(
            "/api/sessions/{id}/collaboration",
            get(collaboration_timeline),
        )
        .route("/api/sessions/{id}/timeline", get(timeline))
        .route("/api/sessions/{id}/turns", get(turns::page))
        .route("/api/sessions/{id}/turns/outline", get(turns::outline))
        .route("/api/sessions/{id}/turns/{key}/rows", get(turns::rows))
        .route(
            "/api/sessions/{id}/timeline/{timeline_id}",
            get(timeline_entry),
        )
        .route(
            "/api/sessions/{id}/timeline/{timeline_id}/command",
            get(command),
        )
        .route(
            "/api/sessions/{id}/timeline/{timeline_id}/work",
            get(report_work),
        )
        .route(
            "/api/sessions/{id}/timeline/{timeline_id}/read/{target_index}",
            get(read_file_target).route_layer(origin_guard()),
        )
        .route(
            "/api/sessions/{id}/plans/revisions/{revision}",
            get(read_plan_revision),
        )
        .route(
            "/api/sessions/{id}/timeline/{timeline_id}/plan",
            get(read_timeline_plan),
        )
        .route("/api/assets/{name}", get(asset))
        .route("/api/search", get(search))
        .route("/api/artifacts", get(artifacts::list))
        .route(
            "/api/sessions/{id}/artifacts/{publication_id}/content",
            get(artifacts::content),
        )
        // The one write that reaches the disk (RO-32): it places one capture
        // by its digest below --export-root. Bearer only, since no grant
        // opens a POST, and under the origin guard like every write.
        .route(
            "/api/sessions/{id}/artifacts/{publication_id}/export",
            axum::routing::post(artifacts::export).route_layer(origin_guard()),
        )
        .route("/ws/meta", get(crate::ws::meta).route_layer(origin_guard()))
        .route(
            "/ws/sessions/{id}",
            get(crate::ws::session).route_layer(origin_guard()),
        )
        .route(
            "/ws/collaboration/{id}",
            get(crate::ws::collaboration).route_layer(origin_guard()),
        )
        // The credential check covers every route above. It runs after
        // routing (a grant's reach is decided by the matched template) and
        // inside CORS, which answers preflights without it.
        .layer(axum::middleware::from_fn_with_state(
            auth.clone(),
            crate::auth::authenticate,
        ))
        .layer(axum::middleware::from_fn(
            |request: axum::extract::Request, next: axum::middleware::Next| async move {
                let mut response = next.run(request).await;
                response.headers_mut().insert(
                    "x-rosetta-protocol-version",
                    HeaderValue::from_str(&PROTOCOL_VERSION.to_string())
                        .expect("numeric protocol version"),
                );
                response
            },
        ))
        .layer(cors_layer(&auth))
        .with_state(state)
}

/// Local-app CORS. The daemon serves personal transcript data on localhost,
/// so a permissive `Any` origin would hand every website in the user's
/// browser a read API — only the Origin rule's origins (a dev server, the
/// packaged Tauri/Electron shell, `--allow-origin`) may cross origins.
/// Non-browser clients send no Origin and are unaffected.
///
/// Both branches expose the protocol header and a member's ranged answer
/// (`Content-Range`, `Accept-Ranges`, `ETag`) to a page's fetch. With a
/// bearer configured, a preflight must admit `Authorization`, which the `*`
/// wildcard never covers, so requested headers are mirrored, and the
/// refusal's reason and challenge headers are exposed too.
fn cors_layer(auth: &Arc<crate::auth::AuthPolicy>) -> tower_http::cors::CorsLayer {
    use axum::http::HeaderName;
    use tower_http::cors::{AllowHeaders, AllowOrigin, CorsLayer};
    let policy = auth.clone();
    let layer = CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(move |origin, _| {
            policy.origin_allowed(origin)
        }))
        .allow_methods([axum::http::Method::GET, axum::http::Method::POST]);
    if auth.bearer_required() {
        layer
            .allow_headers(AllowHeaders::mirror_request())
            .expose_headers([
                HeaderName::from_static("x-rosetta-protocol-version"),
                HeaderName::from_static(crate::auth::REASON_HEADER),
                header::WWW_AUTHENTICATE,
                // A member's ranged answer, readable by a page's fetch.
                header::CONTENT_RANGE,
                header::ACCEPT_RANGES,
                header::ETAG,
            ])
    } else {
        layer.allow_headers(tower_http::cors::Any).expose_headers([
            HeaderName::from_static("x-rosetta-protocol-version"),
            // A member's ranged answer, readable by a page's fetch.
            header::CONTENT_RANGE,
            header::ACCEPT_RANGES,
            header::ETAG,
        ])
    }
}

/// A typed failure that renders as `{code, message}` with the right status.
pub(crate) struct Failure(StatusCode, ApiError);

impl Failure {
    pub(crate) fn internal(message: impl Into<String>) -> Self {
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            ApiError {
                details: None,
                code: ErrorCode::Internal,
                message: message.into(),
            },
        )
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self(
            StatusCode::NOT_FOUND,
            ApiError {
                details: None,
                code: ErrorCode::NotFound,
                message: message.into(),
            },
        )
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self(
            StatusCode::BAD_REQUEST,
            ApiError {
                details: None,
                code: ErrorCode::BadRequest,
                message: message.into(),
            },
        )
    }

    pub(crate) fn not_ready(message: impl Into<String>) -> Self {
        Self(
            StatusCode::SERVICE_UNAVAILABLE,
            ApiError {
                details: None,
                code: ErrorCode::NotReady,
                message: message.into(),
            },
        )
    }

    /// The error a client sees, without its HTTP status (a socket frame).
    pub(crate) fn into_error(self) -> ApiError {
        self.1
    }

    fn cursor_expired() -> Self {
        Self(
            StatusCode::GONE,
            ApiError {
                details: None,
                code: ErrorCode::CursorExpired,
                message: "the timeline was rewritten; refetch from the head".into(),
            },
        )
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

pub(crate) fn open_read(db: &Path) -> Result<Connection, Failure> {
    Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| Failure::internal(format!("opening projection: {error}")))
}

/// Run one read against a fresh read-only connection on the blocking pool.
pub(crate) async fn with_read<T, F>(
    projection: Arc<ProjectionReader>,
    read: F,
) -> Result<T, Failure>
where
    T: Send + 'static,
    F: FnOnce(&Connection) -> Result<T, Failure> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        // Watermarks and their rows must come from the same SQLite snapshot.
        shared_reads::run(&projection, read)
    })
    .await
    .map_err(|error| Failure::internal(format!("read task failed: {error}")))?
}

fn store_err(error: StoreError) -> Failure {
    Failure::internal(format!("{error}"))
}

/// Global aggregates are deliberately outside the progressive RAM surface.
/// A project/session/timeline read is bounded and useful while cold ingest
/// advances; a heatmap or contribution fold scans cross-session derived data
/// and can starve the sole shared-cache writer. Canonical publication is the
/// exact seam where these reads become both stable and safe.
fn require_canonical_aggregates(projection: &ProjectionReader) -> Result<(), Failure> {
    if projection.is_published() {
        Ok(())
    } else {
        Err(Failure::not_ready(
            "global aggregates are available after canonical publication",
        ))
    }
}

async fn asset(
    State(state): State<AppState>,
    UrlPath(name): UrlPath<String>,
    Query(query): Query<images::ImageQuery>,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
) -> Result<Response, Failure> {
    let media_type =
        asset_media_type(&name).ok_or_else(|| Failure::not_found("no such projection asset"))?;
    if query.image.is_some() {
        if !media_type.starts_with("image/") {
            return Err(Failure::bad_request("this asset is not an image"));
        }
        let variant = query.variant()?;
        let retry = query.retry.is_some_and(|v| v > 0);
        // A rendition is made by the store whose media folder holds the base,
        // in its own cache: it lives and dies with that store's folder.
        let images = match members::member_at(&state, &name) {
            Some((_, Some(store))) => store.images.clone(),
            _ => state.images.clone(),
        };
        let response = images::asset_rendition(images, name, variant, retry).await?;
        return Ok(images::conditional(response, &headers));
    }
    // The member itself, whole or by one byte range (`http/members.rs`).
    members::serve(&state, &name, media_type, &method, &headers).await
}

/// The file viewer's largest admitted payload. The UI performs its more
/// specific text/image/binary limit after this read; this ceiling keeps a
/// direct request from turning one historical path into an unbounded read.
const FILE_VIEW_MAX_BYTES: u64 = 32 * 1024 * 1024;

fn plan_response(document: timeline_meta::PlanDocument) -> Response {
    let content_type = if document.name.ends_with(".json") {
        "application/json; charset=utf-8"
    } else {
        "text/markdown; charset=utf-8"
    };
    let mut response = Response::new(Body::from(document.content));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

/// Whether a session's source rows are still behind the cold admission
/// barrier: while the canonical RAM projection is unpublished, a `Pending`
/// session's streamed rows may already sit in SQLite, but nothing below its
/// metadata is public until the readiness commit that admits it (its tree's,
/// or its runtime's at close) flips it. One column, never the family rollup.
pub(crate) fn behind_admission(
    conn: &Connection,
    session_id: &str,
    hide_pending: bool,
) -> Result<bool, Failure> {
    if !hide_pending {
        return Ok(false);
    }
    Ok(queries::session_stream_state(conn, session_id)
        .map_err(store_err)?
        .is_some_and(|state| state == StreamState::Pending))
}

async fn read_plan_revision(
    State(state): State<AppState>,
    UrlPath((session_id, revision)): UrlPath<(String, i64)>,
) -> Result<Response, Failure> {
    let state = stores::for_session(&state, &session_id).await;
    let hide_pending = !state.projection.is_published();
    let document = with_read(state.projection.clone(), move |conn| {
        if behind_admission(conn, &session_id, hide_pending)? {
            return Err(Failure::not_found("that plan revision is not available"));
        }
        timeline_meta::revision_plan_document(conn, &session_id, revision)
            .map_err(store_err)?
            .ok_or_else(|| Failure::not_found("that plan revision is not available"))
    })
    .await?;
    Ok(plan_response(document))
}

async fn read_timeline_plan(
    State(state): State<AppState>,
    UrlPath((session_id, timeline_id)): UrlPath<(String, String)>,
) -> Result<Response, Failure> {
    let state = stores::for_session(&state, &session_id).await;
    let hide_pending = !state.projection.is_published();
    let document = with_read(state.projection.clone(), move |conn| {
        if behind_admission(conn, &session_id, hide_pending)? {
            return Err(Failure::not_found("that recorded plan is not available"));
        }
        timeline_meta::timeline_plan_document(conn, &session_id, &timeline_id)
            .map_err(store_err)?
            .ok_or_else(|| Failure::not_found("that recorded plan is not available"))
    })
    .await?;
    Ok(plan_response(document))
}

async fn read_file_target(
    State(state): State<AppState>,
    UrlPath((session_id, timeline_id, target_index)): UrlPath<(String, String, usize)>,
    Query(query): Query<images::ImageQuery>,
    headers: axum::http::HeaderMap,
) -> Result<Response, Failure> {
    let state = stores::for_session(&state, &session_id).await;
    // The path is looked up from the canonical row. There is intentionally no
    // path query parameter: the browser can ask for target 0, but it cannot
    // substitute a different file for the one the transcript recorded.
    let hide_pending = !state.projection.is_published();
    let target = with_read(state.projection.clone(), move |conn| {
        if behind_admission(conn, &session_id, hide_pending)? {
            return Err(Failure::not_found("no file at that recorded target"));
        }
        queries::file_read_target(conn, &session_id, &timeline_id, target_index)
            .map_err(store_err)?
            .ok_or_else(|| Failure::not_found("no file at that recorded target"))
    })
    .await?;

    let path = {
        let recorded = PathBuf::from(&target.path);
        if recorded.is_absolute() {
            recorded
        } else {
            let cwd = target
                .cwd
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .ok_or_else(|| {
                    Failure::not_found("that relative read has no recorded working directory")
                })?;
            cwd.join(recorded)
        }
    };

    if query.image.is_some() {
        let variant = query.variant()?;
        let cache = state.images.clone();
        let permit = cache
            .workers
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Failure::internal("image worker closed"))?;
        let response = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            cache.file(&path, variant, query.retry.is_some_and(|v| v > 0))
        })
        .await
        .map_err(|_| Failure::internal("image worker failed"))??;
        return Ok(images::conditional(response, &headers));
    }

    let bytes = tokio::task::spawn_blocking(move || {
        use std::io::Read;

        let file = std::fs::File::open(&path)
            .map_err(|_| Failure::not_found("the recorded file is no longer available"))?;
        let metadata = file
            .metadata()
            .map_err(|_| Failure::not_found("the recorded file is no longer available"))?;
        if !metadata.is_file() {
            return Err(Failure::not_found("the recorded target is not a file"));
        }
        if metadata.len() > FILE_VIEW_MAX_BYTES {
            return Err(Failure::bad_request(
                "the recorded file is too large to open here",
            ));
        }

        // Re-check the cap while reading: a file can grow after metadata was
        // sampled, and `std::fs::read` would discover that only after it had
        // allocated the new size.
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(FILE_VIEW_MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| Failure::internal(format!("reading recorded file: {error}")))?;
        if bytes.len() as u64 > FILE_VIEW_MAX_BYTES {
            return Err(Failure::bad_request(
                "the recorded file is too large to open here",
            ));
        }
        Ok(bytes)
    })
    .await
    .map_err(|error| Failure::internal(format!("recorded file read task failed: {error}")))??;

    let mut response = Response::new(Body::from(bytes));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    Ok(response)
}

fn asset_media_type(name: &str) -> Option<&'static str> {
    let (digest, extension) = name.split_once('.')?;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return None;
    }
    match extension {
        "png" => Some("image/png"),
        "jpg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        "ico" => Some("image/x-icon"),
        "mp4" => Some("video/mp4"),
        "mov" => Some("video/quicktime"),
        "pdf" => Some("application/pdf"),
        "json" => Some("application/vnd.rosetta.canonical-document+json"),
        "txt" => Some("text/plain; charset=utf-8"),
        _ => None,
    }
}

fn clamp_limit(limit: Option<i64>, default: i64) -> i64 {
    limit.unwrap_or(default).clamp(1, MAX_LIMIT)
}

async fn status(State(state): State<AppState>) -> Json<StatusResponse> {
    let search_state = stores::search_backend(&state).state();
    // Over several stores the library's revision is the hub's one value over
    // every store it serves (the sum of each store's revision + 1).
    let several = state.stores.all().len() > 1;
    let daemon = state
        .health
        .as_ref()
        .map(|health| health.snapshot(&state.hub, now_ms()));
    if !state.projection.is_published() {
        return Json(StatusResponse {
            protocol_version: PROTOCOL_VERSION,
            schema_version: schema::SCHEMA_VERSION,
            canonical_ready: false,
            search: SearchState::building(),
            daemon,
            artifacts_revision: None,
        });
    }
    let projection = with_read(state.projection.clone(), |conn| {
        let schema_version = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|error| Failure::internal(format!("{error}")))?;
        let (canonical_ready, artifacts_revision) = if schema_version == schema::SCHEMA_VERSION {
            let canonical_ready = queries::projection_state(conn)
                .map_err(store_err)?
                .canonical_ready;
            let revision = rosetta_store::html_artifacts::revision(conn).map_err(store_err)?;
            (canonical_ready, Some(revision))
        } else {
            (false, None)
        };
        Ok((schema_version, canonical_ready, artifacts_revision))
    })
    .await;
    let response = match projection {
        Ok((schema_version, canonical_ready, artifacts_revision)) => StatusResponse {
            protocol_version: PROTOCOL_VERSION,
            schema_version,
            canonical_ready: canonical_ready && state.projection.is_published(),
            search: if schema_version == schema::SCHEMA_VERSION {
                search_state
            } else {
                SearchState::failed()
            },
            daemon,
            artifacts_revision: if several {
                state.hub.library_revision()
            } else {
                artifacts_revision
            },
        },
        // No readable projection — a fresh install still cold-loading its
        // private file. Status is the app's connectivity truth and answers
        // anyway; the daemon block carries the backfill meters.
        Err(_) => StatusResponse {
            protocol_version: PROTOCOL_VERSION,
            schema_version: 0,
            canonical_ready: false,
            search: SearchState::failed(),
            daemon,
            artifacts_revision: None,
        },
    };
    Json(response)
}

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// The roll call's census. Empty until discovery has run (or on a serve
/// without a consent gate, e.g. static serving).
async fn discoveries(State(state): State<AppState>) -> Json<DiscoveriesResponse> {
    Json(DiscoveriesResponse {
        discoveries: state
            .consent
            .as_ref()
            .map(|gate| gate.rows())
            .unwrap_or_default(),
    })
}

async fn enable(
    State(state): State<AppState>,
    Json(request): Json<EnableRequest>,
) -> Result<Json<EnableResponse>, Failure> {
    let Some(gate) = state.consent.as_ref() else {
        return Err(Failure::bad_request("this daemon takes no enrollment"));
    };
    match gate.grant(&request.kinds) {
        Ok(enabled) => Ok(Json(EnableResponse { enabled })),
        Err(crate::consent::GrantError::NotOpen) => Err(Failure::bad_request(
            "enrollment is closed — this daemon already has its consented set; restart to change it",
        )),
        Err(crate::consent::GrantError::NotGrantable) => Err(Failure::bad_request(
            "only installed agent kinds from /api/discoveries can enroll",
        )),
    }
}

async fn boost(
    State(state): State<AppState>,
    Json(request): Json<BoostRequest>,
) -> Result<Json<BoostResponse>, Failure> {
    // A malformed request is a 400 in every serve mode, drained or not.
    if request.session_id.is_empty() {
        return Err(Failure::bad_request("boost needs a session_id"));
    }
    // The boost reorders the store that owns the session.
    let state = stores::for_session(&state, &request.session_id).await;
    let Some(ledger) = state.boost.as_ref() else {
        // No backfill loop to reorder — nothing to do, honestly said.
        return Ok(Json(BoostResponse { queued: false }));
    };
    // A closed ledger's drainer is done: nothing will reorder, honestly said.
    let queued = ledger.push(&request.session_id);
    Ok(Json(BoostResponse { queued }))
}

async fn runtimes(State(state): State<AppState>) -> Json<RuntimesResponse> {
    let mut runtimes = state.hub.runtimes();
    runtimes.sort_by(|a, b| a.id.cmp(&b.id));
    state.enrolled.decorate_all(&mut runtimes);
    Json(RuntimesResponse { runtimes })
}

async fn projects(State(state): State<AppState>) -> Json<ProjectsResponse> {
    let mut projects = state.hub.projects();
    projects.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    Json(ProjectsResponse { projects })
}

#[derive(serde::Deserialize)]
struct SessionListQuery {
    project: Option<String>,
    limit: Option<i64>,
    /// Comma-separated provider-native session ids. A consumer that knows a
    /// running agent only by the id its provider minted resolves the canonical
    /// row here without listing history (protocol 18).
    native_session_id: Option<String>,
}

/// Comma-separated selector values, trimmed, deduplicated, with blank entries
/// refused rather than silently matching nothing.
fn selector_list(raw: &str, name: &str) -> Result<Vec<String>, Failure> {
    let mut values: Vec<String> = Vec::new();
    for part in raw.split(',') {
        let value = part.trim();
        if value.is_empty() {
            return Err(Failure::bad_request(format!(
                "{name} must be a comma-separated list of non-blank values"
            )));
        }
        if !values.iter().any(|known| known == value) {
            values.push(value.to_owned());
        }
    }
    Ok(values)
}

async fn sessions(
    State(state): State<AppState>,
    Query(query): Query<SessionListQuery>,
) -> Result<Json<SessionsResponse>, Failure> {
    let limit = clamp_limit(query.limit, DEFAULT_LIST_LIMIT) as usize;
    let mut sessions = state.hub.sessions();
    if let Some(raw) = query.native_session_id.as_deref() {
        // A native-id lookup answers children as well: the caller resolves the
        // navigable root through `root_session_id`, and a provider may have
        // minted the id the caller holds for a delegated child.
        let natives = selector_list(raw, "native_session_id")?;
        sessions.retain(|session| natives.contains(&session.native_session_id));
    } else {
        // Child sessions are transcript structure, not browseable top-level
        // history. Parent absence is the authoritative navigation fact; some
        // native formats reveal an immediate parent before the denormalized root
        // can be transitively refined. Children remain addressable by id.
        sessions.retain(|session| session.parent_session_id.is_none());
    }
    if let Some(project) = &query.project {
        sessions.retain(|session| session.project_id.as_deref() == Some(project));
    }
    sessions.sort_by(rosetta_core::SessionRow::compare_recent);
    sessions.truncate(limit);
    Ok(Json(SessionsResponse { sessions }))
}

/// `sessions=` names roots a reader can navigate to, while search documents
/// carry only their own session id. Each named session is therefore widened
/// to every session that rolls up to it before the backend sees the scope. An
/// id the mirror does not know is kept as given: it may be a session the hub
/// has not absorbed yet, and an honest empty answer beats a refusal.
fn expand_session_scope(state: &AppState, raw: Option<&str>) -> Result<Vec<String>, Failure> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let requested = selector_list(raw, "sessions")?;
    if requested.len() > rosetta_search::MAX_SEARCH_SESSIONS {
        return Err(Failure::bad_request(format!(
            "sessions exceeds {} ids",
            rosetta_search::MAX_SEARCH_SESSIONS
        )));
    }
    Ok(state.hub.session_scope(&requested))
}

async fn session(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<Json<SessionResponse>, Failure> {
    match state.hub.session(&id) {
        Some(session) => Ok(Json(SessionResponse { session })),
        None => Err(Failure::not_found(format!("no session {id}"))),
    }
}

#[derive(serde::Deserialize)]
struct TimelineQuery {
    limit: Option<i64>,
    cursor: Option<String>,
}

async fn timeline(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Query(query): Query<TimelineQuery>,
) -> Result<Json<TimelinePage>, Failure> {
    let state = stores::for_session(&state, &id).await;
    let limit = clamp_limit(query.limit, DEFAULT_LIST_LIMIT);
    let hide_pending = !state.projection.is_published();
    let page = with_read(state.projection.clone(), move |conn| {
        read_timeline_page(conn, &id, limit, query.cursor.as_deref(), hide_pending)
    })
    .await?;
    Ok(Json(page))
}

pub(crate) fn read_timeline_page(
    conn: &Connection,
    id: &str,
    limit: i64,
    cursor: Option<&str>,
    hide_pending: bool,
) -> Result<TimelinePage, Failure> {
    let Some(state) = queries::session_stream_state(conn, id).map_err(store_err)? else {
        return Err(Failure::not_found(format!("no session {id}")));
    };
    let watermark = queries::session_watermark(conn, id).map_err(store_err)?;
    // A fresh runtime's source batches and RAM reconciliation use
    // separate physical commits. Metadata remains immediately public,
    // but its payload is admitted only when the final readiness commit
    // changes Pending to Streaming/Indexed.
    if hide_pending && state == StreamState::Pending {
        return Ok(TimelinePage {
            entries: Vec::new(),
            cursor: None,
            watermark,
        });
    }
    let before = match cursor {
        None => None,
        Some(text) => {
            let cursor = TimelineCursor::decode(text).ok_or_else(Failure::cursor_expired)?;
            if cursor.session_id != id || cursor.watermark != watermark {
                return Err(Failure::cursor_expired());
            }
            Some(cursor.before)
        }
    };
    let entries =
        queries::timeline_page_visible(conn, id, before, limit, hide_pending).map_err(store_err)?;
    let cursor = if entries.len() as i64 == limit {
        entries.first().map(|oldest| {
            TimelineCursor {
                session_id: id.to_owned(),
                before: oldest.ordinal,
                watermark: watermark.clone(),
            }
            .encode()
        })
    } else {
        None
    };
    Ok(TimelinePage {
        entries,
        cursor,
        watermark,
    })
}

async fn collaboration_timeline(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<Json<CollaborationTimeline>, Failure> {
    let state = stores::for_session(&state, &id).await;
    let hide_pending = !state.projection.is_published();
    with_read(state.projection.clone(), move |conn| {
        let Some(state) = queries::session_stream_state(conn, &id).map_err(store_err)? else {
            return Err(Failure::not_found(format!("no session {id}")));
        };
        if hide_pending && state == StreamState::Pending {
            return Ok(Json(CollaborationTimeline {
                entries: Vec::new(),
                response_runtimes: Vec::new(),
            }));
        }
        let (entries, response_runtimes) =
            queries::collaboration_timeline(conn, &id).map_err(store_err)?;
        Ok(Json(CollaborationTimeline {
            entries,
            response_runtimes,
        }))
    })
    .await
}

async fn timeline_entry(
    State(state): State<AppState>,
    UrlPath((session_id, timeline_id)): UrlPath<(String, String)>,
) -> Result<Json<TimelineEntryResponse>, Failure> {
    let state = stores::for_session(&state, &session_id).await;
    let hide_pending = !state.projection.is_published();
    with_read(state.projection.clone(), move |conn| {
        let Some(state) = queries::session_stream_state(conn, &session_id).map_err(store_err)?
        else {
            return Err(Failure::not_found(format!("no session {session_id}")));
        };
        if hide_pending && state == StreamState::Pending {
            return Err(Failure::not_found("that timeline row is not available"));
        }
        let watermark = queries::session_watermark(conn, &session_id).map_err(store_err)?;
        queries::timeline_entry_visible(conn, &session_id, &timeline_id, hide_pending)
            .map_err(store_err)?
            .map(|entry| Json(TimelineEntryResponse { entry, watermark }))
            .ok_or_else(|| Failure::not_found("that timeline row is not available"))
    })
    .await
}

/// The report itself authorizes the exact source session and inclusive bounds.
/// Private worker content is loaded only when the work disclosure is opened.
async fn report_work(
    State(state): State<AppState>,
    UrlPath((session_id, timeline_id)): UrlPath<(String, String)>,
) -> Result<Json<Vec<rosetta_core::TimelineEntry>>, Failure> {
    let state = stores::for_session(&state, &session_id).await;
    let hide_pending = !state.projection.is_published();
    with_read(state.projection.clone(), move |conn| {
        queries::report_work(conn, &session_id, &timeline_id, hide_pending)
            .map_err(store_err)?
            .map(Json)
            .ok_or_else(|| Failure::not_found("that report has no available recorded work"))
    })
    .await
}

/// A full command is read back from the raw ledger, so it honours the same
/// per-session admission as the row that previews it: while a fresh build is
/// unpublished an admitted session's command reads the staged ledger (the
/// reader resolves that root), and a Pending one is not public yet.
async fn command(
    State(state): State<AppState>,
    UrlPath((session_id, timeline_id)): UrlPath<(String, String)>,
) -> Result<Json<CommandResponse>, Failure> {
    let state = stores::for_session(&state, &session_id).await;
    let hide_pending = !state.projection.is_published();
    let source = with_read(state.projection.clone(), {
        let session_id = session_id.clone();
        let timeline_id = timeline_id.clone();
        move |conn| {
            if behind_admission(conn, &session_id, hide_pending)? {
                return Err(Failure::not_ready("this conversation is still importing"));
            }
            queries::command_source(conn, &session_id, &timeline_id)
                .map_err(store_err)?
                .ok_or_else(|| Failure::not_found("no raw command source for this row"))
        }
    })
    .await?;
    let reader = state
        .raw_commands
        .clone()
        .ok_or_else(|| Failure::not_ready("this server has no raw-ledger command reader"))?;
    let command = tokio::task::spawn_blocking(move || reader.read_command(&source))
        .await
        .map_err(|error| Failure::internal(format!("raw command task failed: {error}")))?
        .map_err(Failure::internal)?;
    match command {
        Some(command) => Ok(Json(CommandResponse { command })),
        // The staged ledger's capture workers append behind the writer, so an
        // admitted row's record can still be in flight; publication drains
        // and fsyncs them all, after which absence is final.
        None if !state.projection.is_published() => Err(Failure::not_ready("still saving · retry")),
        None => Err(Failure::not_found("the raw command record is unavailable")),
    }
}

// @atlas step search-query.handler
async fn search(
    State(state): State<AppState>,
    Query(request): Query<SearchRequest>,
) -> Result<Json<SearchResponse>, Failure> {
    let limit = clamp_limit(request.limit, DEFAULT_SEARCH_LIMIT);
    let text =
        TextQuery::parse(&request.q).map_err(|error| Failure::bad_request(error.to_string()))?;
    let sessions = expand_session_scope(&state, request.sessions.as_deref())?;
    let query = SearchQuery {
        text,
        prefix: request.prefix.unwrap_or(false),
        limit,
        session: request.session,
        sessions,
        runtime: request.runtime,
        agent: request.agent,
        project: request.project,
        kind: request.kind,
        is_error: request.is_error,
        after_ts: request.after_ts,
        before_ts: request.before_ts,
    };
    query.validate().map_err(|error| match error {
        SearchError::InvalidQuery(message) => Failure::bad_request(message),
        SearchError::Backend(_) => unreachable!("validation cannot produce a backend error"),
    })?;
    if !stores::any_published(&state) {
        return Ok(Json(SearchResponse {
            state: SearchState::building(),
            hits: Vec::new(),
        }));
    }
    let backend = stores::search_backend(&state);
    let output = tokio::task::spawn_blocking(move || backend.search(query))
        .await
        .map_err(|error| Failure::internal(format!("search task failed: {error}")))?
        .map_err(|error| match error {
            SearchError::InvalidQuery(message) => {
                Failure::bad_request(format!("search failed: {message}"))
            }
            SearchError::Backend(message) => Failure::internal(format!("search failed: {message}")),
        })?;
    Ok(Json(SearchResponse {
        state: output.state,
        hits: output.hits,
    }))
}

#[derive(serde::Deserialize)]
struct HeatmapQuery {
    since_ms: Option<i64>,
    offset_minutes: Option<i32>,
}

async fn heatmap(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Query(query): Query<HeatmapQuery>,
) -> Result<Json<HeatmapResponse>, Failure> {
    require_canonical_aggregates(&state.projection)?;
    let response = with_read(state.projection.clone(), move |conn| {
        let project_id = (id != UNASSIGNED_PROJECT_ID).then_some(id.as_str());
        let days = queries::heatmap_days_in_timezone_for_scope(
            conn,
            project_id,
            query.since_ms.unwrap_or(0),
            query.offset_minutes.unwrap_or(0),
        )
        .map_err(store_err)?;
        Ok(HeatmapResponse { days })
    })
    .await?;
    Ok(Json(response))
}

/// The heatmap figure's decomposition: per-model days plus an hour-of-day
/// profile, both over the same `since_ms` window in the same offset — so
/// every number here sums back to a `/heatmap` figure exactly.
async fn usage(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Query(query): Query<HeatmapQuery>,
) -> Result<Json<UsageResponse>, Failure> {
    require_canonical_aggregates(&state.projection)?;
    let response = with_read(state.projection.clone(), move |conn| {
        let since_ms = query.since_ms.unwrap_or(0);
        let offset_minutes = query.offset_minutes.unwrap_or(0);
        let project_id = (id != UNASSIGNED_PROJECT_ID).then_some(id.as_str());
        let models =
            queries::model_days_in_timezone_for_scope(conn, project_id, since_ms, offset_minutes)
                .map_err(store_err)?;
        let hours =
            queries::hour_profile_in_timezone_for_scope(conn, project_id, since_ms, offset_minutes)
                .map_err(store_err)?;
        Ok(UsageResponse { models, hours })
    })
    .await?;
    Ok(Json(response))
}

#[derive(serde::Deserialize)]
struct DayUsageQuery {
    day: String,
    offset_minutes: Option<i32>,
}

async fn day_usage(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Query(query): Query<DayUsageQuery>,
) -> Result<Json<DayUsageResponse>, Failure> {
    require_canonical_aggregates(&state.projection)?;
    let response = with_read(state.projection.clone(), move |conn| {
        let offset = query.offset_minutes.unwrap_or(0);
        let normalized: Option<String> = conn
            .query_row("SELECT date(?1, '+0 days')", [&query.day], |row| row.get(0))
            .map_err(|error| store_err(error.into()))?;
        if query.day.len() != 10
            || normalized.as_deref() != Some(query.day.as_str())
            || !(-840..=840).contains(&offset)
        {
            return Err(Failure::bad_request(
                "Expected a YYYY-MM-DD date and an offset between -840 and 840 minutes",
            ));
        }
        let project_id = (id != UNASSIGNED_PROJECT_ID).then_some(id.as_str());
        let models = queries::model_hours_for_day_in_timezone_for_scope(
            conn, project_id, &query.day, offset,
        )
        .map_err(store_err)?;
        Ok(DayUsageResponse {
            day: query.day,
            models,
        })
    })
    .await?;
    Ok(Json(response))
}

/// The price catalog behind every cost figure, and the pricing version the
/// open projection's rollup was priced with. Its coverage report reads the
/// same `usage_bucket` rollup the other aggregates do, which an unpublished
/// RAM build has not folded yet, so it shares their gate.
async fn pricing(State(state): State<AppState>) -> Result<Json<PricingResponse>, Failure> {
    require_canonical_aggregates(&state.projection)?;
    let (projection_version, unpriced) = with_read(state.projection.clone(), |conn| {
        let version = rosetta_store::pricing::stored_version(conn).map_err(store_err)?;
        // The coverage report: a model the catalog cannot price shows up here
        // the day it is first used.
        let unpriced = queries::unpriced_models(conn)
            .map_err(store_err)?
            .into_iter()
            .map(
                |(model, tokens, first_hour_ms, last_hour_ms)| UnpricedModel {
                    reason: if rosetta_pricing::resolve(&model).is_none() {
                        "unknown_model".to_owned()
                    } else {
                        "unpriced".to_owned()
                    },
                    model,
                    tokens,
                    first_hour_ms,
                    last_hour_ms,
                },
            )
            .collect();
        Ok((version, unpriced))
    })
    .await?;
    Ok(Json(PricingResponse {
        basis: "list_price_equivalent".to_owned(),
        catalog_version: rosetta_pricing::pricing_version().to_owned(),
        projection_version,
        models: u32::try_from(rosetta_pricing::models().len()).unwrap_or(u32::MAX),
        unpriced,
        sources: rosetta_pricing::sources()
            .iter()
            .map(|source| PricingSource {
                name: source.name.to_owned(),
                url: source.url.to_owned(),
                revision: source.revision.to_owned(),
                sha256: source.sha256.to_owned(),
                license: source.license.to_owned(),
            })
            .collect(),
    }))
}

async fn contribution(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<Json<ContributionResponse>, Failure> {
    require_canonical_aggregates(&state.projection)?;
    let response = with_read(state.projection.clone(), move |conn| {
        let project_id = (id != UNASSIGNED_PROJECT_ID).then_some(id.as_str());
        let rows = queries::contribution_for_scope(conn, project_id).map_err(store_err)?;
        Ok(ContributionResponse { rows })
    })
    .await?;
    Ok(Json(response))
}

#[cfg(test)]
mod tests {
    use super::asset_media_type;

    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn recorded_video_members_are_served_under_their_container_type() {
        assert_eq!(
            asset_media_type(&format!("{DIGEST}.mp4")),
            Some("video/mp4")
        );
        assert_eq!(
            asset_media_type(&format!("{DIGEST}.mov")),
            Some("video/quicktime")
        );
        for name in [
            format!("{DIGEST}.webm"),
            format!("{DIGEST}.m4v"),
            format!("{DIGEST}.MP4"),
            format!("{DIGEST}.mp4.mov"),
            DIGEST.to_string(),
            format!("{}.mp4", &DIGEST[1..]),
            format!("{}.mp4", DIGEST.to_uppercase()),
            format!("../{DIGEST}.mp4"),
        ] {
            assert_eq!(asset_media_type(&name), None, "{name}");
        }
    }

    /// Every member type core can name is served under that exact type,
    /// except HTML, which only the session artifact route serves.
    #[test]
    fn every_member_extension_maps_back_to_its_media_type() {
        for (media_type, extension) in rosetta_core::assets::MEMBER_TYPES {
            let served = asset_media_type(&format!("{DIGEST}.{extension}"));
            if media_type == "text/html; charset=utf-8" {
                assert_eq!(served, None, "generic asset URLs do not serve HTML");
            } else {
                assert_eq!(served, Some(media_type), "{extension}");
            }
        }
    }
}
