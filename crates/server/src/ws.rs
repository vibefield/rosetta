//! WebSocket subscriptions speaking `rosetta-protocol` frames. The protocol
//! is the hub's, made visible: `Hello` stamps the position, one snapshot
//! frame covers everything up to it, mutations stream from there
//! (at-least-once — clients key by `timeline_id`), and a `Resync` frame
//! announces the barrier before a replacement snapshot.
//!
//! The synchronous hub wakes async subscribers directly through Notify. The
//! stream loops are generic over [`FrameSink`] so tests drive them without
//! sockets — the axum upgrade handlers are thin glue.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as UrlPath, Query, State};
use axum::response::Response;
use futures_util::stream::{SplitSink, SplitStream, StreamExt};
use tokio::time::Instant;

use rosetta_protocol::{PROTOCOL_VERSION, ServerFrame, Stamp};
use rosetta_store::hot::{Mutation, Replay};
use rosetta_store::{queries, timeline_meta};

use crate::enrolled::EnrolledRuntimes;
use crate::http::stores::for_session;
use crate::http::{
    AppState, Failure, ProjectionReader, behind_admission, read_timeline_page, with_read,
};
use crate::hub::{Hub, HubItem, Subscription};

/// Messages in the initial timeline snapshot; older history pages via REST.
const SNAPSHOT_LIMIT: i64 = 200;
/// Idle interval before the server pings. A vanished client fails the ping
/// (or a later send) instead of holding its subscription forever. Unit
/// tests compile the short interval so liveness is provable in real time.
const KEEPALIVE: Duration = if cfg!(test) {
    Duration::from_millis(150)
} else {
    Duration::from_secs(20)
};

pub(crate) trait FrameSink: Send {
    /// Deliver one frame; `Err(())` means the client is gone and the stream
    /// loop must end.
    fn send(&mut self, frame: ServerFrame) -> impl Future<Output = Result<(), ()>> + Send;

    /// Transport-level liveness probe on an idle stream. `Err(())` ends the
    /// loop like a failed send.
    fn ping(&mut self) -> impl Future<Output = Result<(), ()>> + Send;
}

struct WsSink(SplitSink<WebSocket, Message>);

impl FrameSink for WsSink {
    async fn send(&mut self, frame: ServerFrame) -> Result<(), ()> {
        use futures_util::SinkExt;
        let text = serde_json::to_string(&frame).map_err(|_| ())?;
        self.0.send(Message::text(text)).await.map_err(|_| ())
    }

    async fn ping(&mut self) -> Result<(), ()> {
        use futures_util::SinkExt;
        self.0
            .send(Message::Ping(axum::body::Bytes::new()))
            .await
            .map_err(|_| ())
    }
}

/// Consume the client half until it closes or errors. Reading is what lets
/// tungstenite answer client pings and observe Close frames — a push-only
/// socket never notices a polite disconnect.
async fn drain_until_close(mut receiver: SplitStream<WebSocket>) {
    while let Some(Ok(message)) = receiver.next().await {
        if matches!(message, Message::Close(_)) {
            break;
        }
    }
}

/// Select the credential marker a browser offers beside its credential entry
/// (docs/AUTH.md). The upgrade routes' origin guard lives in `auth`, applied
/// before upgrade extraction: browsers do not apply CORS to WebSockets.
fn accept(upgrade: WebSocketUpgrade) -> WebSocketUpgrade {
    upgrade.protocols([crate::auth::WS_PROTOCOL])
}

pub(crate) fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(serde::Deserialize)]
pub(crate) struct ResumeQuery {
    epoch: Option<u64>,
    seq: Option<u64>,
    /// `turns` asks for the view by turns; any other value, or none, is
    /// today's socket.
    view: Option<String>,
    /// Turns in the view's snapshot (1 to 100, default 20).
    limit: Option<i64>,
}

impl ResumeQuery {
    fn stamp(&self) -> Option<Stamp> {
        Some(Stamp {
            epoch: self.epoch?,
            seq: self.seq?,
        })
    }
}

pub(crate) async fn session(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Query(resume): Query<ResumeQuery>,
    upgrade: WebSocketUpgrade,
) -> Response {
    accept(upgrade).on_upgrade(move |socket| async move {
        let (sender, receiver) = socket.split();
        let mut sink = WsSink(sender);
        // Either side ending tears the connection down: a Close/error on the
        // read half cancels the stream, dropping the subscription so the hub
        // prunes it.
        if resume.view.as_deref() == Some("turns") {
            let limit = crate::ws_turns::clamp_limit(resume.limit);
            tokio::select! {
                _ = crate::ws_turns::run_turns_stream(state, id, resume.stamp(), limit, &mut sink) => {}
                _ = drain_until_close(receiver) => {}
            }
            return;
        }
        tokio::select! {
            _ = run_session_stream(state, id, resume.stamp(), &mut sink) => {}
            _ = drain_until_close(receiver) => {}
        }
    })
}

pub(crate) async fn meta(State(state): State<AppState>, upgrade: WebSocketUpgrade) -> Response {
    accept(upgrade).on_upgrade(move |socket| async move {
        let (sender, receiver) = socket.split();
        let mut sink = WsSink(sender);
        tokio::select! {
            _ = run_meta_stream(state.hub, state.enrolled, &mut sink) => {}
            _ = drain_until_close(receiver) => {}
        }
    })
}

pub(crate) async fn collaboration(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    upgrade: WebSocketUpgrade,
) -> Response {
    accept(upgrade).on_upgrade(move |socket| async move {
        let (sender, receiver) = socket.split();
        let mut sink = WsSink(sender);
        tokio::select! {
            _ = run_collaboration_stream(state, id, &mut sink) => {}
            _ = drain_until_close(receiver) => {}
        }
    })
}

async fn collaboration_snapshot(state: &AppState, id: String) -> Result<ServerFrame, Failure> {
    let hide_pending = !state.projection.is_published();
    with_read(state.projection.clone(), move |conn| {
        let hidden = behind_admission(conn, &id, hide_pending)?;
        let (entries, response_runtimes) = if hidden {
            (vec![], vec![])
        } else {
            queries::collaboration_timeline(conn, &id)
                .map_err(|error| Failure::internal(error.to_string()))?
        };
        Ok(ServerFrame::CollaborationSnapshot {
            entries,
            response_runtimes,
        })
    })
    .await
}

fn runtime_frame(row: &rosetta_core::TimelineEntry) -> Option<ServerFrame> {
    if row.model.is_none() && row.effort.is_none() {
        return None;
    }
    Some(ServerFrame::ResponseRuntime {
        observation: rosetta_protocol::ResponseRuntime {
            response_id: row.response.as_ref()?.id.clone(),
            model: row.model.clone(),
            effort: row.effort.clone(),
        },
    })
}

/// A light, complete conversation projection. No private row or timeline-meta
/// body is serialized; the hub filters irrelevant tool updates before queuing.
pub(crate) async fn run_collaboration_stream<S: FrameSink>(
    base: AppState,
    id: String,
    sink: &mut S,
) {
    let mut state = for_session(&base, &id).await;
    let sub = state.hub.subscribe_collaboration(&id);
    if sink
        .send(ServerFrame::Hello {
            protocol_version: PROTOCOL_VERSION,
            stamp: None,
        })
        .await
        .is_err()
    {
        return;
    }
    let Ok(frame) = collaboration_snapshot(&state, id.clone()).await else {
        return;
    };
    if sink.send(frame).await.is_err() {
        return;
    }
    loop {
        match next_or_ping(&sub, sink).await {
            ItemOrEnd::End => return,
            ItemOrEnd::Item(HubItem::Resync) => {
                if sink.send(ServerFrame::Resync).await.is_err() {
                    return;
                }
                state.hub.resync(&sub, now_ms());
                state = for_session(&base, &id).await;
                let Ok(frame) = collaboration_snapshot(&state, id.clone()).await else {
                    return;
                };
                if sink.send(frame).await.is_err() {
                    return;
                }
            }
            ItemOrEnd::Item(HubItem::Mutation { mutation, .. }) => {
                let observation = match &*mutation {
                    Mutation::Message(row) => {
                        if matches!(row.body, rosetta_core::TimelineBody::Collaboration { .. })
                            && sink
                                .send(ServerFrame::Mutation {
                                    stamp: None,
                                    mutation: (*mutation).clone(),
                                })
                                .await
                                .is_err()
                        {
                            return;
                        }
                        runtime_frame(row)
                    }
                    Mutation::Usage { timeline_id, .. } => {
                        let session_id = id.clone();
                        let timeline_id = timeline_id.clone();
                        let hide_pending = !state.projection.is_published();
                        let Ok(observation) = with_read(state.projection.clone(), move |conn| {
                            if behind_admission(conn, &session_id, hide_pending)? {
                                return Ok(None);
                            }
                            queries::response_runtime(conn, &session_id, &timeline_id)
                                .map_err(|error| Failure::internal(error.to_string()))
                        })
                        .await
                        else {
                            return;
                        };
                        observation.map(|observation| ServerFrame::ResponseRuntime { observation })
                    }
                    _ => None,
                };
                if let Some(frame) = observation
                    && sink.send(frame).await.is_err()
                {
                    return;
                }
            }
        }
    }
}

async fn timeline_snapshot(
    projection: Arc<ProjectionReader>,
    session_id: String,
    stamp: Stamp,
) -> Result<ServerFrame, Failure> {
    let hide_pending = !projection.is_published();
    with_read(projection, move |conn| {
        let hidden = behind_admission(conn, &session_id, hide_pending)?;
        let page = read_timeline_page(conn, &session_id, SNAPSHOT_LIMIT, None, hide_pending)?;
        let timeline_meta = if hidden {
            timeline_meta::TimelineMeta::default()
        } else {
            timeline_meta::read(conn, &session_id)
                .map_err(|error| Failure::internal(format!("{error}")))?
        };
        Ok(ServerFrame::TimelineSnapshot {
            stamp,
            entries: page.entries,
            timeline_meta,
            cursor: page.cursor,
            watermark: page.watermark,
        })
    })
    .await
}

async fn timeline_meta_snapshot(
    projection: Arc<ProjectionReader>,
    session_id: String,
    stamp: Option<Stamp>,
) -> Result<ServerFrame, Failure> {
    let hide_pending = !projection.is_published();
    with_read(projection, move |conn| {
        let hidden = behind_admission(conn, &session_id, hide_pending)?;
        let timeline_meta = if hidden {
            timeline_meta::TimelineMeta::default()
        } else {
            timeline_meta::read(conn, &session_id)
                .map_err(|error| Failure::internal(format!("{error}")))?
        };
        Ok(ServerFrame::TimelineMetaSnapshot {
            stamp,
            timeline_meta,
        })
    })
    .await
}

// @atlas step live.frame
/// One session subscription: hello, snapshot-or-replay, then live items
/// until the client disconnects.
pub(crate) async fn run_session_stream<S: FrameSink>(
    base: AppState,
    session_id: String,
    resume: Option<Stamp>,
    sink: &mut S,
) {
    // The store that owns the session answers; a resync asks again, since a
    // move between stores raises one.
    let mut state = for_session(&base, &session_id).await;
    let (sub, stamp, replay) = state.hub.subscribe_resuming(&session_id, resume, now_ms());
    let sub = Arc::new(sub);
    // A ring gap is payload too: before publication a Pending session's
    // reconnect takes the (withheld) snapshot rather than replaying rows.
    let replay = match replay {
        Some(Replay::Mutations(items))
            if !items.is_empty() && withheld(&state.projection, &session_id).await =>
        {
            None
        }
        replay => replay,
    };
    if sink
        .send(ServerFrame::Hello {
            protocol_version: PROTOCOL_VERSION,
            stamp: Some(stamp),
        })
        .await
        .is_err()
    {
        return;
    }

    // A resumable stamp replays the ring gap; anything else takes a full
    // snapshot. Unstamped replay commits only at CaughtUp, after all data
    // and metadata were delivered. An interrupted replay is safely repeated.
    let mut replayed = false;
    if let Some(Replay::Mutations(items)) = replay {
        let mut refresh_timeline_meta = false;
        for mutation in items {
            if matches!(&*mutation, Mutation::TimelineMetaChanged { .. }) {
                refresh_timeline_meta = true;
                continue;
            }
            let frame = ServerFrame::Mutation {
                stamp: None,
                mutation: (*mutation).clone(),
            };
            if sink.send(frame).await.is_err() {
                return;
            }
        }
        if refresh_timeline_meta {
            match timeline_meta_snapshot(state.projection.clone(), session_id.clone(), None).await {
                Ok(frame) => {
                    if sink.send(frame).await.is_err() {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
        if sink.send(ServerFrame::CaughtUp { stamp }).await.is_err() {
            return;
        }
        replayed = true;
    }
    if !replayed {
        match timeline_snapshot(state.projection.clone(), session_id.clone(), stamp).await {
            Ok(frame) => {
                if sink.send(frame).await.is_err() {
                    return;
                }
            }
            Err(failure) => {
                let _ = sink.send(snapshot_failure(failure)).await;
                return;
            }
        }
    }

    loop {
        let item = match next_or_ping(&sub, sink).await {
            ItemOrEnd::Item(item) => item,
            ItemOrEnd::End => return,
        };
        match item {
            HubItem::Mutation { stamp, mutation } => {
                if matches!(&*mutation, Mutation::TimelineMetaChanged { .. }) {
                    match timeline_meta_snapshot(
                        state.projection.clone(),
                        session_id.clone(),
                        stamp,
                    )
                    .await
                    {
                        Ok(frame) => {
                            if sink.send(frame).await.is_err() {
                                return;
                            }
                        }
                        Err(_) => return,
                    }
                    continue;
                }
                let frame = ServerFrame::Mutation {
                    stamp,
                    mutation: (*mutation).clone(),
                };
                if sink.send(frame).await.is_err() {
                    return;
                }
            }
            HubItem::Resync => {
                if sink.send(ServerFrame::Resync).await.is_err() {
                    return;
                }
                let Some(stamp) = state.hub.resync(&sub, now_ms()) else {
                    return;
                };
                state = for_session(&base, &session_id).await;
                match timeline_snapshot(state.projection.clone(), session_id.clone(), stamp).await {
                    Ok(frame) => {
                        if sink.send(frame).await.is_err() {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
        }
    }
}

/// The error frame a failed first snapshot ends its subscription with. A
/// `not_ready` refusal (the shared-cache lock discipline's retryable answer
/// during a cold build, `http/shared_reads.rs`) keeps its code, so a client
/// reconnects quietly instead of showing an error; any other failure stays
/// one opaque internal error.
pub(crate) fn snapshot_failure(failure: Failure) -> ServerFrame {
    let error = failure.into_error();
    let error = if error.code == rosetta_protocol::ErrorCode::NotReady {
        error
    } else {
        rosetta_protocol::ApiError {
            details: None,
            code: rosetta_protocol::ErrorCode::Internal,
            message: "snapshot read failed".into(),
        }
    };
    ServerFrame::Error { error }
}

/// Whether `session_id` is behind the cold admission barrier right now. A
/// failed read answers yes: the caller then takes the snapshot path, which
/// applies the barrier itself.
pub(crate) async fn withheld(projection: &Arc<ProjectionReader>, session_id: &str) -> bool {
    if projection.is_published() {
        return false;
    }
    let session_id = session_id.to_owned();
    with_read(projection.clone(), move |conn| {
        behind_admission(conn, &session_id, true)
    })
    .await
    .unwrap_or(true)
}

pub(crate) enum ItemOrEnd {
    Item(HubItem),
    End,
}

/// Wait for the next hub item, pinging on idle so a dead transport surfaces
/// within one keepalive interval instead of never.
pub(crate) async fn next_or_ping<S: FrameSink>(sub: &Subscription, sink: &mut S) -> ItemOrEnd {
    loop {
        match tokio::time::timeout(KEEPALIVE, sub.recv()).await {
            Ok(item) => return ItemOrEnd::Item(item),
            Err(_idle) => {
                if sink.ping().await.is_err() {
                    return ItemOrEnd::End;
                }
            }
        }
    }
}

fn meta_snapshot(hub: &Hub, enrolled: &EnrolledRuntimes) -> ServerFrame {
    let mut runtimes = hub.runtimes();
    runtimes.sort_by(|a, b| a.id.cmp(&b.id));
    enrolled.decorate_all(&mut runtimes);
    let mut projects = hub.projects();
    projects.sort_by(|a, b| a.id.cmp(&b.id));
    let mut sessions = hub.sessions();
    sessions.sort_by(rosetta_core::SessionRow::compare_recent);
    ServerFrame::MetaSnapshot {
        runtimes,
        projects,
        sessions,
        artifacts_revision: hub.library_revision(),
    }
}

/// The metadata subscription: hello, the mirror as one snapshot, then
/// precise diffs. Meta has no ring, so resync just re-reads the mirror.
/// Runtime rows — in the snapshot and in diffs — carry this start's enrolled
/// presentation, which the mirror deliberately does not hold.
pub(crate) async fn run_meta_stream<S: FrameSink>(
    hub: Arc<Hub>,
    enrolled: Arc<EnrolledRuntimes>,
    sink: &mut S,
) {
    let sub = Arc::new(hub.subscribe_meta());
    if sink
        .send(ServerFrame::Hello {
            protocol_version: PROTOCOL_VERSION,
            stamp: None,
        })
        .await
        .is_err()
    {
        return;
    }
    if sink.send(meta_snapshot(&hub, &enrolled)).await.is_err() {
        return;
    }

    let mut usage = UsageMoves::default();
    loop {
        for mutation in usage.due(Instant::now()) {
            let stamp = None;
            let frame = ServerFrame::Mutation { stamp, mutation };
            if sink.send(frame).await.is_err() {
                return;
            }
        }
        let item = match usage.next_due() {
            None => match next_or_ping(&sub, sink).await {
                ItemOrEnd::Item(item) => item,
                ItemOrEnd::End => return,
            },
            Some(due) => match tokio::time::timeout_at(due, sub.recv()).await {
                Ok(item) => item,
                Err(_due) => continue,
            },
        };
        match item {
            HubItem::Mutation { stamp, mutation } => {
                let mut mutation = (*mutation).clone();
                if let Mutation::UsageMoved { root_session_id } = mutation {
                    usage.waiting.insert(root_session_id);
                    continue;
                }
                if let Mutation::Runtime(row) = &mut mutation {
                    enrolled.decorate(row);
                }
                let frame = ServerFrame::Mutation { stamp, mutation };
                if sink.send(frame).await.is_err() {
                    return;
                }
            }
            HubItem::Resync => {
                if sink.send(ServerFrame::Resync).await.is_err() {
                    return;
                }
                hub.resync(&sub, now_ms());
                if sink.send(meta_snapshot(&hub, &enrolled)).await.is_err() {
                    return;
                }
                // The snapshot carries no usage, and the moves that were
                // queued went with the queue.
                usage.waiting.insert(None);
            }
        }
    }
}

/// The least time between two frames that say one root's usage moved.
const USAGE_PACE: Duration = Duration::from_millis(500);

/// Usage moves on their way to one reader. A busy session moves with every
/// reply: the first move goes out at once, those of the next half second
/// together after it, so none is lost and no root is named more than twice a
/// second.
#[derive(Default)]
struct UsageMoves {
    /// The roots to name next; `None` stands for every session.
    waiting: BTreeSet<Option<String>>,
    /// Nothing is said before this.
    next: Option<Instant>,
}

impl UsageMoves {
    /// When something waiting may be said.
    fn next_due(&self) -> Option<Instant> {
        self.next.filter(|_| !self.waiting.is_empty())
    }

    /// What to say at `now`: nothing, or everything that waits.
    fn due(&mut self, now: Instant) -> Vec<Mutation> {
        if self.waiting.is_empty() || self.next.is_some_and(|next| now < next) {
            return Vec::new();
        }
        self.next = Some(now + USAGE_PACE);
        let mut roots = std::mem::take(&mut self.waiting);
        if roots.contains(&None) {
            roots.retain(Option::is_none);
        }
        roots
            .into_iter()
            .map(|root_session_id| Mutation::UsageMoved { root_session_id })
            .collect()
    }
}

#[cfg(test)]
mod tests;
