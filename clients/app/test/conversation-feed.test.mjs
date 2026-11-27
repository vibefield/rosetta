// The conversation view's feed: what it holds of a chain of sessions read by
// turns, and what it reads next. It opens at the end from one snapshot, reads
// pages around what is in view, holds at most 400 bodies, 8 MiB of reply text
// (beyond what is in reach, which it never lets go) and three open sessions,
// keeps what it holds through a reset, a dropped socket or a not_found, and
// says when it cannot read at all.
//
// No DOM and no daemon: the demo's port, or a small port written here, with a
// clock the test drives.
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { ApiRequestError, AUTH_REASON_HEADER, RosettaClient } from "../../ts/client.ts";
import { PROTOCOL_VERSION } from "../../ts/protocol-version.mjs";
import { CONVERSATION_FEED_LIMITS, createConversationFeed } from "../../room/src/conversation/feed.ts";
import { markOfTurn, replyBytesOf, viewportOfRows } from "../../room/src/conversation/feed-reads.ts";
import { READING_FEED_STATE, useConversationFeed } from "../../room/src/conversation/use-conversation-feed.ts";
import { createConversationDemo } from "../../room/src/fixtures/index.ts";
import { createSessionLeases } from "../../room/src/lib/session-leases.ts";

// React as the room's sources resolve it, so the hook and the renderer share one copy.
const fromRoom = createRequire(fileURLToPath(new URL("../../room/package.json", import.meta.url)));
const { createElement } = fromRoom("react");
const { renderToString } = fromRoom("react-dom/server");

const settle = async (rounds = 6) => {
  for (let i = 0; i < rounds; i += 1) await new Promise((resolve) => setImmediate(resolve));
};

/** A port over another that counts what it opens and every read its clients make. */
function counted(port) {
  const tally = { open: 0, most: 0, opens: 0, closes: 0, subscribed: [], turns: [], outlines: [], hooks: new Map() };
  return {
    tally,
    port: {
      open(sessionId) {
        tally.open += 1;
        tally.opens += 1;
        tally.most = Math.max(tally.most, tally.open);
        const answer = port.open(sessionId);
        const wrap = (client) => typeof client.subscribeTurns !== "function" ? client : {
          ...client,
          subscribeTurns(id, handlers, options) {
            tally.subscribed.push({ id, options });
            tally.hooks.set(id, handlers);
            return client.subscribeTurns(id, handlers, options);
          },
          turnOutline(id, signal) {
            tally.outlines.push(id);
            return client.turnOutline(id, signal);
          },
          turns(id, options, signal) {
            tally.turns.push({ id, ...options });
            return (port.turns ?? client.turns)(id, options, signal, client);
          },
        };
        return typeof answer?.then === "function" ? answer.then(wrap) : wrap(answer);
      },
      close(sessionId) {
        tally.open -= 1;
        tally.closes += 1;
        port.close(sessionId);
      },
    },
  };
}

function feedOver(port, timers) {
  return createConversationFeed(timers === undefined ? { sessions: createSessionLeases(port) } : { sessions: createSessionLeases(port), timers });
}

/** A clock the test moves by hand. */
function fakeTimers() {
  let now = 0;
  const pending = new Set();
  return {
    timers: {
      set(run, ms) {
        const handle = { run, at: now + ms, ms };
        pending.add(handle);
        return handle;
      },
      clear(handle) {
        pending.delete(handle);
      },
    },
    delays: () => [...pending].map((handle) => handle.ms),
    advance(ms) {
      now += ms;
      for (const handle of [...pending].sort((a, b) => a.at - b.at)) {
        if (handle.at > now) continue;
        pending.delete(handle);
        handle.run();
      }
    },
  };
}

const at = (session, i) => ({ sessionId: session.sessionId, turnKey: session.turns[i].key });
const view = (feed, session, from, to = from) => feed.setViewport({ first: at(session, from), last: at(session, to) });
const heldKeys = (feed, session) => session.turns.filter((mark) => feed.body(session.sessionId, mark.key) !== null).map((mark) => mark.key);

/* ── open at the end, then pages by what is in view ──────────────────── */

test("the newest session opens at the end from its first snapshot, with its outline, then reads pages by what is in view", async () => {
  const demo = createConversationDemo({ turns: 100, seed: 3 });
  const { port, tally } = counted(demo.sessionPort);
  const feed = feedOver(port);
  feed.setChain(demo.chain);
  assert.equal(feed.state().phase, "reading", "nothing is held before the snapshot");
  await settle();
  const state = feed.state();
  assert.equal(state.phase, "ready");
  assert.equal(state.sessions.length, 1);
  const [session] = state.sessions;
  assert.equal(session.turns.length, 100, "the outline came with the snapshot");
  assert.deepEqual(tally.subscribed, [{ id: "c1", options: { limit: 20, outline: true } }]);
  assert.deepEqual(tally.outlines, [], "no outline read of its own: the subscription brought it");
  assert.deepEqual(tally.turns, [], "no page read: the snapshot holds the newest 20");
  assert.equal(feed.held().bodies, 20);
  assert.deepEqual(heldKeys(feed, session), session.turns.slice(80).map((mark) => mark.key));
  assert.equal(state.latest.turnKey, session.turns[99].key);
  assert.equal(state.latest.sessionId, "c1");
  const newestBody = feed.body("c1", session.turns[99].key);

  view(feed, session, 50, 55);
  await settle();
  // Turns 30 to 75 are wanted. Three pages of 20, each the newest 20 before a
  // turn, the first reaching up to the held newest 20 so none is read twice.
  assert.deepEqual(tally.turns.map((ask) => ask.before), [80, 60, 40].map((i) => session.turns[i].first_ordinal));
  assert.ok(tally.turns.every((ask) => ask.limit === 20 && ask.watermark === "1.1"));
  assert.equal(feed.held().bodies, 80);
  for (let i = 20; i < 100; i += 1) assert.notEqual(feed.body("c1", session.turns[i].key), null, `turn ${i}`);
  assert.equal(feed.body("c1", session.turns[99].key), newestBody, "a held body keeps its identity");
  assert.equal(feed.state().sessions, state.sessions, "a body changes no session's rows");

  view(feed, session, 51, 54);
  await settle();
  assert.equal(tally.turns.length, 3, "nothing more is read for what is already held");
  view(feed, session, 15, 18);
  await settle();
  assert.deepEqual(tally.turns.slice(3).map((ask) => ask.before), [session.turns[20].first_ordinal],
    "the turns that come into reach are read, and only they");
  assert.equal(feed.held().bodies, 100);
  feed.dispose();
  assert.equal(tally.open, 0);
});

/* ── a page under another watermark ──────────────────────────────────── */

test("a page under another watermark is dropped, and the outline is read again before the page is asked again", async () => {
  const demo = createConversationDemo({ turns: 60, sessions: 2, seed: 5 });
  let lie = 1;
  const base = demo.sessionPort;
  const { port, tally } = counted({
    open: (id) => base.open(id),
    close: (id) => base.close(id),
    async turns(id, options, signal, client) {
      const page = await client.turns(id, options, signal);
      if (id === "c1" && lie > 0) {
        lie -= 1;
        return { ...page, watermark: "9.9" };
      }
      return page;
    },
  });
  const feed = feedOver(port);
  feed.setChain(demo.chain);
  await settle();
  view(feed, feed.state().sessions[0], 0);
  await settle();
  const [first] = feed.state().sessions;
  assert.equal(first.sessionId, "c1", "the reader reached the earlier session");
  assert.equal(tally.outlines.filter((id) => id === "c1").length, 2, "its outline, then again after the page under 9.9");
  const asks = tally.turns.filter((ask) => ask.id === "c1");
  assert.ok(asks.length >= 2, "the page was asked again");
  assert.deepEqual(asks[0], asks[1]);
  for (let i = 10; i < 30; i += 1) assert.notEqual(feed.body("c1", first.turns[i].key), null, `turn ${i}`);
  feed.dispose();
});

test("a page that expires under a reset is asked again under the new watermark", async () => {
  const demo = createConversationDemo({ turns: 80, seed: 2 });
  let hold;
  const gate = new Promise((resolve) => {
    hold = resolve;
  });
  const base = demo.sessionPort;
  const { port, tally } = counted({
    open: (id) => base.open(id),
    close: (id) => base.close(id),
    async turns(id, options, signal, client) {
      await gate;
      return client.turns(id, options, signal);
    },
  });
  const feed = feedOver(port);
  feed.setChain(demo.chain);
  await settle();
  const [session] = feed.state().sessions;
  view(feed, session, 30);
  await settle();
  assert.equal(tally.turns.length, 3);
  demo.reset();
  hold();
  await settle();
  assert.equal(feed.state().phase, "ready");
  const asked = tally.turns.map((ask) => ask.watermark);
  assert.deepEqual(asked.slice(0, 3), ["1.1", "1.1", "1.1"]);
  assert.ok(asked.slice(3).length >= 1 && asked.slice(3).every((mark) => mark === "2.1"), asked.join(","));
  for (let i = 10; i < 51; i += 1) assert.notEqual(feed.body("c1", session.turns[i].key), null, `turn ${i}`);
  feed.dispose();
});

/* ── the bounds ──────────────────────────────────────────────────────── */

test("at most 400 bodies are held through 1,000 turns: the farthest go first, never the newest 20 nor a kept turn", async () => {
  const demo = createConversationDemo({ turns: 1000, seed: 9 });
  const feed = feedOver(demo.sessionPort);
  feed.setChain(demo.chain);
  await settle();
  const [session] = feed.state().sessions;
  view(feed, session, 0, 5);
  await settle();
  const kept = session.turns[3].key;
  const release = feed.keep("c1", kept);
  let most = 0;
  for (let i = 0; i < 1000; i += 25) {
    view(feed, session, i, Math.min(999, i + 5));
    await settle();
    most = Math.max(most, feed.held().bodies);
    for (const mark of session.turns.slice(980)) assert.notEqual(feed.body("c1", mark.key), null, `newest ${mark.key} at ${i}`);
  }
  assert.ok(most <= CONVERSATION_FEED_LIMITS.bodies, `held ${most}`);
  assert.ok(most > 300, `the walk filled the bound (${most})`);
  assert.notEqual(feed.body("c1", kept), null, "a kept turn stays");
  assert.equal(feed.body("c1", session.turns[100].key), null, "a far turn went");
  release();
  feed.dispose();
});

/** A session of `count` turns, each replying `bytes` of text `replies` times; turn `openAt` is still at work. With
 * `later`, a page answers on a later turn of the event loop, as a socket does. */
function bigPort({ count, bytes, openAt = -1, replies = 1, later = false }) {
  const text = "x".repeat(bytes);
  const T0 = Date.UTC(2026, 0, 5, 10);
  const stride = replies + 2;
  const row = (ordinal, body) => ({ timeline_id: `big-r${ordinal}`, session_id: "big", ordinal, at: T0 + ordinal, body });
  const turns = Array.from({ length: count }, (_, i) => ({
    key: `big-r${stride * i + 1}`, session_id: "big", first_ordinal: stride * i + 1, last_ordinal: stride * i + 1 + replies,
    prompt: row(stride * i + 1, { type: "user", text: { type: "inline", text: `Question ${i}` }, attachments: [] }),
    parts: Array.from({ length: replies }, (_, r) => ({
      kind: "reply", row: row(stride * i + 2 + r, { type: "agent", text: { type: "inline", text }, attachments: [], citations: [] }),
    })),
    parts_omitted: 0, tools: 0, mcp: [], kinds: [], thoughts: 0, failed: 0, running: 0, first_at: T0 + stride * i,
    last_at: T0 + stride * i + replies, outcome: { state: i === openAt ? "open" : "finished", reason: null, at: null },
  }));
  const outline = { session_id: "big", watermark: "w", withheld: false, turns: turns.map(markOfTurn) };
  let pages = 0;
  const client = {
    subscribeTurns(_id, handlers, options) {
      queueMicrotask(() => {
        handlers.onStatus?.("live");
        handlers.onSnapshot?.({ turns: turns.slice(-options.limit), outline: options.outline ? outline : null, watermark: "w", moreBefore: true, withheld: false });
      });
      return { close() {} };
    },
    turnOutline: async () => outline,
    async turns(_id, options) {
      pages += 1;
      if (later) await new Promise((resolve) => setImmediate(resolve));
      const within = turns.filter((turn) => turn.first_ordinal < (options.before ?? Number.POSITIVE_INFINITY));
      const shown = within.slice(-(options.limit ?? 20));
      return { session_id: "big", watermark: "w", turns: shown, more_before: within.length > shown.length, withheld: false };
    },
    turnRows: async () => ({ entries: [], watermark: "w", cursor: null }),
    readAsset: async () => new Uint8Array(0),
    readTextAsset: async () => "",
  };
  return { port: { open: () => client, close() {} }, turns, outline, pages: () => pages };
}

test("at most 8 MiB of reply text is held, and a turn still at work is never let go", async () => {
  const { port, turns } = bigPort({ count: 300, bytes: 64 * 1024, openAt: 10 });
  assert.equal(replyBytesOf(turns[0]), 64 * 1024);
  const feed = feedOver(port);
  feed.setChain(["big"]);
  await settle();
  const [session] = feed.state().sessions;
  view(feed, session, 8, 12);
  await settle();
  let most = 0;
  for (let i = 0; i < 300; i += 20) {
    view(feed, session, i, Math.min(299, i + 3));
    await settle();
    most = Math.max(most, feed.held().replyBytes);
    assert.notEqual(feed.body("big", turns[10].key), null, `the open turn at ${i}`);
  }
  assert.ok(most <= CONVERSATION_FEED_LIMITS.replyBytes, `held ${most} bytes`);
  assert.ok(most > 6 * 1024 * 1024, `the walk filled the bound (${most})`);
  assert.equal(feed.body("big", turns[150].key), null, "a far turn went");
  feed.dispose();
});

test("what is in reach is never let go: past 8 MiB in view and around it, a still reader reads each page once", async () => {
  // 120 turns of eight 32 KiB replies (the store's inline cap): 256 KiB a turn. The turns in view and 20 on either
  // side, with the chain's newest 20, hold about 16 MiB, twice the bound. A page answers on a later turn of the loop.
  const { port, turns, pages } = bigPort({ count: 120, bytes: 32 * 1024, replies: 8, later: true });
  assert.equal(replyBytesOf(turns[0]), 8 * 32 * 1024);
  const feed = feedOver(port);
  feed.setChain(["big"]);
  await settle();
  const [session] = feed.state().sessions;
  let versions = 0;
  feed.subscribe(() => {
    versions += 1;
  });
  view(feed, session, 60, 62); // one viewport, never moved again
  await settle(40);
  const read = { pages: pages(), versions, held: feed.held() };
  await settle(400);
  const still = { pages: pages(), versions, held: feed.held() };
  const heldOf = (from, to) => turns.slice(from, to).filter((turn) => feed.body("big", turn.key) !== null).length;
  const inReach = heldOf(40, 83);
  const beyond = heldOf(0, 40) + heldOf(83, 100);
  const newest = heldOf(100, 120);
  feed.dispose();
  assert.deepEqual(still, read, "a still reader causes no more reads and no more changes");
  assert.equal(read.pages, 3, "three pages reach turns 40 to 82");
  assert.equal(inReach, 43, "every turn in reach is held");
  assert.equal(newest, 20, "and the chain's newest 20");
  assert.equal(beyond, 0, "and nothing else");
  assert.equal(read.held.replyBytes, 63 * 8 * 32 * 1024, "what is in reach passes the bound alone");
  assert.ok(read.held.replyBytes > CONVERSATION_FEED_LIMITS.replyBytes);
});

/* ── the sessions: at most three open, only the last subscribed ──────── */

test("reaching back through six sessions opens at most three at once, subscribes only the last, and closes every open once", async () => {
  const demo = createConversationDemo({ turns: 60, sessions: 6, seed: 4 });
  const { port, tally } = counted(demo.sessionPort);
  const feed = feedOver(port);
  feed.setChain(demo.chain);
  await settle();
  assert.equal(feed.state().sessions.length, 1, "earlier sessions wait to be reached");
  for (let walk = 0; walk < 20 && !feed.state().atTop; walk += 1) {
    const [top] = feed.state().sessions;
    if (top.turns.length > 0) view(feed, top, 0);
    else feed.setViewport({ first: null, last: null });
    await settle();
  }
  const state = feed.state();
  assert.equal(state.atTop, true);
  assert.deepEqual(state.sessions.map((session) => session.sessionId), demo.chain);
  assert.ok(tally.most <= CONVERSATION_FEED_LIMITS.sessions, `open at once: ${tally.most}`);
  assert.ok(feed.held().open.length <= 3);
  assert.ok(feed.held().open.includes("c6"), "the newest is always open");
  assert.deepEqual(tally.subscribed.map((each) => each.id), ["c6"]);
  for (const id of ["c1", "c2", "c3", "c4", "c5"]) assert.ok(tally.outlines.includes(id), `${id}'s outline was read`);
  // Back down to the newest: the earliest let go, the newest kept.
  const sessions = feed.state().sessions;
  view(feed, sessions[5], 9);
  await settle();
  assert.ok(!feed.held().open.includes("c1"));
  feed.dispose();
  assert.equal(tally.open, 0);
  assert.equal(tally.opens, tally.closes);
});

test("a chain whose newest session holds no turn reaches back to the one before it", async () => {
  // One turn over two sessions: c1 holds none, c2 holds it. The chain names c1 last.
  const demo = createConversationDemo({ turns: 1, sessions: 2, seed: 6 });
  const feed = feedOver(demo.sessionPort);
  feed.setChain(["c2", "c1"]);
  await settle();
  const sessions = feed.state().sessions;
  assert.deepEqual(sessions.map((session) => [session.sessionId, session.turns.length]), [["c1", 0]]);
  assert.equal(feed.state().phase, "ready");
  assert.equal(feed.state().latest, null);
  assert.equal(feed.state().atTop, false);
  feed.setViewport({ first: null, last: null });
  await settle();
  assert.deepEqual(feed.state().sessions.map((session) => session.sessionId), ["c2", "c1"]);
  assert.equal(feed.state().atTop, true);
  assert.equal(feed.state().latest?.sessionId, "c2", "the chain's newest turn is the earlier session's");
  feed.dispose();
});

test("the viewport is the turns in view, or the nearest ones when only other rows are: null only for rows with no turn", () => {
  const turn = (sessionId, turnKey) => ({ kind: "turn", key: `t:${sessionId}:${turnKey}`, sessionId, turnKey });
  const rows = [
    { kind: "boundary", key: "b:c1", sessionId: "c1" },
    { kind: "day", key: "d:c1:k1", sessionId: "c1", turnKey: "k1" },
    turn("c1", "k1"),
    { kind: "item", key: "i:note", itemKey: "note" },
    turn("c1", "k2"),
    turn("c1", "k3"),
    { kind: "tail", key: "tail" },
  ];
  const at = (turnKey) => ({ sessionId: "c1", turnKey });
  assert.deepEqual(viewportOfRows(rows, 2, 5), { first: at("k1"), last: at("k3") }, "the first and last turn rows in view");
  assert.deepEqual(viewportOfRows(rows, 1, 4), { first: at("k1"), last: at("k2") });
  // Only the tail in view (a reply still being written, taller than the view): the turn above it, the foot.
  assert.deepEqual(viewportOfRows(rows, 6, 6), { first: at("k3"), last: at("k3") });
  // Only a host's item, between two turns: the turn above and the turn below.
  assert.deepEqual(viewportOfRows(rows, 3, 3), { first: at("k1"), last: at("k2") });
  // Only the boundary and the day, at the top: the first turn below them.
  assert.deepEqual(viewportOfRows(rows, 0, 1), { first: at("k1"), last: at("k1") });
  // No row told: read as the foot.
  assert.deepEqual(viewportOfRows(rows, -1, -1), { first: at("k3"), last: at("k3") });
  // Rows with no turn at all: the top of what is held.
  const empty = [{ kind: "boundary", key: "b:c2", sessionId: "c2" }, { kind: "tail", key: "tail" }];
  assert.deepEqual(viewportOfRows(empty, 0, 1), { first: null, last: null });
  assert.deepEqual(viewportOfRows([], -1, -1), { first: null, last: null });
});

/* ── a reset, a dropped socket ───────────────────────────────────────── */

test("a reset keeps what is held and says catching-up until the fresh outline lands, then reconciles by key", async () => {
  const demo = createConversationDemo({ turns: 60, seed: 8 });
  const { port, tally } = counted(demo.sessionPort);
  const feed = feedOver(port);
  feed.setChain(demo.chain);
  await settle();
  const [session] = feed.state().sessions;
  view(feed, session, 0, 59);
  await settle();
  assert.equal(feed.held().bodies, 60);
  const old = feed.body("c1", session.turns[5].key);
  const seen = [];
  feed.subscribe(() => seen.push({ phase: feed.state().phase, bodies: feed.held().bodies }));
  demo.reset();
  assert.ok(seen.some((each) => each.phase === "catching-up"), seen.map((each) => each.phase).join(","));
  assert.ok(seen.every((each) => each.bodies === 60), "nothing is dropped while it catches up");
  assert.equal(feed.state().phase, "ready");
  assert.equal(feed.body("c1", session.turns[5].key), old, "an older body stays drawn until it is read again");
  view(feed, session, 0, 10);
  await settle();
  // The demo keeps one object per turn across a reset, so the page read again
  // is told by its watermark, not by the body's identity.
  const again = tally.turns.filter((ask) => ask.watermark === "2.1").map((ask) => ask.before);
  assert.ok(again.includes(session.turns[20].first_ordinal), `turns 0 to 19 read again under the new watermark (${again.join(",")})`);
  assert.equal(feed.held().bodies, 60);
  feed.dispose();
});

test("a dropped socket says catching-up, and once it is live again the outline is read before it is ready", async () => {
  const demo = createConversationDemo({ turns: 30, seed: 8 });
  const { port, tally } = counted(demo.sessionPort);
  const feed = feedOver(port);
  feed.setChain(demo.chain);
  await settle();
  const hooks = tally.hooks.get("c1");
  hooks.onStatus("connecting");
  assert.equal(feed.state().phase, "catching-up");
  assert.equal(feed.held().bodies, 20);
  hooks.onStatus("syncing");
  assert.deepEqual(tally.outlines, [], "not while the socket is down");
  hooks.onStatus("live");
  assert.deepEqual(tally.outlines, ["c1"]);
  assert.equal(feed.state().phase, "catching-up", "until the outline lands");
  await settle();
  assert.equal(feed.state().phase, "ready");
  feed.dispose();
});

test("a turn heard live replaces only its own body, and a new key grows the outline", async () => {
  const demo = createConversationDemo({ turns: 30, seed: 7 });
  const feed = feedOver(demo.sessionPort);
  feed.setChain(demo.chain);
  await settle();
  const before = feed.state();
  const keys = before.sessions[0].turns.map((mark) => mark.key);
  const older = feed.body("c1", keys[20]);
  const newest = feed.body("c1", keys[29]);
  demo.append("One more question.");
  const after = feed.state();
  assert.equal(after.sessions[0].turns.length, 31);
  assert.notEqual(after.sessions[0].turns, before.sessions[0].turns, "a new key is a new outline");
  assert.equal(feed.body("c1", keys[20]), older, "a turn that did not change keeps its body");
  assert.notEqual(feed.body("c1", keys[29]), newest, "the turn before the new one was told again");
  assert.equal(after.latest.turnKey, after.sessions[0].turns[30].key);
  assert.equal(after.latest.replies, 1);
  feed.dispose();
});

/* ── not_found ───────────────────────────────────────────────────────── */

test("the chain's last session answering not_found is catching-up, asked again on a backoff and at once when the chain changes", async () => {
  const demo = createConversationDemo({ turns: 10, seed: 1 });
  const clock = fakeTimers();
  const { port, tally } = counted(demo.sessionPort);
  const feed = feedOver(port, clock.timers);
  feed.setChain(["c1", "gone"]);
  await settle();
  assert.equal(feed.state().phase, "catching-up");
  assert.deepEqual(clock.delays(), [1000]);
  const delays = [];
  for (let i = 0; i < 7; i += 1) {
    delays.push(clock.delays()[0]);
    clock.advance(clock.delays()[0]);
    await settle();
  }
  assert.deepEqual(delays, [1000, 2000, 4000, 8000, 16000, 30000, 30000]);
  assert.equal(tally.subscribed.filter((each) => each.id === "gone").length, 8);
  feed.setChain(["gone"]);
  await settle();
  assert.equal(tally.subscribed.filter((each) => each.id === "gone").length, 9, "asked again at once");
  assert.deepEqual(clock.delays(), [1000], "and the backoff starts again");
  assert.equal(feed.state().phase, "catching-up");
  feed.dispose();
  assert.equal(tally.open, 0);
  assert.deepEqual(clock.delays(), [], "no timer outlives the feed");
});

test("an earlier session answering not_found keeps what is held of it, and is read again once it answers", async () => {
  const demo = createConversationDemo({ turns: 120, sessions: 2, seed: 11 });
  const clock = fakeTimers();
  const gone = new Set();
  const base = demo.sessionPort;
  const { port } = counted({
    open: (id) => base.open(id),
    close: (id) => base.close(id),
    turns(id, options, signal, client) {
      if (gone.has(id)) return Promise.reject(new ApiRequestError(404, "not_found", "No such session"));
      return client.turns(id, options, signal);
    },
  });
  const feed = feedOver(port, clock.timers);
  feed.setChain(demo.chain);
  await settle();
  view(feed, feed.state().sessions[0], 0);
  await settle();
  let [c1] = feed.state().sessions;
  assert.equal(c1.sessionId, "c1");
  view(feed, c1, 59);
  await settle();
  const held = heldKeys(feed, c1);
  assert.ok(held.length >= 20);
  gone.add("c1");
  view(feed, c1, 20);
  await settle();
  [c1] = feed.state().sessions;
  assert.equal(c1.status, "missing");
  assert.equal(c1.turns.length, 60, "its outline stays");
  assert.deepEqual(heldKeys(feed, c1), held, "and every body it held");
  assert.equal(feed.state().phase, "ready", "the newest still reads");
  gone.delete("c1");
  clock.advance(1000);
  await settle();
  [c1] = feed.state().sessions;
  assert.equal(c1.status, "ready");
  for (let i = 0; i < 41; i += 1) assert.notEqual(feed.body("c1", c1.turns[i].key), null, `turn ${i}`);
  feed.dispose();
});

/* ── unavailable ─────────────────────────────────────────────────────── */

test("a client without the turn reads is unavailable as unsupported, and its open is closed", async () => {
  const demo = createConversationDemo({ turns: 10 });
  demo.unsupported();
  const { port, tally } = counted(demo.sessionPort);
  const feed = feedOver(port);
  feed.setChain(demo.chain);
  await settle();
  assert.equal(feed.state().phase, "unavailable");
  assert.deepEqual(feed.state().unavailable, { kind: "unsupported" });
  assert.equal(tally.open, 0, "the session was given back");
  feed.dispose();
  assert.equal(tally.opens, tally.closes);
});

test("the client's turns-unsupported error is unavailable as unsupported", async () => {
  const unsupported = Object.assign(new Error("This daemon has no turn reads"), { name: "TurnsUnsupportedError" });
  const client = {
    subscribeTurns(_id, handlers) {
      queueMicrotask(() => handlers.onError?.(unsupported));
      return { close() {} };
    },
    turnOutline: () => Promise.reject(unsupported),
    turns: () => Promise.reject(unsupported),
    turnRows: () => Promise.reject(unsupported),
    readAsset: async () => new Uint8Array(0),
    readTextAsset: async () => "",
  };
  const feed = feedOver({ open: () => client, close() {} });
  feed.setChain(["s"]);
  await settle();
  assert.deepEqual(feed.state().unavailable, { kind: "unsupported" });
  feed.dispose();
});

test("a refused open is unavailable as refused, with the port's own words, and is closed once", async () => {
  let closes = 0;
  const feed = feedOver({
    open: () => Promise.reject(new Error("No grant for this session")),
    close: () => {
      closes += 1;
    },
  });
  feed.setChain(["s"]);
  assert.equal(feed.state().phase, "reading");
  await settle();
  assert.equal(feed.state().phase, "unavailable");
  assert.deepEqual(feed.state().unavailable, { kind: "refused", message: "No grant for this session" });
  feed.dispose();
  assert.equal(closes, 1);
});

test("a subscription the client closes on its own is unavailable as closed, with its last error's words", async () => {
  const demo = createConversationDemo({ turns: 30 });
  const { port, tally } = counted(demo.sessionPort);
  const feed = feedOver(port);
  feed.setChain(demo.chain);
  await settle();
  const hooks = tally.hooks.get("c1");
  hooks.onError({ code: "incompatible_protocol", message: "Daemon protocol 28 is incompatible" });
  hooks.onStatus("closed");
  assert.deepEqual(feed.state().unavailable, { kind: "closed", message: "Daemon protocol 28 is incompatible" });
  assert.equal(feed.held().bodies, 20, "what it held stays");
  feed.dispose();
});

/** A RosettaClient whose daemon refuses its credential on every REST read, with the reason `expired`, while its turns
 * socket greets and sends one empty snapshot: the client's own subscription reads the outline for that snapshot, is
 * refused, and says so as an `internal` error with the reason in its words. */
function expiredClient() {
  const fetchFn = async () => new Response("", { status: 401,
    headers: { "x-rosetta-protocol-version": String(PROTOCOL_VERSION), [AUTH_REASON_HEADER]: "expired" } });
  class Socket {
    constructor() {
      this.closed = false;
      queueMicrotask(() => {
        if (this.closed) return;
        this.onopen?.();
        this.send({ frame: "hello", protocol_version: PROTOCOL_VERSION, stamp: null });
        this.send({ frame: "turns_snapshot", stamp: { epoch: 1, seq: 1 }, session_id: "c1", turns: [], watermark: "1.1",
          more_before: false, withheld: false });
      });
    }
    send(frame) {
      if (!this.closed) this.onmessage?.({ data: JSON.stringify(frame) });
    }
    close() {
      if (this.closed) return;
      this.closed = true;
      queueMicrotask(() => this.onclose?.());
    }
  }
  return new RosettaClient({ baseUrl: "http://127.0.0.1:4641", fetchFn, WebSocketImpl: Socket,
    credential: { kind: "grant", grant: "eyJ2IjoxfQ.ZXhwaXJlZA" } });
}

test("a credential refused on the subscription's outline read closes the session and opens it again through the port", async (t) => {
  const demo = createConversationDemo({ turns: 30, seed: 6 });
  const clock = fakeTimers();
  const errors = [];
  let opens = 0;
  let closes = 0;
  // The first open answers with a credential the daemon no longer honours; the next with a good one.
  const feed = feedOver({
    open(id) {
      opens += 1;
      if (opens > 1) return demo.sessionPort.open(id);
      const client = expiredClient();
      return { ...client, subscribeTurns: (sid, handlers, options) => client.subscribeTurns(sid, {
        ...handlers,
        onError(error) {
          errors.push(error);
          handlers.onError?.(error);
        },
      }, options), turnOutline: (...args) => client.turnOutline(...args), turns: (...args) => client.turns(...args),
      turnRows: (...args) => client.turnRows(...args) };
    },
    close(id) {
      closes += 1;
      if (closes > 1) demo.sessionPort.close(id);
    },
  }, clock.timers);
  // The refused client keeps its own socket's backoff going until the feed closes it: a failing case closes it too.
  t.after(() => feed.dispose());
  feed.setChain(demo.chain);
  await settle(20);
  assert.deepEqual(errors[0], { code: "internal", message: "The daemon refused /api/sessions/c1/turns/outline (expired)." },
    "the client says the refusal as an internal error, the reason in its words");
  assert.equal(closes, 1, "the refused session is closed");
  assert.equal(opens, 2, "and opened again through the port");
  assert.notEqual(feed.state().phase, "ready", "nothing is read before the backoff");
  clock.advance(1_000);
  await settle();
  assert.equal(feed.state().phase, "ready");
  assert.equal(feed.state().sessions[0].turns.length, 30, "the session opened again is read");
  assert.equal(opens, 2);
  feed.dispose();
  assert.equal(closes, 2, "every open is closed once");
});

test("a session whose credential is refused again and again is opened again only on the backoff", async (t) => {
  const clock = fakeTimers();
  let opens = 0;
  let closes = 0;
  const feed = feedOver({
    open() {
      opens += 1;
      return expiredClient();
    },
    close() {
      closes += 1;
    },
  }, clock.timers);
  t.after(() => feed.dispose());
  feed.setChain(["c1"]);
  await settle(20);
  assert.deepEqual([opens, closes], [2, 1]);
  assert.deepEqual(clock.delays(), [1_000]);
  await settle(20);
  assert.deepEqual([opens, closes], [2, 1], "no open without the backoff");
  clock.advance(1_000);
  await settle(20);
  assert.deepEqual([opens, closes], [3, 2]);
  assert.deepEqual(clock.delays(), [2_000], "the backoff doubles");
  feed.dispose();
  assert.equal(closes, 3);
});

/* ── locate ──────────────────────────────────────────────────────────── */

test("locate reaches an earlier session and finds a turn by its key or by an ordinal inside it", async () => {
  const demo = createConversationDemo({ turns: 45, sessions: 3, seed: 12 });
  const { port, tally } = counted(demo.sessionPort);
  const feed = feedOver(port);
  feed.setChain(demo.chain);
  await settle();
  const outline = await demo.sessionPort.open("c1").turnOutline("c1");
  demo.sessionPort.close("c1");
  const mark = outline.turns[7];
  const found = await feed.locate({ sessionId: "c1", ordinal: mark.first_ordinal + 1 });
  assert.deepEqual(found, { sessionId: "c1", turnKey: mark.key });
  await settle();
  assert.deepEqual(feed.state().sessions.map((session) => session.sessionId), ["c1", "c2", "c3"]);
  assert.notEqual(feed.body("c1", mark.key), null, "its body is read");
  assert.deepEqual(await feed.locate({ sessionId: "c1", turnKey: outline.turns[0].key }), { sessionId: "c1", turnKey: outline.turns[0].key });
  assert.equal(await feed.locate({ sessionId: "c1", turnKey: "no-such-turn" }), null);
  assert.equal(await feed.locate({ sessionId: "elsewhere", ordinal: 1 }), null);
  assert.ok(tally.most <= 3);
  feed.dispose();
});

/* ── the hook ────────────────────────────────────────────────────────── */

test("the hook makes no feed in a server render, so it opens nothing and reads as reading", () => {
  let opens = 0;
  const port = {
    open() {
      opens += 1;
      throw new Error("no session is opened in a server render");
    },
    close() {},
  };
  const sessions = createSessionLeases(port);
  let seen = null;
  function Probe() {
    const { feed, state } = useConversationFeed(sessions, ["s"]);
    seen = { feed, state };
    return createElement("p", null, state.phase);
  }
  assert.equal(renderToString(createElement(Probe)), "<p>reading</p>");
  assert.equal(opens, 0);
  assert.equal(seen.feed, null);
  assert.equal(seen.state, READING_FEED_STATE);
});
