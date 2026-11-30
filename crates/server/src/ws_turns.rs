//! The turns view of the session socket: `/ws/sessions/{id}?view=turns`.
//!
//! It speaks the session socket's protocol with whole turns in place of rows:
//! `hello`, a `turns_snapshot` of the newest `limit` turns, then one
//! `turn_changed` for each turn a burst of commits changed, `caught_up` after
//! a replay, `resync` before a replacement snapshot, and `error`. A client
//! that does not ask for the view gets today's frames, byte for byte.
//!
//! A burst is one hub item and the items already queued behind it (at most
//! [`BURST_MAX`] more). Its ordinals are read back as whole turns in ONE
//! SQLite snapshot, so one arriving reply costs one frame whatever the
//! conversation's length, and fifty rows of one turn cost one frame too.
//! Every frame of a burst but the last carries a null stamp; the last carries
//! the stamp of the burst's last item, so a client that drops mid-burst
//! resumes before it and is sent the burst again: at least once, never a gap.

use std::collections::HashMap;
use std::sync::Arc;

use rosetta_core::timeline::Notice;
use rosetta_core::{GroupKind, TimelineBody, TimelineEntry};
use rosetta_protocol::{
    ApiError, ConversationTurn, ErrorCode, PROTOCOL_VERSION, ServerFrame, Stamp, TurnState,
};
use rosetta_store::hot::{Mutation, Replay};
use rosetta_store::{queries, turn_read};
use rusqlite::Connection;

use crate::http::stores::for_session;
use crate::http::{AppState, Failure, behind_admission, with_read};
use crate::hub::{HubItem, Subscription};
use crate::ws::{FrameSink, ItemOrEnd, next_or_ping, now_ms, snapshot_failure, withheld};

/// Turns in a snapshot when the client names no limit.
const DEFAULT_LIMIT: i64 = 20;
/// The most turns a snapshot holds.
const MAX_LIMIT: i64 = 100;
/// Items taken after the first one into one burst.
const BURST_MAX: usize = 256;

/// The socket's `limit`, clamped to 1..=100 (default 20): an upgrade has no
/// good answer for a bad number, so it is never refused.
pub(crate) fn clamp_limit(limit: Option<i64>) -> i64 {
    limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
}

/// A row that opens a turn: a `user` row, or one whose group is a human turn
/// or a parent invocation (the store's own rule).
fn opens_turn(entry: &TimelineEntry) -> bool {
    matches!(entry.body, TimelineBody::User { .. })
        || matches!(
            entry.group.kind,
            GroupKind::HumanTurn | GroupKind::ParentInvocation
        )
}

/// A recorded turn end. It changes the turns before it that have no end of
/// their own (`unknown` becomes `cut_off`), so it re-reads the window.
fn ends_turn(entry: &TimelineEntry) -> bool {
    matches!(
        entry.body,
        TimelineBody::Notice {
            notice: Notice::TurnEnded { .. }
        }
    )
}

/// What one burst of hub items asks to read again.
#[derive(Default)]
struct Burst {
    ordinals: Vec<i64>,
    /// Timeline ids of updated tool rows, read to their ordinals.
    tools: Vec<String>,
    /// A recorded end arrived: the window's turns are read again.
    ended: bool,
    /// The session was swept: the burst ends with a replacement snapshot.
    swept: bool,
    /// The stamp of the burst's last item.
    stamp: Option<Stamp>,
}

impl Burst {
    fn take(&mut self, stamp: Option<Stamp>, mutation: &Mutation) {
        self.stamp = stamp.or(self.stamp);
        match mutation {
            Mutation::Message(entry) => {
                self.ordinals.push(entry.ordinal);
                // An arriving opener closes the turn before it.
                if opens_turn(entry) && entry.ordinal > 0 {
                    self.ordinals.push(entry.ordinal - 1);
                }
                self.ended |= ends_turn(entry);
            }
            Mutation::ToolUpdated { timeline_id, .. } => self.tools.push(timeline_id.clone()),
            Mutation::SessionSwept { .. } => self.swept = true,
            // Usage and timeline-meta changes move no turn's shape.
            _ => {}
        }
    }
}

/// The newest `limit` turns, as a snapshot sends them.
struct Window {
    watermark: String,
    turns: Vec<ConversationTurn>,
    more_before: bool,
    withheld: bool,
}

/// What one read of a burst found.
enum Read {
    /// The session is not in the store.
    Missing,
    /// Still behind the admission barrier: nothing is sent.
    Withheld,
    /// The watermark moved, or the session was swept: a replacement snapshot.
    Snapshot(Window),
    /// The turns holding the burst's ordinals, and the window read again when
    /// a recorded end arrived (or a replay seeds what the client holds).
    Changes {
        watermark: String,
        holding: Vec<ConversationTurn>,
        window: Option<Vec<ConversationTurn>>,
    },
}

fn internal(error: impl std::fmt::Display) -> Failure {
    Failure::internal(error.to_string())
}

fn read_window(
    conn: &Connection,
    session_id: &str,
    limit: i64,
    hide_pending: bool,
) -> Result<Option<Window>, Failure> {
    if queries::session_stream_state(conn, session_id)
        .map_err(internal)?
        .is_none()
    {
        return Ok(None);
    }
    let watermark = queries::session_watermark(conn, session_id).map_err(internal)?;
    if behind_admission(conn, session_id, hide_pending)? {
        return Ok(Some(Window {
            watermark,
            turns: Vec::new(),
            more_before: false,
            withheld: true,
        }));
    }
    let window = turn_read::turn_page(conn, session_id, None, None, limit).map_err(internal)?;
    Ok(Some(Window {
        watermark,
        turns: window.turns,
        more_before: window.more_before,
        withheld: false,
    }))
}

/// One read for one burst: the session's gates, its watermark and the turns
/// the burst changed, in one SQLite snapshot. `sent` is the watermark the
/// client holds, `None` on a replay (the client's is not known here).
fn read_burst(
    conn: &Connection,
    session_id: &str,
    burst: &Burst,
    limit: i64,
    hide_pending: bool,
    sent: Option<&str>,
) -> Result<Read, Failure> {
    if queries::session_stream_state(conn, session_id)
        .map_err(internal)?
        .is_none()
    {
        return Ok(Read::Missing);
    }
    if behind_admission(conn, session_id, hide_pending)? {
        return Ok(Read::Withheld);
    }
    let watermark = queries::session_watermark(conn, session_id).map_err(internal)?;
    if burst.swept || sent.is_some_and(|sent| sent != watermark) {
        return Ok(match read_window(conn, session_id, limit, hide_pending)? {
            Some(window) => Read::Snapshot(window),
            None => Read::Missing,
        });
    }
    let mut ordinals = burst.ordinals.clone();
    for timeline_id in &burst.tools {
        if let Some(ordinal) =
            turn_read::ordinal_of(conn, session_id, timeline_id).map_err(internal)?
        {
            ordinals.push(ordinal);
        }
    }
    let holding = if ordinals.is_empty() {
        Vec::new()
    } else {
        turn_read::turns_holding(conn, session_id, &ordinals).map_err(internal)?
    };
    let window = if burst.ended || sent.is_none() {
        Some(
            turn_read::turn_page(conn, session_id, None, None, limit)
                .map_err(internal)?
                .turns,
        )
    } else {
        None
    };
    Ok(Read::Changes {
        watermark,
        holding,
        window,
    })
}

fn not_found(session_id: &str) -> ServerFrame {
    ServerFrame::Error {
        error: ApiError {
            details: None,
            code: ErrorCode::NotFound,
            message: format!("no session {session_id}"),
        },
    }
}

/// One turns subscription's state between bursts.
struct TurnsStream<'a, S: FrameSink> {
    /// The state the socket was opened with: a resync resolves the owner
    /// store from it again.
    base: AppState,
    /// The state as the store that owns the session answers it.
    state: AppState,
    session_id: String,
    limit: i64,
    sink: &'a mut S,
    /// The watermark of the last snapshot sent.
    watermark: Option<String>,
    /// The state of every turn the client was sent, by key: a recorded end
    /// re-sends only the window's turns whose state it moved.
    held: HashMap<String, TurnState>,
    /// The newest stamp seen, for a snapshot whose burst carried none.
    stamp: Stamp,
}

/// `Err(())`: the client is gone, or the stream ended with an error frame.
type Step = Result<(), ()>;

impl<S: FrameSink> TurnsStream<'_, S> {
    fn hide_pending(&self) -> bool {
        !self.state.projection.is_published()
    }

    async fn send(&mut self, frame: ServerFrame) -> Step {
        self.sink.send(frame).await
    }

    /// Send a snapshot read now, stamped `stamp`. A missing session sends
    /// `error not_found`, a failed read the socket's error frame; both end.
    async fn snapshot(&mut self, stamp: Stamp) -> Step {
        let (session_id, limit, hide_pending) =
            (self.session_id.clone(), self.limit, self.hide_pending());
        let read = with_read(self.state.projection.clone(), move |conn| {
            read_window(conn, &session_id, limit, hide_pending)
        })
        .await;
        match read {
            Ok(Some(window)) => self.send_window(stamp, window).await,
            Ok(None) => {
                let frame = not_found(&self.session_id);
                let _ = self.send(frame).await;
                Err(())
            }
            Err(failure) => {
                let _ = self.send(snapshot_failure(failure)).await;
                Err(())
            }
        }
    }

    async fn send_window(&mut self, stamp: Stamp, window: Window) -> Step {
        self.held = window
            .turns
            .iter()
            .map(|turn| (turn.key.clone(), turn.outcome.state))
            .collect();
        self.watermark = Some(window.watermark.clone());
        self.send(ServerFrame::TurnsSnapshot {
            stamp,
            session_id: self.session_id.clone(),
            turns: window.turns,
            watermark: window.watermark,
            more_before: window.more_before,
            withheld: window.withheld,
        })
        .await
    }

    /// Read one burst and send what it changed. `replay`: every frame
    /// carries a null stamp, and the client's watermark is not known.
    async fn burst(&mut self, burst: Burst, replay: bool) -> Step {
        if let Some(stamp) = burst.stamp {
            self.stamp = stamp;
        }
        let (session_id, limit, hide_pending) =
            (self.session_id.clone(), self.limit, self.hide_pending());
        let sent = if replay { None } else { self.watermark.clone() };
        let burst = Arc::new(burst);
        let read = {
            let burst = burst.clone();
            with_read(self.state.projection.clone(), move |conn| {
                read_burst(
                    conn,
                    &session_id,
                    &burst,
                    limit,
                    hide_pending,
                    sent.as_deref(),
                )
            })
            .await
        };
        let read = match read {
            Ok(read) => read,
            Err(failure) => {
                let _ = self.send(snapshot_failure(failure)).await;
                return Err(());
            }
        };
        match read {
            Read::Missing => {
                let frame = not_found(&self.session_id);
                let _ = self.send(frame).await;
                Err(())
            }
            Read::Withheld => Ok(()),
            Read::Snapshot(window) => {
                let stamp = burst.stamp.unwrap_or(self.stamp);
                self.send_window(stamp, window).await
            }
            Read::Changes {
                watermark,
                holding,
                window,
            } => {
                let changed = self.changed(holding, window, replay && burst.ended);
                self.watermark = Some(watermark);
                let last = changed.len();
                for (at, turn) in changed.into_iter().enumerate() {
                    let stamp = if replay || at + 1 < last {
                        None
                    } else {
                        burst.stamp
                    };
                    self.held.insert(turn.key.clone(), turn.outcome.state);
                    self.send(ServerFrame::TurnChanged {
                        stamp,
                        turn: Box::new(turn),
                    })
                    .await?;
                }
                Ok(())
            }
        }
    }

    /// The turns to send for one burst, each once, oldest first: every turn
    /// holding a changed ordinal, and each turn of a window read again whose
    /// state moved from what the client holds. `whole_window`: send every
    /// turn of the window (a replay, where what the client holds is unknown).
    fn changed(
        &mut self,
        holding: Vec<ConversationTurn>,
        window: Option<Vec<ConversationTurn>>,
        whole_window: bool,
    ) -> Vec<ConversationTurn> {
        let mut turns = holding;
        if let Some(window) = window {
            for turn in window {
                if turns.iter().any(|held| held.key == turn.key) {
                    continue;
                }
                let moved = match self.held.get(&turn.key) {
                    Some(state) => *state != turn.outcome.state,
                    None => false,
                };
                if whole_window || moved {
                    turns.push(turn);
                } else if !self.held.contains_key(&turn.key) {
                    // A replay seeds what the client is taken to hold.
                    self.held.insert(turn.key.clone(), turn.outcome.state);
                }
            }
        }
        turns.sort_by_key(|turn| turn.first_ordinal);
        turns
    }

    /// The live loop: bursts, resyncs, until the client goes.
    async fn live(&mut self, sub: &Subscription) {
        loop {
            let first = match next_or_ping(sub, self.sink).await {
                ItemOrEnd::Item(item) => item,
                ItemOrEnd::End => return,
            };
            let mut resync = false;
            match first {
                HubItem::Resync => resync = true,
                HubItem::Mutation { stamp, mutation } => {
                    let mut burst = Burst::default();
                    burst.take(stamp, &mutation);
                    let mut taken = 0;
                    while taken < BURST_MAX && !burst.swept {
                        match sub.try_recv() {
                            Some(HubItem::Mutation { stamp, mutation }) => {
                                burst.take(stamp, &mutation);
                                taken += 1;
                            }
                            Some(HubItem::Resync) => {
                                resync = true;
                                break;
                            }
                            None => break,
                        }
                    }
                    if self.burst(burst, false).await.is_err() {
                        return;
                    }
                }
            }
            if resync {
                if self.send(ServerFrame::Resync).await.is_err() {
                    return;
                }
                let Some(stamp) = self.state.hub.resync(sub, now_ms()) else {
                    return;
                };
                self.stamp = stamp;
                self.state = for_session(&self.base, &self.session_id).await;
                if self.snapshot(stamp).await.is_err() {
                    return;
                }
            }
        }
    }
}

/// One session subscription in the turns view: hello, a snapshot or the
/// replayed changes, then live bursts until the client disconnects.
pub(crate) async fn run_turns_stream<S: FrameSink>(
    base: AppState,
    session_id: String,
    resume: Option<Stamp>,
    limit: i64,
    sink: &mut S,
) {
    let state = for_session(&base, &session_id).await;
    let (sub, stamp, replay) = state.hub.subscribe_resuming(&session_id, resume, now_ms());
    // As the rows view: before publication a Pending session's reconnect
    // takes the (withheld) snapshot rather than a replay.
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
    let mut stream = TurnsStream {
        base,
        state,
        session_id,
        limit,
        sink,
        watermark: None,
        held: HashMap::new(),
        stamp,
    };
    if let Some(Replay::Mutations(items)) = replay {
        // The ring's gap, coalesced as a live burst is, every frame unstamped,
        // then the point it caught up to.
        let mut burst = Burst::default();
        for mutation in &items {
            burst.take(None, mutation);
        }
        if stream.burst(burst, true).await.is_err() {
            return;
        }
        if stream.send(ServerFrame::CaughtUp { stamp }).await.is_err() {
            return;
        }
    } else if stream.snapshot(stamp).await.is_err() {
        return;
    }
    stream.live(&sub).await;
}

#[cfg(test)]
mod tests;
