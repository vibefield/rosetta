//! What the tests of the transport across stores share: a store's folder
//! made from ops, two stores served by one hub, and a call through the
//! router with the daemon's bearer or a session's grant. Each test file uses
//! a part of it.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use tempfile::TempDir;
use tower::ServiceExt;

use rosetta_core::rows::{ProjectRow, RuntimeRow, SessionRole, SessionRow, StreamState};
use rosetta_core::timeline::{GroupDerivation, GroupKind, Provenance, TimelineGroup};
use rosetta_core::{CanonicalText, IngestOp, ProjectionAsset, TimelineBody, TimelineEntry};
use rosetta_search::{Fts5SidecarSearch, synchronize_fts5_once};
use rosetta_server::grant::{self, GrantClaims};
use rosetta_server::{
    AppState, AuthPolicy, Hub, HubConfig, ProjectionReader, StoreControl, StoreHandle, StoreSet,
    router,
};
use rosetta_store::{Batch, Store};

pub const TOKEN: &str = "rosetta-test-bearer-0123456789abcdef";
pub const KEY: [u8; 32] = *b"grant key: thirty-two bytes long";

pub fn inline(text: &str) -> CanonicalText {
    CanonicalText::inline(text).unwrap()
}

pub fn row(session: &str, id: &str, ordinal: i64, kind: GroupKind, body: TimelineBody) -> IngestOp {
    IngestOp::Message(Box::new(TimelineEntry {
        timeline_id: id.into(),
        session_id: session.into(),
        ordinal,
        group: TimelineGroup {
            id: format!("g-{id}"),
            kind,
            derivation: GroupDerivation::Native,
        },
        response: None,
        block_index: None,
        native_id: None,
        parent_native_id: None,
        at: Some(1_000 + ordinal),
        model: None,
        effort: None,
        body,
        parent_tool_native_id: None,
        usage: Default::default(),
        cost: None,
        provenance: Provenance {
            agent_version: None,
            src_cursor: None,
            src_offset: None,
        },
    }))
}

pub fn prompt(session: &str, id: &str, ordinal: i64, text: &str) -> IngestOp {
    row(
        session,
        id,
        ordinal,
        GroupKind::HumanTurn,
        TimelineBody::User {
            text: Some(inline(text)),
            attachments: vec![],
        },
    )
}

pub fn reply(session: &str, id: &str, ordinal: i64, text: &str) -> IngestOp {
    row(
        session,
        id,
        ordinal,
        GroupKind::AgentCycle,
        TimelineBody::Agent {
            text: Some(inline(text)),
            attachments: vec![],
            citations: vec![],
        },
    )
}

pub fn session(id: &str) -> SessionRow {
    SessionRow {
        id: id.into(),
        native_session_id: format!("native-{id}"),
        runtime_id: "rt1".into(),
        project_id: Some("p1".into()),
        cwd: Some("/w/app".into()),
        parent_session_id: None,
        delegation: None,
        root_session_id: id.into(),
        role: SessionRole::Main,
        title: None,
        summary: None,
        started_at: 1_000,
        updated_at: 2_000,
        activity: None,
        stream_state: StreamState::Indexed,
    }
}

/// One store's folder: its projection on disk with `sessions` and `ops`
/// applied, and its search index synchronized.
pub struct Db {
    pub _dir: TempDir,
    pub path: PathBuf,
    pub store: Store,
    pub search: Fts5SidecarSearch,
}

pub fn db(sessions: &[&str], ops: Vec<IngestOp>) -> Db {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("store.db");
    let mut store = Store::open(&path).unwrap();
    let mut meta = vec![
        IngestOp::Runtime(RuntimeRow {
            id: "rt1".into(),
            kind: "test".into(),
            data_root: "/tmp/test".into(),
            enabled: true,
            account: None,
            config: None,
            skills: None,
            versions_seen: None,
            discovered_at: 1,
            label: None,
            provenance: Default::default(),
        }),
        IngestOp::Project(ProjectRow {
            id: "p1".into(),
            name: "app".into(),
            root_paths: vec!["/w/app".into()],
            git_repo: None,
        }),
    ];
    meta.extend(sessions.iter().map(|id| IngestOp::SessionMeta(session(id))));
    meta.extend(ops);
    store
        .apply(&Batch {
            ops: meta,
            ..Batch::default()
        })
        .unwrap();
    let search = Fts5SidecarSearch::new(&path);
    let ack = synchronize_fts5_once(&search, &AtomicBool::new(false))
        .unwrap()
        .unwrap();
    store
        .acknowledge_search(&ack.projection_epoch, ack.revision)
        .unwrap();
    Db {
        _dir: dir,
        path,
        store,
        search,
    }
}

/// One store served alone, as a daemon of one store serves it.
pub fn one(db: &Db) -> Router {
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    hub.warm(db.store.conn()).unwrap();
    router(AppState::new(hub, db.path.clone()).with_auth(Arc::new(policy())))
}

pub fn handle(name: &str, db: &Db) -> Arc<StoreHandle> {
    Arc::new(StoreHandle::new(
        name,
        db.path.clone(),
        Arc::new(ProjectionReader::file(db.path.clone())),
        Arc::new(db.search.clone()),
    ))
}

pub fn policy() -> AuthPolicy {
    AuthPolicy::new(Some(TOKEN), Some(KEY.to_vec()), &[]).unwrap()
}

/// Two stores, alpha then beta, served by one hub, with `control` when given.
pub struct Two {
    pub alpha: Db,
    pub beta: Db,
    pub _home: TempDir,
    pub app: Router,
    pub hub: Arc<Hub>,
    pub stores: Arc<StoreSet>,
}

pub fn two(alpha: Db, beta: Db, control: Option<Arc<dyn StoreControl>>) -> Two {
    two_shaped(alpha, beta, control, |state, _| state)
}

/// [`two`], its state passed through `shape` (with the set it serves) before
/// it is served.
pub fn two_shaped(
    alpha: Db,
    beta: Db,
    control: Option<Arc<dyn StoreControl>>,
    shape: impl FnOnce(AppState, &Arc<StoreSet>) -> AppState,
) -> Two {
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    hub.set_stores(vec!["alpha".into(), "beta".into()]);
    hub.warm_store("alpha", alpha.store.conn()).unwrap();
    hub.warm_store("beta", beta.store.conn()).unwrap();
    let stores = Arc::new(StoreSet::new(vec![
        handle("alpha", &alpha),
        handle("beta", &beta),
    ]));
    let home = TempDir::new().unwrap();
    let home_db = home.path().join("projection.sqlite");
    let search = Arc::new(Fts5SidecarSearch::new(&home_db));
    let state = AppState::with_stores(hub.clone(), stores.clone(), control, home_db, search)
        .with_auth(Arc::new(policy()));
    let app = router(shape(state, &stores));
    Two {
        alpha,
        beta,
        _home: home,
        app,
        hub,
        stores,
    }
}

pub fn bearer() -> String {
    format!("Bearer {TOKEN}")
}

pub fn grant_for(session: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    format!(
        "Rosetta-Grant {}",
        grant::mint(&KEY, &GrantClaims::read(session, "reader/w1", now + 60_000))
    )
}

pub struct Reply {
    pub status: StatusCode,
    pub reason: Option<String>,
    pub body: serde_json::Value,
    pub bytes: Vec<u8>,
}

pub async fn call(app: &Router, method: &str, uri: &str, authorization: &str) -> Reply {
    send(app, method, uri, authorization, "").await
}

pub async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    authorization: &str,
    body: &'static str,
) -> Reply {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("authorization", authorization)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let reason = response
        .headers()
        .get("x-rosetta-auth")
        .map(|value| value.to_str().unwrap().to_owned());
    let bytes = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    Reply {
        status,
        reason,
        body,
        bytes,
    }
}

pub async fn get(app: &Router, uri: &str) -> Reply {
    call(app, "GET", uri, &bearer()).await
}

pub async fn post(app: &Router, uri: &str) -> Reply {
    call(app, "POST", uri, &bearer()).await
}

pub fn plain_two(control: Option<Arc<dyn StoreControl>>) -> Two {
    two(
        db(&["a1"], vec![prompt("a1", "a1-p", 0, "alpha prompt")]),
        db(&["b1"], vec![prompt("b1", "b1-p", 0, "beta prompt")]),
        control,
    )
}

/// A small picture, as a member a store holds.
pub fn picture() -> ProjectionAsset {
    let mut png = Vec::new();
    image::RgbImage::from_pixel(8, 8, image::Rgb([200, 40, 40]))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    ProjectionAsset::new("image/png", png).unwrap()
}

pub fn files_under(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                found.push(path);
            }
        }
    }
    found
}
