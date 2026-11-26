//! A media member's byte ranges against a real bound server with a bearer and
//! a grant key (docs/AUTH.md §5.4): ranges change nothing about who may read a
//! member. Any live `read` grant opens the route, whatever session it names;
//! the credential is a header, and a grant in the address is no credential.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use rosetta_core::rows::{ProjectRow, RuntimeRow, SessionRole, SessionRow, StreamState};
use rosetta_core::{IngestOp, ProjectionAsset};
use rosetta_server::grant::{self, GrantClaims};
use rosetta_server::{AppState, AuthPolicy, Hub, HubConfig, router};
use rosetta_store::{Batch, Store};
use tempfile::TempDir;

const TOKEN: &str = "member-ranges-bearer-0123456789abcdef";
const KEY: [u8; 32] = *b"grant key: thirty-two bytes long";
/// rosetta's own app: an origin the built-in rule admits.
const APP: &str = "rosetta://app";

fn session(id: &str) -> SessionRow {
    SessionRow {
        id: id.into(),
        native_session_id: format!("native-{id}"),
        runtime_id: "rt1".into(),
        project_id: Some("p1".into()),
        cwd: Some("/w/rosetta".into()),
        parent_session_id: None,
        delegation: None,
        root_session_id: id.into(),
        role: SessionRole::Main,
        title: None,
        summary: None,
        started_at: 10_000,
        updated_at: 10_000,
        activity: None,
        stream_state: StreamState::Streaming,
    }
}

/// A leading `ftyp` box, then bytes that differ along the file, so a range
/// from the wrong place cannot compare equal.
fn video() -> Vec<u8> {
    let mut bytes = 24_u32.to_be_bytes().to_vec();
    bytes.extend_from_slice(b"ftypisom");
    bytes.extend_from_slice(&[0, 0, 2, 0]);
    bytes.extend_from_slice(b"isomiso2");
    bytes.extend((0..70_000_usize).map(|index| (index % 251) as u8 ^ (index >> 8) as u8));
    bytes
}

struct Server {
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
    url: String,
    video: Vec<u8>,
    _store: Store,
    _dir: TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Two sessions and one video member, served under a bearer and a grant key
/// on a real loopback listener.
async fn serve() -> Server {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("projection.sqlite");
    let mut store = Store::open(&db).unwrap();
    let video = video();
    let asset = ProjectionAsset::new("video/mp4", video.clone()).unwrap();
    let url = asset.url().unwrap();
    store
        .apply(&Batch {
            ops: vec![
                IngestOp::Runtime(RuntimeRow {
                    id: "rt1".into(),
                    kind: "claude-code".into(),
                    data_root: "~/.claude".into(),
                    enabled: true,
                    account: None,
                    config: None,
                    skills: None,
                    versions_seen: None,
                    discovered_at: 1_000,
                    label: None,
                    provenance: Default::default(),
                }),
                IngestOp::Project(ProjectRow {
                    id: "p1".into(),
                    name: "rosetta".into(),
                    root_paths: vec!["/w/rosetta".into()],
                    git_repo: None,
                }),
                IngestOp::SessionMeta(session("s1")),
                IngestOp::SessionMeta(session("s2")),
            ],
            ..Batch::default()
        })
        .unwrap();
    store
        .apply(&Batch {
            ops: vec![IngestOp::ProjectionAsset { asset }],
            ..Batch::default()
        })
        .unwrap();
    let hub = Arc::new(Hub::new(HubConfig::default(), 1));
    hub.warm(store.conn()).unwrap();
    let policy = AuthPolicy::new(Some(TOKEN), Some(KEY.to_vec()), &[]).unwrap();
    let state = AppState::new(hub, db).with_auth(Arc::new(policy));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    Server {
        addr,
        task,
        url,
        video,
        _store: store,
        _dir: dir,
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// A live read grant for `session`.
fn grant_for(session: &str) -> String {
    grant::mint(
        &KEY,
        &GrantClaims::read(session, "member-reader", now_ms() + 60_000),
    )
}

#[derive(Debug)]
struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

impl Server {
    /// One raw HTTP/1.1 exchange, so nothing between the test and the daemon
    /// adds or drops a header, and the body comes back as bytes.
    async fn get(&self, path: &str, headers: &[(&str, &str)]) -> Reply {
        let mut stream = tokio::net::TcpStream::connect(self.addr).await.unwrap();
        let mut request = format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
            self.addr
        );
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut raw))
            .await
            .expect("the daemon answered")
            .unwrap();
        let split = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap_or_else(|| panic!("no head in {:?}", String::from_utf8_lossy(&raw)));
        let head = String::from_utf8_lossy(&raw[..split]).into_owned();
        let mut lines = head.lines();
        let status = lines
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse().ok())
            .unwrap_or_else(|| panic!("no status line in {head:?}"));
        let headers = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
            .collect();
        Reply {
            status,
            headers,
            body: raw[split + 4..].to_vec(),
        }
    }
}

#[tokio::test]
async fn a_read_grant_for_another_session_reads_a_range() {
    let server = serve().await;
    let len = server.video.len();
    // s2's row names no member: a member is opened by its digest, so any live
    // read grant reads it, as the whole member always could be.
    let read = format!("Rosetta-Grant {}", grant_for("s2"));
    for (range, first, last) in [
        ("bytes=0-1", 0, 1),
        ("bytes=-4096", len - 4096, len - 1),
        ("bytes=30000-30099", 30_000, 30_099),
    ] {
        let reply = server
            .get(&server.url, &[("authorization", &read), ("range", range)])
            .await;
        assert_eq!(reply.status, 206, "{range}: {reply:?}");
        assert_eq!(reply.header("x-rosetta-auth"), None);
        assert_eq!(
            reply.header("content-range"),
            Some(format!("bytes {first}-{last}/{len}").as_str())
        );
        assert_eq!(
            reply.header("content-length"),
            Some((last - first + 1).to_string().as_str())
        );
        assert_eq!(reply.header("accept-ranges"), Some("bytes"));
        assert_eq!(reply.header("content-type"), Some("video/mp4"));
        assert!(reply.body == server.video[first..=last], "{range}");
    }
    // The bearer reads a range the same way.
    let by_bearer = server
        .get(
            &server.url,
            &[
                ("authorization", &format!("Bearer {TOKEN}")),
                ("range", "bytes=16-23"),
            ],
        )
        .await;
    assert_eq!(by_bearer.status, 206, "{by_bearer:?}");
    assert_eq!(by_bearer.body, b"isomiso2");
}

#[tokio::test]
async fn a_range_with_no_credential_is_refused() {
    let server = serve().await;
    for headers in [vec![("range", "bytes=0-1")], vec![]] {
        let reply = server.get(&server.url, &headers).await;
        assert_eq!(reply.status, 401, "{reply:?}");
        assert_eq!(reply.header("x-rosetta-auth"), Some("missing"));
        assert_eq!(reply.header("content-range"), None);
        assert!(
            !reply.body.windows(8).any(|window| window == b"ftypisom"),
            "a refusal carries no byte of the member"
        );
    }
}

#[tokio::test]
async fn a_grant_in_the_query_string_is_not_a_credential() {
    let server = serve().await;
    let grant = grant_for("s1");
    for query in [
        format!("grant={grant}"),
        format!("authorization=Rosetta-Grant%20{grant}"),
        format!("access_token={grant}"),
        format!("token={TOKEN}"),
    ] {
        let path = format!("{}?{query}", server.url);
        let reply = server.get(&path, &[("range", "bytes=0-1")]).await;
        assert_eq!(reply.status, 401, "{query}: {reply:?}");
        assert_eq!(reply.header("x-rosetta-auth"), Some("missing"), "{query}");
        assert!(
            !reply.body.windows(8).any(|window| window == b"ftypisom"),
            "{query}"
        );
    }
    // The same grant in its header opens the same address.
    let reply = server
        .get(
            &format!("{}?grant={grant}", server.url),
            &[
                ("authorization", &format!("Rosetta-Grant {grant}")),
                ("range", "bytes=0-1"),
            ],
        )
        .await;
    assert_eq!(reply.status, 206, "{reply:?}");
}

#[tokio::test]
async fn an_allowed_page_can_read_a_ranged_answer() {
    let server = serve().await;
    let read = format!("Rosetta-Grant {}", grant_for("s1"));
    let reply = server
        .get(
            &server.url,
            &[
                ("origin", APP),
                ("authorization", &read),
                ("range", "bytes=0-1"),
            ],
        )
        .await;
    assert_eq!(reply.status, 206, "{reply:?}");
    assert_eq!(reply.header("access-control-allow-origin"), Some(APP));
    let exposed = reply
        .header("access-control-expose-headers")
        .unwrap()
        .to_ascii_lowercase();
    for name in ["content-range", "accept-ranges", "etag"] {
        assert!(
            exposed.split(',').any(|entry| entry.trim() == name),
            "{name} in {exposed}"
        );
    }
}
