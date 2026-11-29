// The conversation view's feed: what the view holds of a chain of sessions,
// read by turns, and what it reads next. A state machine with no React and no
// DOM (as the video source is): the leases and the timers are handed in, so a
// test drives it with fakes, and the view only draws what it says.
//
// - The chain's LAST session subscribes to its turns. Its first snapshot opens
//   the view at the end, with the session's outline. Earlier sessions are read,
//   never subscribed, as the reader reaches them (near the top of what is held).
// - Bodies are read in pages of 20 turns, for the turns in view and 20 on
//   either side (in reach). At most 400 bodies and 8 MiB of reply text are
//   held: the farthest from the view go first, never a turn in reach, the
//   chain's newest 20, a turn the view keeps (a run open in it) or a turn still
//   at work. What is in reach is held whole even when it alone passes the
//   bound: a body let go there would be read again at once. Outlines are kept.
// - At most three sessions are open at once: the newest always, and the two
//   nearest the view. Every open is followed by exactly one close. The leases
//   are the view's ONE set, which the parts of each turn read through too, so a
//   session is opened once for both.
// - A reset or a dropped socket keeps everything held and says `catching-up`
//   until the fresh outline lands; then it reconciles by key: a turn whose key
//   is gone is dropped, the rest are read again as the reader reaches them.
// - A session that answers `not_found` drops nothing (`catching-up` when it is
//   the chain's last). It is asked again on a backoff, 1 s doubling to 30 s,
//   and at once whenever the chain changes.
// - A client without the turn reads, or its "turns unsupported" error, is
//   `unavailable` (unsupported); a refused open is `unavailable` (refused), with
//   the port's own message.
// - A credential the daemon refuses (a 401 on a read) closes the session and
//   opens it again through the port, which a host answers with a fresh one;
//   what is held stays, and the new client reads after the backoff. The
//   subscription says such a refusal on its own outline read only as an
//   `internal` error, so after one the session's own outline read asks.
import type { ApiError, ConversationTurn, SubscriptionStatus, TurnMark, TurnOutline, TurnPage } from "@vibefield/rosetta-protocol";
import type { SessionLease, SessionLeases } from "../lib/session-leases";
import {
  attempt,
  codeOf,
  hasTurnReads,
  isAbort,
  isRefusedCredential,
  latestOf,
  markOfTurn,
  messageOf,
  replyBytesOf,
  sameLatest,
  sameStructure,
} from "./feed-reads";
import { isTurnsUnsupported } from "./ports";
import type { ConversationLatest, ConversationSessionClient, ConversationUnavailable, TurnsSubscriptionHandlers } from "./ports";

/** The feed's bounds and pace. */
export const CONVERSATION_FEED_LIMITS = Object.freeze({
  /** Turns per read, and per snapshot. */
  page: 20,
  /** Turns read on either side of the ones in view. */
  around: 20,
  bodies: 400,
  replyBytes: 8 * 1024 * 1024,
  /** Sessions open at once: the newest and the two nearest the view. */
  sessions: 3,
  /** The chain's newest turns, never let go. */
  newest: 20,
  retryFirstMs: 1_000,
  retryMostMs: 30_000,
});

const LIMITS = CONVERSATION_FEED_LIMITS;

/** A turn by its session and key. */
export interface ConversationTurnAt { readonly sessionId: string; readonly turnKey: string }

/** The turn rows the reader sees (or is about to): the first and the last.
 * When only other rows are in view, the view gives the nearest turn rows
 * (`viewportOfRows`); null only when the rows hold no turn at all, which reads
 * as the top of what is held. */
export interface ConversationFeedViewport { readonly first: ConversationTurnAt | null; readonly last: ConversationTurnAt | null }

/** The view as a whole, by its root's `data-conv-state`. */
export type ConversationFeedPhase = "reading" | "ready" | "catching-up" | "unavailable";

/** How one session of the chain stands. `missing` answered not_found and
 * `withheld` holds turns that are not public yet: both are asked again on the
 * backoff, and keep what they held. */
export type ConversationFeedSessionStatus = "reading" | "ready" | "catching-up" | "missing" | "withheld" | "unavailable";

export interface ConversationFeedSession {
  readonly sessionId: string;
  /** The session's outline, oldest first; empty until it is read. The same
   * array while no turn is added or removed and no turn's time moves, so rows
   * made from it need not be made again when a turn's body changes. */
  readonly turns: readonly TurnMark[];
  /** The outline (or the first snapshot's turns) is held. */
  readonly held: boolean;
  readonly status: ConversationFeedSessionStatus;
  readonly unavailable: ConversationUnavailable | null;
}

export interface ConversationFeedState {
  readonly phase: ConversationFeedPhase;
  /** Why the chain's last session cannot be read; null unless `unavailable`. */
  readonly unavailable: ConversationUnavailable | null;
  /** The sessions the rows are made from: the earliest the reader reached to
   * the chain's last, oldest first. The same array until one of them changes
   * its outline or its status, or the reader reaches another. */
  readonly sessions: readonly ConversationFeedSession[];
  /** The chain's newest turn, when its body is held. */
  readonly latest: ConversationLatest | null;
  /** Every session of the chain is reached and read: nothing lies above. */
  readonly atTop: boolean;
  /** Bumps on every change, a body's included. */
  readonly version: number;
}

/** A clock a test can drive. */
export interface ConversationFeedTimers {
  set(run: () => void, ms: number): unknown;
  clear(handle: unknown): void;
}

export interface ConversationFeedOptions {
  /** The view's one lease set over its session port. */
  readonly sessions: SessionLeases<ConversationSessionClient>;
  readonly timers?: ConversationFeedTimers;
}

export interface ConversationFeed {
  state(): ConversationFeedState;
  /** Called after every change. Answers the way to stop listening. */
  subscribe(listener: () => void): () => void;
  /** A held turn's body; the same object until the turn changes. */
  body(sessionId: string, turnKey: string): ConversationTurn | null;
  /** The chain to read, oldest first. The same ids again change nothing. */
  setChain(chain: readonly string[]): void;
  /** What the reader sees now: bodies around it are read, earlier sessions
   * reached, the farthest let go. */
  setViewport(viewport: ConversationFeedViewport): void;
  /** The view holds this turn (a run is open in it): it is never let go until
   * the answer is called. */
  keep(sessionId: string, turnKey: string): () => void;
  /** Reach a turn, by its key or by an ordinal inside it: its session's
   * outline is read (and every session's between it and the newest), and
   * the bodies around it after. Answers the turn, or null when it is not in
   * the chain. */
  locate(target: ConversationTurnAt | { readonly sessionId: string; readonly ordinal: number }): Promise<ConversationTurnAt | null>;
  /** What is held now: for tests and the bench. */
  held(): { readonly bodies: number; readonly replyBytes: number; readonly open: readonly string[] };
  /** Let everything go: reads aborted, the subscription closed, every
   * session closed. */
  dispose(): void;
}

const DEFAULT_TIMERS: ConversationFeedTimers = {
  set: (run, ms) => setTimeout(run, ms),
  clear: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>),
};

interface Session {
  readonly id: string;
  /** The outline last read; null until one is. */
  outline: TurnOutline | null;
  /** The turns as last read or heard, oldest first (an outline, the first
   * snapshot's turns, or either grown by a turn heard live). */
  marks: readonly TurnMark[];
  /** A turn heard live since the outline, by key: its range and state now. */
  heard: Map<string, TurnMark>;
  index: Map<string, number>;
  bodies: Map<string, ConversationTurn>;
  /** The watermark each body was read under. A body under another than the
   * outline's is held and drawn, and read again when it is in reach. */
  readUnder: Map<string, string>;
  bytes: Map<string, number>;
  /** Keys a page read is out for. */
  inflight: Set<string>;
  reads: Set<AbortController>;
  outlineRead: AbortController | null;
  /** The outline read that asks whether the credential is still honoured. */
  probe: AbortController | null;
  /** The watermark of the newest snapshot the subscription sent. */
  watermark: string | null;
  needOutline: boolean;
  catchingUp: boolean;
  /** The subscription is up (live, or it sent a snapshot), so a later status
   * that is not live is a dropped socket or a resync. */
  connected: boolean;
  missing: boolean;
  withheld: boolean;
  unavailable: ConversationUnavailable | null;
  lastError: string | null;
  mismatches: number;
  lease: SessionLease<ConversationSessionClient> | null;
  client: ConversationSessionClient | null;
  subscription: { close(): void } | null;
  token: object | null;
  retry: unknown;
  backoff: number;
  view: ConversationFeedSession | null;
}

function newSession(id: string): Session {
  return {
    id, outline: null, marks: [], heard: new Map(), index: new Map(), bodies: new Map(), readUnder: new Map(),
    bytes: new Map(), inflight: new Set(), reads: new Set(), outlineRead: null, probe: null, watermark: null, needOutline: false,
    catchingUp: false, connected: false, missing: false, withheld: false, unavailable: null, lastError: null, mismatches: 0,
    lease: null, client: null, subscription: null, token: null, retry: null,
    backoff: LIMITS.retryFirstMs, view: null,
  };
}

const keyOf = (sessionId: string, turnKey: string) => `${sessionId}\u0000${turnKey}`;

/* ── the feed ────────────────────────────────────────────────────────────── */

export function createConversationFeed(options: ConversationFeedOptions): ConversationFeed {
  const leases = options.sessions;
  const timers = options.timers ?? DEFAULT_TIMERS;
  const listeners = new Set<() => void>();
  const records = new Map<string, Session>();
  const kept = new Map<string, number>();
  const waiters = new Set<() => boolean>();
  let chain: readonly string[] = [];
  /** The index in the chain of the earliest session the reader reached. */
  let reach = 0;
  let viewport: ConversationFeedViewport | null = null;
  let focus: ConversationTurnAt | null = null;
  let disposed = false;
  let pumping = false;
  let again = false;
  let dirty = true;
  let version = 0;
  let totalBodies = 0;
  let totalBytes = 0;
  let current: ConversationFeedState = Object.freeze({
    phase: "reading", unavailable: null, sessions: Object.freeze([]), latest: null, atTop: false, version: 0,
  });

  const changed = () => {
    dirty = true;
  };
  const last = (): Session | null => {
    const id = chain[chain.length - 1];
    return id === undefined ? null : records.get(id) ?? null;
  };
  const reached = (): Session[] => chain.slice(reach).map((id) => records.get(id)!);
  const settled = (rec: Session) => rec.marks.length > 0 || rec.outline !== null || rec.missing || rec.withheld || rec.unavailable !== null;
  const leased = () => [...records.values()].filter((rec) => rec.lease !== null);
  const busy = (rec: Session) => rec.reads.size > 0 || rec.outlineRead !== null;

  /* bodies */

  function store(rec: Session, turn: ConversationTurn, watermark: string | null): void {
    const had = rec.bodies.has(turn.key);
    if (had) totalBytes -= rec.bytes.get(turn.key) ?? 0;
    else totalBodies += 1;
    const bytes = replyBytesOf(turn);
    rec.bodies.set(turn.key, turn);
    rec.bytes.set(turn.key, bytes);
    if (watermark === null) rec.readUnder.delete(turn.key);
    else rec.readUnder.set(turn.key, watermark);
    totalBytes += bytes;
    changed();
  }

  function drop(rec: Session, turnKey: string): void {
    if (!rec.bodies.has(turnKey)) return;
    totalBodies -= 1;
    totalBytes -= rec.bytes.get(turnKey) ?? 0;
    rec.bodies.delete(turnKey);
    rec.bytes.delete(turnKey);
    rec.readUnder.delete(turnKey);
    changed();
  }

  /** A turn's range and state as last heard: live, else the outline's, else
   * the mark the rows were made from. */
  const rangeOf = (rec: Session, i: number): TurnMark => {
    const mark = rec.marks[i]!;
    const outlined = rec.outline?.turns[i];
    return rec.heard.get(mark.key) ?? (outlined?.key === mark.key ? outlined : mark);
  };

  const fresh = (rec: Session, turnKey: string) =>
    rec.bodies.has(turnKey) && rec.outline !== null && rec.readUnder.get(turnKey) === rec.outline.watermark;

  /* marks */

  function setMarks(rec: Session, marks: readonly TurnMark[]): void {
    rec.marks = marks;
    rec.index = new Map(marks.map((mark, i) => [mark.key, i]));
    for (const key of [...rec.bodies.keys()]) if (!rec.index.has(key)) drop(rec, key);
    changed();
  }

  /** A turn heard live: its mark is grown into the list when its key is new. */
  function hear(rec: Session, turn: ConversationTurn): void {
    const mark = markOfTurn(turn);
    const at = rec.index.get(turn.key);
    if (at === undefined) {
      const marks = [...rec.marks];
      let i = marks.length;
      while (i > 0 && marks[i - 1]!.first_ordinal > mark.first_ordinal) i -= 1;
      marks.splice(i, 0, mark);
      if (i < rec.marks.length) {
        setMarks(rec, marks);
        return;
      }
      // At the end, as a turn arrives: no key moves and none goes, so the
      // index grows by the one key instead of being made again over every turn.
      rec.marks = marks;
      rec.index.set(mark.key, i);
      changed();
      return;
    }
    if (rec.marks[at]!.first_at !== mark.first_at) {
      const marks = [...rec.marks];
      marks[at] = mark;
      setMarks(rec, marks);
      return;
    }
    rec.heard.set(turn.key, mark);
  }

  function applyOutline(rec: Session, outline: TurnOutline): void {
    rec.needOutline = false;
    rec.missing = false;
    if (outline.withheld && outline.turns.length === 0) {
      rec.withheld = true;
      if (rec.outline === null) rec.outline = outline;
      scheduleRetry(rec);
      changed();
      return;
    }
    rec.withheld = false;
    rec.outline = outline;
    rec.heard.clear();
    rec.catchingUp = false;
    rec.backoff = LIMITS.retryFirstMs;
    rec.lastError = null;
    // The same turns keep the array the rows were made from; a turn's range
    // and state now are the outline's (`rangeOf`).
    if (!sameStructure(rec.marks, outline.turns)) setMarks(rec, outline.turns);
    changed();
  }

  /* sessions: leases, the subscription, retries */

  function release(rec: Session): void {
    const lease = rec.lease;
    rec.lease = null;
    rec.client = null;
    lease?.release();
  }

  function unsubscribe(rec: Session): void {
    rec.token = null;
    const subscription = rec.subscription;
    rec.subscription = null;
    subscription?.close();
  }

  function abortReads(rec: Session): void {
    for (const controller of rec.reads) controller.abort();
    rec.reads.clear();
    rec.inflight.clear();
    rec.outlineRead?.abort();
    rec.outlineRead = null;
    rec.probe?.abort();
    rec.probe = null;
  }

  function closeSession(rec: Session): void {
    unsubscribe(rec);
    abortReads(rec);
    if (rec.retry !== null) timers.clear(rec.retry);
    rec.retry = null;
    release(rec);
    for (const key of [...rec.bodies.keys()]) drop(rec, key);
  }

  function makeUnavailable(rec: Session, reason: ConversationUnavailable): void {
    rec.unavailable = reason;
    unsubscribe(rec);
    abortReads(rec);
    if (rec.retry !== null) timers.clear(rec.retry);
    rec.retry = null;
    release(rec);
    changed();
  }

  /** A credential the daemon refused: close the session, keep what is held,
   * and open it again through the port (a host answers with a fresh one). Its
   * reads wait for the backoff, so a port that keeps answering a refused one
   * is asked again only that often. */
  function reopen(rec: Session): void {
    unsubscribe(rec);
    abortReads(rec);
    release(rec);
    rec.connected = false;
    if (rec.marks.length > 0 || rec.outline !== null) rec.catchingUp = true;
    scheduleRetry(rec);
    changed();
  }

  /** The subscription said an error it reads on after. A refused credential is
   * one it says only by its words, so the session's own read asks. */
  function probe(rec: Session): void {
    const client = rec.client;
    if (client === null || rec.probe !== null) return;
    const controller = new AbortController();
    rec.probe = controller;
    attempt(() => client.turnOutline(rec.id, controller.signal)).then(
      () => {
        if (rec.probe === controller) rec.probe = null;
      },
      (error: unknown) => {
        if (rec.probe !== controller || disposed) return;
        rec.probe = null;
        if (!isRefusedCredential(error)) return;
        reopen(rec);
        pump();
      },
    );
  }

  function scheduleRetry(rec: Session): void {
    if (rec.retry !== null || disposed) return;
    const delay = rec.backoff;
    rec.backoff = Math.min(LIMITS.retryMostMs, rec.backoff * 2);
    rec.retry = timers.set(() => {
      rec.retry = null;
      if (disposed || records.get(rec.id) !== rec) return;
      retryNow(rec);
      pump();
    }, delay);
  }

  /** Ask a session again: its subscription anew when it is the chain's last
   * and answered not_found, its outline otherwise. */
  function retryNow(rec: Session): void {
    if (rec.retry !== null) timers.clear(rec.retry);
    rec.retry = null;
    rec.mismatches = 0;
    if (rec === last() && rec.missing) {
      unsubscribe(rec);
      return;
    }
    if (rec !== last() || rec.outline !== null || rec.withheld) rec.needOutline = true;
  }

  /** A read went wrong: what it says decides what follows. */
  function failed(rec: Session, error: unknown): void {
    if (isAbort(error)) return;
    if (isTurnsUnsupported(error)) {
      makeUnavailable(rec, { kind: "unsupported" });
      return;
    }
    if (isRefusedCredential(error)) {
      rec.lastError = messageOf(error);
      reopen(rec);
      return;
    }
    const code = codeOf(error);
    if (code === "cursor_expired") {
      rec.mismatches += 1;
      rec.needOutline = true;
      changed();
      return;
    }
    if (code === "not_found") {
      rec.missing = true;
      if (rec === last()) unsubscribe(rec);
    } else rec.lastError = messageOf(error);
    scheduleRetry(rec);
    changed();
  }

  /** The session's lease, taken when the bound allows; true once its client
   * answered. */
  function leaseOf(rec: Session, may: boolean): boolean {
    if (rec.unavailable !== null) return false;
    if (rec.lease === null) {
      if (!may || leased().length >= LIMITS.sessions) return false;
      const lease = leases.acquire(rec.id);
      rec.lease = lease;
      const adopt = (client: ConversationSessionClient) => {
        if (hasTurnReads(client)) rec.client = client;
        else makeUnavailable(rec, { kind: "unsupported" });
      };
      if (lease.client !== null) adopt(lease.client);
      else {
        lease.ready.then(
          (client) => {
            if (disposed || rec.lease !== lease) return;
            adopt(client);
            changed();
            pump();
          },
          (error: unknown) => {
            if (disposed || rec.lease !== lease) return;
            makeUnavailable(rec, isTurnsUnsupported(error) ? { kind: "unsupported" } : { kind: "refused", message: messageOf(error) });
            pump();
          },
        );
      }
    }
    return rec.client !== null;
  }

  function subscribe(rec: Session): void {
    const client = rec.client;
    if (client === null || rec.subscription !== null || rec.retry !== null || rec.unavailable !== null) return;
    const token = {};
    rec.token = token;
    const live = () => rec.token === token && !disposed;
    const handlers: TurnsSubscriptionHandlers = {
      onSnapshot(s) {
        if (!live()) return;
        snapshotted(rec, s);
        pump();
      },
      onTurn(turn) {
        if (!live() || (rec.marks.length === 0 && rec.outline === null)) return;
        hear(rec, turn);
        store(rec, turn, rec.watermark);
        pump();
      },
      onReset() {
        if (!live()) return;
        rec.catchingUp = true;
        changed();
        pump();
      },
      onStatus(status: SubscriptionStatus) {
        if (!live()) return;
        statused(rec, status);
        pump();
      },
      onError(error: ApiError | Error) {
        if (!live()) return;
        if (isTurnsUnsupported(error)) makeUnavailable(rec, { kind: "unsupported" });
        else if (codeOf(error) === "not_found") failed(rec, error);
        else {
          rec.lastError = messageOf(error);
          if (codeOf(error) === "internal") probe(rec);
        }
        changed();
        pump();
      },
    };
    try {
      const subscription = client.subscribeTurns(rec.id, handlers, { limit: LIMITS.page, outline: true });
      if (rec.token === token) rec.subscription = subscription;
      else subscription.close();
    } catch (error) {
      rec.token = null;
      failed(rec, error);
    }
  }

  function snapshotted(rec: Session, s: Parameters<NonNullable<TurnsSubscriptionHandlers["onSnapshot"]>>[0]): void {
    rec.watermark = s.watermark;
    rec.missing = false;
    rec.connected = true;
    if (s.outline !== null) applyOutline(rec, s.outline);
    else {
      if (rec.outline === null || rec.outline.watermark !== s.watermark) rec.needOutline = true;
      // Nothing read yet: the snapshot's turns stand for the outline, so the
      // view opens at the end before the outline lands.
      if (rec.outline === null && rec.marks.length === 0) setMarks(rec, s.turns.map(markOfTurn));
    }
    for (const turn of s.turns) {
      if (!rec.index.has(turn.key)) hear(rec, turn);
      store(rec, turn, s.watermark);
    }
    rec.backoff = LIMITS.retryFirstMs;
    changed();
  }

  function statused(rec: Session, status: SubscriptionStatus): void {
    if (status === "live") {
      rec.connected = true;
      return;
    }
    if (status === "closed") {
      makeUnavailable(rec, { kind: "closed", message: rec.lastError ?? "The session's turns stopped" });
      return;
    }
    if (rec.connected) {
      // The socket dropped, or the session is read again: keep everything,
      // and read the outline again once it is back (unless a snapshot brings it).
      rec.connected = false;
      rec.catchingUp = true;
      rec.needOutline = true;
      changed();
    }
  }

  function readOutline(rec: Session): void {
    const client = rec.client;
    if (client === null || rec.outlineRead !== null || rec.retry !== null) return;
    const controller = new AbortController();
    rec.outlineRead = controller;
    rec.needOutline = false;
    attempt(() => client.turnOutline(rec.id, controller.signal)).then(
      (outline) => {
        if (rec.outlineRead !== controller || disposed) return;
        rec.outlineRead = null;
        applyOutline(rec, outline);
        pump();
      },
      (error: unknown) => {
        if (rec.outlineRead !== controller || disposed) return;
        rec.outlineRead = null;
        failed(rec, error);
        pump();
      },
    );
    changed();
  }

  /** One page: the 20 turns at and below `high`, under the outline's watermark. */
  function readPage(rec: Session, high: number): void {
    const client = rec.client;
    const outline = rec.outline;
    if (client === null || outline === null) return;
    const watermark = outline.watermark;
    const before = rec.marks[high + 1]?.first_ordinal;
    const keys = rec.marks.slice(Math.max(0, high - LIMITS.page + 1), high + 1).map((mark) => mark.key);
    for (const key of keys) rec.inflight.add(key);
    const controller = new AbortController();
    rec.reads.add(controller);
    const ask = before === undefined ? { limit: LIMITS.page, watermark } : { limit: LIMITS.page, before, watermark };
    const settle = () => {
      if (!rec.reads.delete(controller)) return false;
      for (const key of keys) rec.inflight.delete(key);
      return !disposed && records.get(rec.id) === rec;
    };
    attempt<TurnPage>(() => client.turns(rec.id, ask, controller.signal)).then(
      (page) => {
        if (!settle()) return;
        if (page.watermark !== watermark || rec.outline?.watermark !== watermark) {
          // Read under another generation than the outline's: drop the page
          // and read the outline again (it is behind, or the page is).
          if (page.watermark !== watermark && rec.outline?.watermark === watermark) {
            rec.mismatches += 1;
            rec.needOutline = true;
          }
          changed();
          pump();
          return;
        }
        rec.mismatches = 0;
        for (const turn of page.turns) if (rec.index.has(turn.key) && !fresh(rec, turn.key)) store(rec, turn, watermark);
        pump();
      },
      (error: unknown) => {
        if (!settle()) return;
        // A page asked under a watermark the outline has since left is simply
        // asked again under the new one.
        if (codeOf(error) !== "cursor_expired" || rec.outline?.watermark === watermark) failed(rec, error);
        pump();
      },
    );
  }

  /* where the reader is */

  /** The turns to hold bodies for, by chain position over the reached
   * sessions; `first` is the first turn in view, null when none is. */
  interface Window { lo: number; hi: number; total: number; first: number | null; offsets: Map<string, number> }

  function windowOf(): Window {
    const offsets = new Map<string, number>();
    let total = 0;
    for (const rec of reached()) {
      offsets.set(rec.id, total);
      total += rec.marks.length;
    }
    const position = (at: ConversationTurnAt | null): number | null => {
      if (at === null) return null;
      const offset = offsets.get(at.sessionId);
      const index = records.get(at.sessionId)?.index.get(at.turnKey);
      return offset === undefined || index === undefined ? null : offset + index;
    };
    const firstAt = position(focus ?? viewport?.first ?? null);
    const lastAt = position(focus ?? viewport?.last ?? null);
    // Before the view says what it shows, the newest page alone: the first
    // snapshot holds it, and nothing more is read until the reader is seen.
    if (viewport === null && focus === null) return { lo: Math.max(0, total - LIMITS.page), hi: total - 1, total, first: null, offsets };
    let lo = firstAt ?? lastAt;
    let hi = lastAt ?? firstAt;
    if (lo === null || hi === null) {
      // No turn in the rows: the reader is at the top of what is held.
      lo = 0;
      hi = Math.min(total - 1, LIMITS.page - 1);
    }
    if (hi < lo) [lo, hi] = [hi, lo];
    return { lo: Math.max(0, lo - LIMITS.around), hi: Math.min(total - 1, hi + LIMITS.around), total, first: firstAt, offsets };
  }

  /** How far a session lies from the window, in turns: 0 when it overlaps. */
  function distance(rec: Session, w: Window): number {
    const start = w.offsets.get(rec.id);
    if (start === undefined) return Number.POSITIVE_INFINITY;
    const end = start + Math.max(0, rec.marks.length - 1);
    if (end < w.lo) return w.lo - end;
    if (start > w.hi) return start - w.hi;
    return 0;
  }

  function maybeReach(): void {
    if (reach === 0 || (viewport === null && focus === null)) return;
    for (const rec of reached()) if (!settled(rec) && rec.unavailable === null) return;
    // Near the top of what is held: within a page of its first turn, or no
    // turn held at all.
    const first = windowOf().first;
    if (first !== null && first >= LIMITS.page) return;
    reach -= 1;
    again = true;
    changed();
  }

  function evict(w: Window): void {
    if (totalBodies <= LIMITS.bodies && totalBytes <= LIMITS.replyBytes) return;
    const candidates: { rec: Session; key: string; far: number }[] = [];
    for (const rec of records.values()) {
      const offset = w.offsets.get(rec.id);
      for (const [key, body] of rec.bodies) {
        const index = rec.index.get(key);
        const position = offset === undefined || index === undefined ? null : offset + index;
        if (position !== null && position >= w.total - LIMITS.newest) continue;
        if ((kept.get(keyOf(rec.id, key)) ?? 0) > 0) continue;
        if (body.outcome.state === "open" || body.running > 0) continue;
        const far = position === null ? Number.POSITIVE_INFINITY : position < w.lo ? w.lo - position : position > w.hi ? position - w.hi : 0;
        // In reach: the next step would read it again and let another go, so a
        // still reader would see reads without end.
        if (far === 0) continue;
        candidates.push({ rec, key, far });
      }
    }
    candidates.sort((a, b) => b.far - a.far);
    for (const { rec, key } of candidates) {
      if (totalBodies <= LIMITS.bodies && totalBytes <= LIMITS.replyBytes) break;
      drop(rec, key);
    }
  }

  /** Read what the window needs, within the bounds. */
  function step(): void {
    const newest = last();
    if (newest === null) return;
    maybeReach();
    const w = windowOf();
    // Who may hold a session open: the newest, and the two nearest the view.
    const earlier = reached()
      .filter((rec) => rec !== newest && rec.unavailable === null)
      .sort((a, b) => distance(a, w) - distance(b, w));
    const allowed = new Set([newest.id, ...earlier.slice(0, LIMITS.sessions - 1).map((rec) => rec.id)]);
    for (const rec of leased()) if (!allowed.has(rec.id) && !busy(rec) && rec.subscription === null) release(rec);

    if (leaseOf(newest, true)) {
      subscribe(newest);
      if (newest.needOutline && newest.subscription !== null && newest.connected) readOutline(newest);
    }
    for (const rec of earlier) {
      if (rec.retry !== null || !(rec.outline === null || rec.needOutline)) continue;
      if (leaseOf(rec, allowed.has(rec.id))) readOutline(rec);
    }
    for (const rec of [newest, ...earlier]) {
      if (rec.unavailable !== null || rec.outline === null || rec.needOutline || rec.outlineRead !== null) continue;
      if (rec.retry !== null || rec.mismatches >= 3 || rec.marks.length === 0) continue;
      const offset = w.offsets.get(rec.id);
      if (offset === undefined) continue;
      const from = Math.max(0, w.lo - offset);
      const to = Math.min(rec.marks.length - 1, w.hi - offset);
      for (let i = to; i >= from; ) {
        const key = rec.marks[i]!.key;
        if (fresh(rec, key) || rec.inflight.has(key)) {
          i -= 1;
          continue;
        }
        if (!leaseOf(rec, allowed.has(rec.id))) break;
        // The page reaches up over the unread turns just above it, so it
        // ends where the held ones begin and reads none of them again.
        let high = i;
        while (high + 1 < rec.marks.length && high + 1 < i + LIMITS.page) {
          const above = rec.marks[high + 1]!.key;
          if (fresh(rec, above) || rec.inflight.has(above)) break;
          high += 1;
        }
        readPage(rec, high);
        i = high - LIMITS.page;
      }
    }
    evict(w);
  }

  function pump(): void {
    if (disposed) return;
    if (pumping) {
      again = true;
      return;
    }
    pumping = true;
    try {
      do {
        again = false;
        step();
      } while (again && !disposed);
    } finally {
      pumping = false;
    }
    emit();
  }

  /* what the view reads */

  function sessionView(rec: Session): ConversationFeedSession {
    const held = rec.outline !== null || rec.marks.length > 0;
    const status: ConversationFeedSessionStatus = rec.unavailable !== null ? "unavailable"
      : rec.missing ? "missing"
      : rec.withheld ? "withheld"
      : rec.catchingUp ? "catching-up"
      : held ? "ready" : "reading";
    const view = rec.view;
    if (view !== null && view.turns === rec.marks && view.held === held && view.status === status && view.unavailable === rec.unavailable) {
      return view;
    }
    rec.view = Object.freeze({ sessionId: rec.id, turns: rec.marks, held, status, unavailable: rec.unavailable });
    return rec.view;
  }

  function phaseOf(rec: Session | null): ConversationFeedPhase {
    if (rec === null) return "ready";
    if (rec.unavailable !== null) return "unavailable";
    const held = rec.marks.length > 0 || rec.outline !== null;
    if (rec.missing) return "catching-up";
    if (rec.catchingUp || rec.withheld) return held && !(rec.withheld && rec.marks.length === 0) ? "catching-up" : "reading";
    return held ? "ready" : "reading";
  }

  function latestNow(): ConversationLatest | null {
    const sessions = reached();
    for (let s = sessions.length - 1; s >= 0; s -= 1) {
      const rec = sessions[s]!;
      const mark = rec.marks[rec.marks.length - 1];
      if (mark === undefined) {
        if (!settled(rec) || rec.missing) return null;
        continue;
      }
      const body = rec.bodies.get(mark.key);
      return body === undefined ? null : latestOf(rec.id, body);
    }
    return null;
  }

  function emit(): void {
    if (!dirty || disposed) return;
    dirty = false;
    const newest = last();
    const views = reached().map(sessionView);
    const sessions = views.length === current.sessions.length && views.every((view, i) => view === current.sessions[i])
      ? current.sessions
      : Object.freeze(views);
    const latest = latestNow();
    const atTop = reach === 0 && reached().every((rec) => settled(rec));
    version += 1;
    current = Object.freeze({
      phase: phaseOf(newest),
      unavailable: newest?.unavailable ?? null,
      sessions,
      latest: sameLatest(latest, current.latest) ? current.latest : latest,
      atTop,
      version,
    });
    for (const waiter of [...waiters]) if (waiter()) waiters.delete(waiter);
    for (const listener of [...listeners]) listener();
  }

  return {
    state: () => current,
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    body(sessionId, turnKey) {
      return records.get(sessionId)?.bodies.get(turnKey) ?? null;
    },
    setChain(next) {
      if (disposed) return;
      const ids = [...new Set(next)];
      if (ids.length === chain.length && ids.every((id, i) => id === chain[i])) return;
      const before = chain;
      const reachedId = before[reach];
      const previousLast = before[before.length - 1];
      chain = ids;
      for (const [id, rec] of [...records]) {
        if (ids.includes(id)) continue;
        closeSession(rec);
        records.delete(id);
      }
      for (const id of ids) if (!records.has(id)) records.set(id, newSession(id));
      const newestId = ids[ids.length - 1];
      if (previousLast !== undefined && previousLast !== newestId) {
        const rec = records.get(previousLast);
        if (rec !== undefined) {
          // It is read now, never subscribed: what it was catching up on
          // comes from its outline.
          unsubscribe(rec);
          rec.connected = false;
          rec.missing = false;
          if (rec.catchingUp || rec.watermark !== rec.outline?.watermark) rec.needOutline = true;
        }
      }
      const at = reachedId === undefined ? -1 : ids.indexOf(reachedId);
      const held = ids.findIndex((id) => settled(records.get(id)!));
      reach = ids.length === 0 ? 0 : at >= 0 ? at : held >= 0 ? held : ids.length - 1;
      // A session that answered not_found, or held nothing public, is asked
      // again at once: the chain changed.
      for (const rec of records.values()) {
        if (!rec.missing && !rec.withheld) continue;
        rec.backoff = LIMITS.retryFirstMs;
        retryNow(rec);
      }
      changed();
      pump();
    },
    setViewport(next) {
      if (disposed) return;
      viewport = next;
      focus = null;
      for (const rec of records.values()) if (rec.mismatches >= 3) rec.mismatches = 0;
      pump();
    },
    keep(sessionId, turnKey) {
      const key = keyOf(sessionId, turnKey);
      kept.set(key, (kept.get(key) ?? 0) + 1);
      let released = false;
      return () => {
        if (released) return;
        released = true;
        const holders = (kept.get(key) ?? 1) - 1;
        if (holders <= 0) kept.delete(key);
        else kept.set(key, holders);
      };
    },
    locate(target) {
      const s = chain.indexOf(target.sessionId);
      if (disposed || s < 0) return Promise.resolve(null);
      const rec = records.get(target.sessionId)!;
      const find = (): ConversationTurnAt | null => {
        if ("turnKey" in target) return rec.index.has(target.turnKey) ? { sessionId: rec.id, turnKey: target.turnKey } : null;
        let found: TurnMark | null = null;
        for (const [i, mark] of rec.marks.entries()) {
          const range = rangeOf(rec, i);
          if (range.first_ordinal > target.ordinal) break;
          found = mark;
          if (target.ordinal <= range.last_ordinal) break;
        }
        return found === null ? null : { sessionId: rec.id, turnKey: found.key };
      };
      if (s < reach) {
        reach = s;
        changed();
      }
      return new Promise((resolve) => {
        const check = () => {
          if (disposed || records.get(rec.id) !== rec) {
            resolve(null);
            return true;
          }
          if (!settled(rec) && rec.unavailable === null) return false;
          const at = find();
          if (at !== null) {
            // Read the bodies around it next; this check may run as the feed
            // tells its listeners, so the read waits for that to end.
            focus = at;
            changed();
            queueMicrotask(pump);
          }
          resolve(at);
          return true;
        };
        if (!check()) waiters.add(check);
        pump();
      });
    },
    held: () => ({ bodies: totalBodies, replyBytes: totalBytes, open: leased().map((rec) => rec.id) }),
    dispose() {
      if (disposed) return;
      for (const rec of records.values()) closeSession(rec);
      disposed = true;
      records.clear();
      listeners.clear();
      for (const waiter of [...waiters]) waiter();
      waiters.clear();
    },
  };
}
