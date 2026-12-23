//! server::hub — the pub/sub fan-out over the store's hot tier
//! (docs/ingest-engine.html, "The hot tier"). Topics are cache keys: one per
//! watched session (ring-backed) plus the metadata surface (mirror-backed).
//!
//! Subscription protocol (spaghetti's observer semantics, ported):
//! subscribing returns a [`Stamp`]; the caller reads its DB snapshot AFTER
//! subscribing (the projection is always at or ahead of the stamp), replays
//! `> stamp.seq` via [`Hub::replay_session`] on reconnect, then consumes
//! live items. Delivery is at-least-once and idempotent for clients keyed by
//! `timeline_id`, so a snapshot/replay overlap is harmless. Ring overflow, a
//! lagging consumer, or a generation swap raises a RESYNC BARRIER: the
//! subscriber sees [`HubItem::Resync`] exactly once, delivery stops, and
//! [`Hub::resync`] re-stamps for a replacement snapshot. Identity is never
//! bound to delivery sequence.
//!
//! The hub is synchronous and lock-based — one local daemon, in-process,
//! never an external cache server. The async axum layer arrives on top of
//! it; nothing here blocks except subscribers waiting for items.
//!
//! Stores. The metadata mirror is one PARTITION per store, in record order,
//! each with its own admission barrier and library revision, merged into the
//! one view every list, snapshot and meta diff reads ([`merge`] states the
//! rules). A session is answered from its OWNER: the first store in order
//! that holds it listed and published. A store's session traffic for a
//! session another store owns is neither ringed nor delivered, and a session
//! whose owner moves resyncs its readers. Rings, topics and subscriptions are
//! shared by every partition. Each `_store` method acts on one partition,
//! making it at the end of the order on first use; today's methods act on
//! `_home`, so a daemon that never names a store sees exactly today's hub.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rosetta_core::rows::{Ms, ProjectRow, RuntimeRow, SessionRow};
use rosetta_store::StoreError;
use rosetta_store::hot::{Effects, HotConfig, MetaEffects, Mutation, Replay, Stamp, TailRings};
use rusqlite::Connection;

use crate::stores::HOME_STORE;

mod list;
mod merge;

use merge::{Dropped, Fold, Merged, Partition};

#[derive(Debug, Clone)]
pub struct HubConfig {
    pub hot: HotConfig,
    /// Undelivered items a subscriber may queue before its resync barrier
    /// trips (the "lagging subscriber" rule).
    pub subscriber_queue: usize,
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            hot: HotConfig::default(),
            subscriber_queue: 1024,
        }
    }
}

/// One delivery to a subscriber.
#[derive(Debug, Clone, PartialEq)]
pub enum HubItem {
    Mutation {
        /// Ring position after this mutation — the client's resume point.
        /// `None` on the meta topic, which has no ring (the mirror is the
        /// state; resync re-reads it wholesale).
        stamp: Option<Stamp>,
        mutation: Arc<Mutation>,
    },
    /// Barrier: delivery has stopped for this subscriber. Call
    /// [`Hub::resync`] and take a replacement snapshot.
    Resync,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Topic {
    Session(String),
    Collaboration(String),
    Meta,
}

impl Topic {
    fn session_id(&self) -> Option<&str> {
        match self {
            Self::Session(id) | Self::Collaboration(id) => Some(id),
            Self::Meta => None,
        }
    }

    fn accepts(&self, session_id: &str, mutation: &Mutation) -> bool {
        match self {
            Self::Session(id) => id == session_id,
            Self::Collaboration(id) if id == session_id => match mutation {
                Mutation::Message(row) => {
                    matches!(row.body, rosetta_core::TimelineBody::Collaboration { .. })
                        || (row.response.is_some() && (row.model.is_some() || row.effort.is_some()))
                }
                Mutation::Usage { .. } => true,
                _ => false,
            },
            _ => false,
        }
    }
}

#[derive(Debug)]
struct SubShared {
    queue: Mutex<VecDeque<HubItem>>,
    ready: Condvar,
    async_ready: tokio::sync::Notify,
    /// The barrier: while set, publishes skip this subscriber.
    needs_resync: AtomicBool,
    closed: AtomicBool,
}

/// A subscriber handle. Dropping it unsubscribes (the hub prunes lazily).
#[derive(Debug)]
pub struct Subscription {
    id: u64,
    shared: Arc<SubShared>,
}

impl Subscription {
    /// One async consumer sleeps until publication; no bridge thread or polling.
    pub async fn recv(&self) -> HubItem {
        loop {
            let notified = self.shared.async_ready.notified();
            if let Some(item) = self.try_recv() {
                return item;
            }
            notified.await;
        }
    }
    /// Block for the next item, up to `timeout`.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<HubItem> {
        let deadline = Instant::now() + timeout;
        let mut queue = self.shared.queue.lock().expect("hub queue poisoned");
        loop {
            if let Some(item) = queue.pop_front() {
                return Some(item);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (guard, _) = self
                .shared
                .ready
                .wait_timeout(queue, deadline - now)
                .expect("hub queue poisoned");
            queue = guard;
        }
    }

    pub fn try_recv(&self) -> Option<HubItem> {
        self.shared
            .queue
            .lock()
            .expect("hub queue poisoned")
            .pop_front()
    }

    pub fn pending(&self) -> usize {
        self.shared.queue.lock().expect("hub queue poisoned").len()
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::SeqCst);
    }
}

struct SubEntry {
    topic: Topic,
    shared: Arc<SubShared>,
}

struct HubState {
    rings: TailRings,
    /// One metadata mirror per store, in record order.
    partitions: Vec<Partition>,
    /// The partitions read as one surface.
    merged: Merged,
    subs: HashMap<u64, SubEntry>,
    next_sub_id: u64,
    /// Cumulative absorb counters since construction, for /api/status.
    totals: rosetta_protocol::HubStatus,
    /// The latest `now` any caller passed: a session's owner can move in a
    /// call that takes none, and its ring is renewed at this time.
    clock: Ms,
}

/// What [`Hub::remove_store`] took out of the merged view.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RemovedStore {
    /// Session rows (children included) no other store holds.
    pub sessions: usize,
    /// Project rows no other store holds.
    pub projects: usize,
    /// Runtime rows no other store holds.
    pub runtimes: usize,
    /// Resync barriers raised: every meta subscriber, and every subscriber
    /// of a session the store owned.
    pub resyncs: u64,
}

/// What one [`Hub::absorb`] call did — the live path's instrumentation.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AbsorbReport {
    /// Session-scoped mutations fanned out (and ringed where rings exist).
    pub session_mutations: u64,
    /// Precise metadata diffs delivered to meta subscribers.
    pub meta_events: u64,
    /// Resync barriers raised this pass (lag, sweeps, or overflow).
    pub resyncs: u64,
    pub rings_evicted: u64,
    /// The drained effects overflowed: rings were cleared wholesale and the
    /// mirror rewarmed from the projection.
    pub overflow_rewarm: bool,
}

/// The fan-out hub. `Sync` by design: the daemon absorbs from its writer
/// loop while server threads subscribe and read.
pub struct Hub {
    config: HubConfig,
    state: Mutex<HubState>,
}

impl Hub {
    /// `epoch_base` must be fresh per process (pass wall-clock millis) so
    /// stamps from before a restart can never validate — restart mints new
    /// epochs by construction.
    pub fn new(config: HubConfig, epoch_base: u64) -> Self {
        let rings = TailRings::new(config.hot.clone(), epoch_base);
        Self {
            config,
            state: Mutex::new(HubState {
                rings,
                partitions: Vec::new(),
                merged: Merged::default(),
                subs: HashMap::new(),
                next_sub_id: 1,
                totals: rosetta_protocol::HubStatus::default(),
                clock: 0,
            }),
        }
    }

    /// Load the metadata mirror from the projection — startup, before the
    /// first absorb. Returns the number of resident rows loaded.
    pub fn warm(&self, conn: &Connection) -> Result<usize, StoreError> {
        self.warm_store(HOME_STORE, conn)
    }

    /// [`Hub::warm`] for one store's partition. While that partition is the
    /// hub's only one, it is today's warm and publishes nothing: it is meant
    /// for a store warmed before the transport binds. Beside other partitions
    /// the store joins a merged view that may already be read, so the rows it
    /// brings in are published as [`Hub::rewarm_store`] publishes them. A
    /// session whose owner moves resyncs its readers either way. A store that
    /// starts while the daemon serves, alone or not, calls
    /// [`Hub::rewarm_store`] (after [`Hub::set_hide_pending_store`] for a
    /// fresh build). Returns the rows loaded into the partition.
    pub fn warm_store(&self, name: &str, conn: &Connection) -> Result<usize, StoreError> {
        let mut state = self.state.lock().expect("hub state poisoned");
        let state = &mut *state;
        let at = partition(state, name);
        let events = state.partitions[at].mirror.warm(conn)?;
        let loaded = events.len();
        let fold = state
            .merged
            .fold(&state.partitions, events, &Dropped::default());
        if state.partitions.len() > 1 {
            prune_closed(state);
            self.publish_fold(state, fold);
        } else {
            let now = state.clock;
            let resyncs = renew_moved(state, &fold.moved, now);
            state.totals.resyncs += resyncs;
        }
        Ok(loaded)
    }

    /// Mid-backfill mirror refresh: re-read the whole surface and fan the
    /// changes to meta subscribers. The cold path's substitute for effects,
    /// which only flow once the live loop owns the store — and precise,
    /// because the mirror's warm diffs against resident state and emits
    /// only rows that actually changed. Returns the diffs delivered.
    pub fn rewarm(&self, conn: &Connection) -> Result<usize, StoreError> {
        self.rewarm_store(HOME_STORE, conn)
    }

    /// [`Hub::rewarm`] for one store's partition; the diffs delivered are the
    /// merged view's.
    pub fn rewarm_store(&self, name: &str, conn: &Connection) -> Result<usize, StoreError> {
        let mut state = self.state.lock().expect("hub state poisoned");
        let state = &mut *state;
        prune_closed(state);
        let at = partition(state, name);
        let events = state.partitions[at].mirror.warm(conn)?;
        let fold = state
            .merged
            .fold(&state.partitions, events, &Dropped::default());
        Ok(self.publish_fold(state, fold))
    }

    /// Absorb one drained [`MetaEffects`] batch, strictly after its
    /// transactions committed: re-read only the identity rows it names,
    /// upsert-or-drop them in the mirror, and fan the diffs to meta
    /// subscribers. The events are exactly the ones [`Hub::rewarm`] would
    /// have emitted for those rows — precise, because the mirror diffs
    /// against resident state — at the cost of the named rows instead of the
    /// whole surface. Returns the diffs delivered.
    ///
    /// Same calling discipline as [`Hub::absorb`]: the writer that committed
    /// the batch calls this, so the mirror advances in commit order.
    ///
    /// A failed read leaves the mirror untouched — [`rosetta_store::hot::MetaMirror`] reads a
    /// whole pass before absorbing any of it — but the error still consumes
    /// this drain. A caller that means to survive one must keep the keys and
    /// retry them, or fold them into its next drain; keys dropped on the
    /// error are rows nothing re-reads until the next whole-surface
    /// [`Hub::rewarm`].
    pub fn absorb_meta(
        &self,
        conn: &Connection,
        effects: MetaEffects,
    ) -> Result<usize, StoreError> {
        self.absorb_meta_store(HOME_STORE, conn, effects)
    }

    /// [`Hub::absorb_meta`] for one store's partition. A row the store no
    /// longer holds leaves its partition silently, and the merged view takes
    /// it from the next store that holds it, or drops it.
    pub fn absorb_meta_store(
        &self,
        name: &str,
        conn: &Connection,
        effects: MetaEffects,
    ) -> Result<usize, StoreError> {
        let mut state = self.state.lock().expect("hub state poisoned");
        let state = &mut *state;
        prune_closed(state);
        let at = partition(state, name);
        // The rows this pass may drop without a diff: what it names, and each
        // named session's ancestry before and after it.
        let mut dropped = Dropped {
            sessions: BTreeSet::new(),
            projects: effects.projects.clone(),
            runtimes: effects.runtimes.clone(),
        };
        merge::session_chains(
            &state.partitions[at].mirror,
            &effects.sessions,
            &mut dropped.sessions,
        );
        let events = state.partitions[at].mirror.refresh_meta(conn, &effects)?;
        merge::session_chains(
            &state.partitions[at].mirror,
            &effects.sessions,
            &mut dropped.sessions,
        );
        let mut fold = state.merged.fold(&state.partitions, events, &dropped);
        fold.events
            .extend(state.merged.usage_moved(name, &effects.usage));
        Ok(self.publish_fold(state, fold))
    }

    /// Tell every meta reader that what any session used, or what it cost, may
    /// be another figure now: a store was published, or stored usage was
    /// priced again. Neither says it row by row.
    pub fn usage_moved_all(&self) {
        let mut state = self.state.lock().expect("hub state poisoned");
        prune_closed(&mut state);
        let fold = Fold {
            events: vec![Mutation::UsageMoved {
                root_session_id: None,
            }],
            ..Fold::default()
        };
        self.publish_fold(&mut state, fold);
    }

    /// Hold the cold admission barrier in the mirror: from now on a Pending
    /// session's activity is withheld and no rollup counts a Pending member,
    /// as every payload route withholds them. A fresh build sets this before
    /// its first warm; [`Hub::reveal_pending`] lifts it at publication.
    pub fn set_hide_pending(&self, hide: bool) {
        self.set_hide_pending_store(HOME_STORE, hide);
    }

    /// [`Hub::set_hide_pending`] for one store's partition.
    pub fn set_hide_pending_store(&self, name: &str, hide: bool) {
        let mut state = self.state.lock().expect("hub state poisoned");
        let at = partition(&mut state, name);
        state.partitions[at].mirror.set_hide_pending(hide);
    }

    pub fn hides_pending(&self) -> bool {
        self.hides_pending_store(HOME_STORE)
    }

    /// Whether one store's partition holds the admission barrier; `false`
    /// for a store the hub does not hold (a read makes no partition).
    pub fn hides_pending_store(&self, name: &str) -> bool {
        let state = self.state.lock().expect("hub state poisoned");
        state
            .partitions
            .iter()
            .find(|partition| partition.name == name)
            .is_some_and(|partition| partition.mirror.hides_pending())
    }

    /// Lift the admission barrier once the read router is published: re-read
    /// the resident rows it shaped and fan their diffs to meta subscribers,
    /// so the mirror ends where one warmed after publication would. Returns
    /// the diffs delivered; a failed read keeps the barrier.
    pub fn reveal_pending(&self, conn: &Connection) -> Result<usize, StoreError> {
        self.reveal_pending_store(HOME_STORE, conn)
    }

    /// [`Hub::reveal_pending`] for one store's partition. A session it now
    /// publishes may become that store's to own.
    pub fn reveal_pending_store(&self, name: &str, conn: &Connection) -> Result<usize, StoreError> {
        let mut state = self.state.lock().expect("hub state poisoned");
        let state = &mut *state;
        prune_closed(state);
        let at = partition(state, name);
        let events = state.partitions[at].mirror.reveal_pending(conn)?;
        let fold = state
            .merged
            .fold(&state.partitions, events, &Dropped::default());
        Ok(self.publish_fold(state, fold))
    }

    /// The stores' record order, by name. A partition the hub does not hold
    /// yet is made empty in its place; one the list no longer names is
    /// removed as [`Hub::remove_store`] removes it. When the order moves an
    /// owner or a merged row, the change is published as any other.
    pub fn set_stores(&self, names: Vec<String>) {
        let mut state = self.state.lock().expect("hub state poisoned");
        let state = &mut *state;
        prune_closed(state);
        let mut order: Vec<String> = Vec::with_capacity(names.len());
        for name in names {
            if !order.contains(&name) {
                order.push(name);
            }
        }
        let now = state.clock;
        let gone: Vec<String> = state
            .partitions
            .iter()
            .filter(|partition| !order.contains(&partition.name))
            .map(|partition| partition.name.clone())
            .collect();
        for name in gone {
            drop_partition(state, &name, now);
        }
        let was: Vec<String> = state
            .partitions
            .iter()
            .map(|partition| partition.name.clone())
            .collect();
        let mut rest = std::mem::take(&mut state.partitions);
        for name in &order {
            let partition = match rest.iter().position(|partition| &partition.name == name) {
                Some(at) => rest.remove(at),
                None => Partition::new(name),
            };
            state.partitions.push(partition);
        }
        if was
            .iter()
            .ne(state.partitions.iter().map(|partition| &partition.name))
        {
            let fold = state.merged.refold(&state.partitions);
            self.publish_fold(state, fold);
        }
    }

    /// Take one store's partition out: every row it held is answered again
    /// from the stores that remain, or leaves. Every meta subscriber, and
    /// every subscriber of a session the store OWNED, gets one resync
    /// barrier; another store's sessions' subscribers see nothing, and no
    /// mutation is published (a meta subscriber reads its fresh snapshot).
    pub fn remove_store(&self, name: &str, now: Ms) -> RemovedStore {
        let mut state = self.state.lock().expect("hub state poisoned");
        let state = &mut *state;
        state.clock = state.clock.max(now);
        prune_closed(state);
        drop_partition(state, name, now)
    }

    /// The store that owns a session: the first in record order that holds
    /// it listed and published, else the first that holds it at all.
    pub fn owner(&self, session_id: &str) -> Option<String> {
        let state = self.state.lock().expect("hub state poisoned");
        state.merged.owner(session_id).map(str::to_owned)
    }

    /// The top-level sessions (`id == root_session_id`) a store owns.
    pub fn owned_count(&self, name: &str) -> usize {
        let state = self.state.lock().expect("hub state poisoned");
        state.merged.owned_count(name)
    }

    /// Subscribe to one session's timeline. Take the DB snapshot AFTER this
    /// returns and stamp it with the returned [`Stamp`]; mutations delivered
    /// afterwards continue from there (overlap is idempotent).
    pub fn subscribe_session(&self, session_id: &str, now: Ms) -> (Subscription, Stamp) {
        let mut state = self.state.lock().expect("hub state poisoned");
        state.clock = state.clock.max(now);
        let stamp = state.rings.stamp(session_id, now);
        let sub = register(&mut state, Topic::Session(session_id.to_string()));
        (sub, stamp)
    }

    /// Capture registration, the replay gap, and its endpoint under one lock.
    pub fn subscribe_resuming(
        &self,
        session_id: &str,
        resume: Option<Stamp>,
        now: Ms,
    ) -> (Subscription, Stamp, Option<Replay>) {
        let mut state = self.state.lock().expect("hub state poisoned");
        state.clock = state.clock.max(now);
        let stamp = state.rings.stamp(session_id, now);
        let replay = resume.map(|resume| state.rings.replay_after(session_id, resume, now));
        let sub = register(&mut state, Topic::Session(session_id.to_owned()));
        (sub, stamp, replay)
    }

    pub fn subscribe_collaboration(&self, session_id: &str) -> Subscription {
        let mut state = self.state.lock().expect("hub state poisoned");
        register(&mut state, Topic::Collaboration(session_id.to_owned()))
    }

    /// Subscribe to the metadata surface. Read the current lists via
    /// [`Hub::sessions`]/[`Hub::projects`]/[`Hub::runtimes`] after
    /// subscribing; diffs stream from there.
    pub fn subscribe_meta(&self) -> Subscription {
        let mut state = self.state.lock().expect("hub state poisoned");
        register(&mut state, Topic::Meta)
    }

    /// The sessions readers currently hold open — every live session-topic
    /// subscription's target. The cold loop re-arms the store's row-effects
    /// scope from this between passes, so only transcripts someone is
    /// actually watching pay for a mutation log during the backfill.
    pub fn watched_sessions(&self) -> BTreeSet<String> {
        let mut state = self.state.lock().expect("hub state poisoned");
        state
            .subs
            .retain(|_, entry| !entry.shared.closed.load(Ordering::SeqCst));
        state
            .subs
            .values()
            .filter_map(|entry| entry.topic.session_id().map(str::to_owned))
            .collect()
    }

    /// Clear a subscriber's resync barrier. Session topics get a fresh stamp
    /// for the replacement snapshot; the meta topic re-reads the mirror.
    pub fn resync(&self, sub: &Subscription, now: Ms) -> Option<Stamp> {
        let mut state = self.state.lock().expect("hub state poisoned");
        state.clock = state.clock.max(now);
        let entry_topic = state.subs.get(&sub.id).map(|entry| entry.topic.clone())?;
        sub.shared.queue.lock().expect("hub queue poisoned").clear();
        sub.shared.needs_resync.store(false, Ordering::SeqCst);
        match entry_topic {
            Topic::Session(session_id) => Some(state.rings.stamp(&session_id, now)),
            Topic::Meta | Topic::Collaboration(_) => None,
        }
    }

    /// Ring replay for a reconnecting client holding a previous stamp.
    pub fn replay_session(&self, session_id: &str, stamp: Stamp, now: Ms) -> Replay {
        let mut state = self.state.lock().expect("hub state poisoned");
        state.clock = state.clock.max(now);
        state.rings.replay_after(session_id, stamp, now)
    }

    /// A cold runtime became atomically readable without producing one hot
    /// mutation per historical row. Invalidate only subscribers watching its
    /// sessions so they replace their earlier (usually empty) RAM snapshot.
    /// Unwatched sessions cost nothing and will read the complete timeline on
    /// first open.
    pub fn invalidate_sessions<'a>(
        &self,
        session_ids: impl IntoIterator<Item = &'a str>,
        now: Ms,
    ) -> u64 {
        let mut state = self.state.lock().expect("hub state poisoned");
        let state = &mut *state;
        state.clock = state.clock.max(now);
        prune_closed(state);
        let mut resyncs = 0_u64;
        for session_id in session_ids {
            resyncs += renew_session(state, session_id, now);
        }
        state.totals.resyncs += resyncs;
        resyncs
    }

    /// Mirror reads — list/browse never touches the DB. Every store's
    /// sessions, each answered from its owner.
    pub fn sessions(&self) -> Vec<SessionRow> {
        let state = self.state.lock().expect("hub state poisoned");
        state.merged.sessions().cloned().collect()
    }

    pub fn session(&self, session_id: &str) -> Option<SessionRow> {
        let state = self.state.lock().expect("hub state poisoned");
        state.merged.session(session_id).cloned()
    }

    /// How many of `session_ids` the mirror holds, in any store.
    pub fn held(&self, session_ids: &[String]) -> usize {
        let state = self.state.lock().expect("hub state poisoned");
        session_ids
            .iter()
            .filter(|id| state.merged.session(id).is_some())
            .count()
    }

    /// Every session id that rolls up to one of `requested`: the requested ids
    /// themselves, every session whose root is one of them, and the direct
    /// children of a requested id that is itself a child. Walked under the
    /// mirror lock without cloning rows, because a live monitor asks this on
    /// every keystroke.
    pub fn session_scope(&self, requested: &[String]) -> Vec<String> {
        let mut scope = requested.to_vec();
        let named: HashSet<&str> = requested.iter().map(String::as_str).collect();
        let state = self.state.lock().expect("hub state poisoned");
        // The merged view visits each id once. Only the original names widen
        // the scope, so finding a child cannot bring in its children in turn.
        for session in state.merged.sessions() {
            let Some(parent) = session.parent_session_id.as_deref() else {
                continue;
            };
            if (named.contains(session.root_session_id.as_str()) || named.contains(parent))
                && !named.contains(session.id.as_str())
            {
                scope.push(session.id.clone());
            }
        }
        scope
    }

    /// Every store's projects, each with the root paths of every store.
    pub fn projects(&self) -> Vec<ProjectRow> {
        let state = self.state.lock().expect("hub state poisoned");
        state.merged.projects().cloned().collect()
    }

    /// Every store's runtimes, each enabled when any store's is.
    pub fn runtimes(&self) -> Vec<RuntimeRow> {
        let state = self.state.lock().expect("hub state poisoned");
        state.merged.runtimes().cloned().collect()
    }

    /// The artifact library revision the mirror last read (RO-35); `None`
    /// before its first pass. The meta snapshot carries it. Over several
    /// stores it is the sum of (each store's revision + 1), so any store's
    /// change and any store's removal moves it.
    pub fn library_revision(&self) -> Option<u64> {
        let state = self.state.lock().expect("hub state poisoned");
        merge::library_of(&state.partitions)
    }

    /// Absorb one drained [`Effects`] batch of the one store, `_home`: see
    /// [`Hub::absorb_store`].
    pub fn absorb(
        &self,
        conn: &Connection,
        effects: Effects,
        now: Ms,
    ) -> Result<AbsorbReport, StoreError> {
        self.absorb_store(HOME_STORE, conn, effects, now)
    }

    // @atlas step live.hub
    /// Absorb one drained [`Effects`] batch of one store, strictly after its
    /// transactions committed: refresh the store's mirror (row diffs →
    /// precise meta events of the merged view), push session-scoped
    /// mutations into rings, fan out, evict idle rings. A mutation of a
    /// session another store owns is neither ringed nor delivered.
    pub fn absorb_store(
        &self,
        name: &str,
        conn: &Connection,
        effects: Effects,
        now: Ms,
    ) -> Result<AbsorbReport, StoreError> {
        let mut report = AbsorbReport::default();
        let mut state = self.state.lock().expect("hub state poisoned");
        let state = &mut *state;
        state.clock = state.clock.max(now);
        prune_closed(state);
        let at = partition(state, name);

        if effects.overflowed {
            // Wholesale resynchronization: every ring identity dies and
            // every subscriber replaces its snapshot. The mirror rewarm
            // below still yields precise diffs against resident state.
            report.overflow_rewarm = true;
            state.rings.clear();
            for entry in state.subs.values() {
                report.resyncs += u64::from(raise_barrier(&entry.shared));
            }
        }

        let events = state.partitions[at].mirror.refresh(conn, &effects)?;
        let fold = state
            .merged
            .fold(&state.partitions, events, &Dropped::default());
        // A session this pass moved to another store: its readers take a
        // replacement snapshot before any of its traffic is delivered.
        report.resyncs += renew_moved(state, &fold.moved, now);
        let store = state.partitions[at].name.clone();

        let mut swept_sessions = BTreeSet::new();
        for mutation in effects.mutations {
            let Some(session_id) = mutation.session_scope().map(str::to_owned) else {
                continue;
            };
            if !state.merged.speaks_for(&store, &session_id) {
                continue;
            }
            if let Mutation::SessionSwept { .. } = &mutation {
                report.resyncs += renew_session(state, &session_id, now);
                swept_sessions.insert(session_id);
                continue;
            }
            let item = Arc::new(mutation);
            let stamp = state.rings.push(&session_id, item.clone());
            report.session_mutations += 1;
            for entry in state.subs.values() {
                if entry.topic.accepts(&session_id, &item) {
                    report.resyncs += u64::from(deliver(
                        &entry.shared,
                        self.config.subscriber_queue,
                        HubItem::Mutation {
                            stamp,
                            mutation: item.clone(),
                        },
                    ));
                }
            }
        }

        // A sweep already forces a replacement timeline snapshot, which now
        // includes timeline_meta. Every other affected session gets exactly
        // one lightweight marker after its row mutations for this drain.
        if !effects.overflowed {
            for session_id in effects.timeline_meta_sessions {
                if swept_sessions.contains(&session_id)
                    || !state.merged.speaks_for(&store, &session_id)
                {
                    continue;
                }
                let item = Arc::new(Mutation::TimelineMetaChanged {
                    session_id: session_id.clone(),
                });
                let stamp = state.rings.push(&session_id, item.clone());
                report.session_mutations += 1;
                for entry in state.subs.values() {
                    if let Topic::Session(topic_session) = &entry.topic
                        && topic_session == &session_id
                    {
                        report.resyncs += u64::from(deliver(
                            &entry.shared,
                            self.config.subscriber_queue,
                            HubItem::Mutation {
                                stamp,
                                mutation: item.clone(),
                            },
                        ));
                    }
                }
            }
        }

        let (delivered, resyncs) = publish_meta(state, self.config.subscriber_queue, fold.events);
        report.meta_events += delivered as u64;
        report.resyncs += resyncs;

        // Idle eviction, sparing sessions with live subscribers — their
        // readers wait passively and must not lose the ring under them.
        let keep: HashSet<String> = state
            .subs
            .values()
            .filter_map(|entry| match &entry.topic {
                Topic::Session(session_id) => Some(session_id.clone()),
                Topic::Meta | Topic::Collaboration(_) => None,
            })
            .collect();
        report.rings_evicted = state.rings.evict_idle(now, &keep) as u64;

        state.totals.session_mutations += report.session_mutations;
        state.totals.meta_events += report.meta_events;
        state.totals.resyncs += report.resyncs;
        state.totals.rings_evicted += report.rings_evicted;
        state.totals.overflow_rewarms += u64::from(report.overflow_rewarm);
        Ok(report)
    }

    /// Cumulative fan-out counters plus current subscriber/ring occupancy.
    pub fn status(&self) -> rosetta_protocol::HubStatus {
        let mut state = self.state.lock().expect("hub state poisoned");
        state
            .subs
            .retain(|_, entry| !entry.shared.closed.load(Ordering::SeqCst));
        let mut status = state.totals.clone();
        status.subscribers = state.subs.len() as u64;
        status.rings = state.rings.len() as u64;
        status
    }

    /// Resync the readers of every session a fold moved to another store,
    /// then fan its merged diffs to meta subscribers. Returns the diffs.
    fn publish_fold(&self, state: &mut HubState, fold: Fold) -> usize {
        let now = state.clock;
        let moved = renew_moved(state, &fold.moved, now);
        let (delivered, resyncs) = publish_meta(state, self.config.subscriber_queue, fold.events);
        state.totals.meta_events += delivered as u64;
        state.totals.resyncs += moved + resyncs;
        delivered
    }
}

/// [`Hub::remove_store`] under the lock.
fn drop_partition(state: &mut HubState, name: &str, now: Ms) -> RemovedStore {
    let Some(at) = state
        .partitions
        .iter()
        .position(|partition| partition.name == name)
    else {
        return RemovedStore::default();
    };
    let removed = state.partitions.remove(at);
    let removal = state.merged.remove(&state.partitions, &removed);
    let mut resyncs = 0_u64;
    for entry in state.subs.values() {
        if entry.topic == Topic::Meta {
            resyncs += u64::from(raise_barrier(&entry.shared));
        }
    }
    for session_id in &removal.owned {
        resyncs += renew_session(state, session_id, now);
    }
    state.totals.resyncs += resyncs;
    RemovedStore {
        sessions: removal.sessions,
        projects: removal.projects,
        runtimes: removal.runtimes,
        resyncs,
    }
}

/// The partition of store `name`, made at the end of the order when the hub
/// does not hold it yet.
fn partition(state: &mut HubState, name: &str) -> usize {
    match state
        .partitions
        .iter()
        .position(|partition| partition.name == name)
    {
        Some(at) => at,
        None => {
            state.partitions.push(Partition::new(name));
            state.partitions.len() - 1
        }
    }
}

fn prune_closed(state: &mut HubState) {
    state
        .subs
        .retain(|_, entry| !entry.shared.closed.load(Ordering::SeqCst));
}

/// Void a session's ring and raise one barrier on each of its readers, so
/// they take a replacement snapshot. Returns the barriers newly raised.
fn renew_session(state: &mut HubState, session_id: &str, now: Ms) -> u64 {
    state.rings.invalidate(session_id, now);
    let mut resyncs = 0_u64;
    for entry in state.subs.values() {
        if entry.topic.session_id() == Some(session_id) {
            resyncs += u64::from(raise_barrier(&entry.shared));
        }
    }
    resyncs
}

fn renew_moved(state: &mut HubState, moved: &[String], now: Ms) -> u64 {
    moved
        .iter()
        .map(|session_id| renew_session(state, session_id, now))
        .sum()
}

fn register(state: &mut HubState, topic: Topic) -> Subscription {
    let id = state.next_sub_id;
    state.next_sub_id += 1;
    let shared = Arc::new(SubShared {
        queue: Mutex::new(VecDeque::new()),
        ready: Condvar::new(),
        async_ready: tokio::sync::Notify::new(),
        needs_resync: AtomicBool::new(false),
        closed: AtomicBool::new(false),
    });
    state.subs.insert(
        id,
        SubEntry {
            topic,
            shared: shared.clone(),
        },
    );
    Subscription { id, shared }
}

/// Fan mirror diffs to every meta subscriber — the one delivery path for the
/// metadata topic, whether the diffs came from a whole-surface warm or from
/// the named rows an effects drain touched. Returns (delivered, resyncs).
fn publish_meta(state: &HubState, capacity: usize, events: Vec<Mutation>) -> (usize, u64) {
    let delivered = events.len();
    let mut resyncs = 0_u64;
    for event in events {
        let item = Arc::new(event);
        for entry in state.subs.values() {
            if entry.topic == Topic::Meta {
                resyncs += u64::from(deliver(
                    &entry.shared,
                    capacity,
                    HubItem::Mutation {
                        stamp: None,
                        mutation: item.clone(),
                    },
                ));
            }
        }
    }
    (delivered, resyncs)
}

/// Queue one item unless the subscriber is barred; a full queue trips the
/// barrier instead. Returns whether a barrier was (newly) raised.
fn deliver(shared: &SubShared, capacity: usize, item: HubItem) -> bool {
    if shared.closed.load(Ordering::SeqCst) || shared.needs_resync.load(Ordering::SeqCst) {
        return false;
    }
    let mut queue = shared.queue.lock().expect("hub queue poisoned");
    if queue.len() >= capacity {
        drop(queue);
        return raise_barrier(shared);
    }
    queue.push_back(item);
    shared.ready.notify_all();
    shared.async_ready.notify_one();
    false
}

/// Stop delivery and leave exactly one [`HubItem::Resync`] in the queue.
fn raise_barrier(shared: &SubShared) -> bool {
    if shared.closed.load(Ordering::SeqCst) || shared.needs_resync.swap(true, Ordering::SeqCst) {
        return false;
    }
    let mut queue = shared.queue.lock().expect("hub queue poisoned");
    queue.clear();
    queue.push_back(HubItem::Resync);
    shared.ready.notify_all();
    shared.async_ready.notify_one();
    true
}
