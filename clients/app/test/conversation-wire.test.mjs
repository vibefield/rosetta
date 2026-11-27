// The conversation view bound to rosetta's own client. The daemon's turn pages,
// outline and socket frames (crates/protocol/tests/golden/wire.json, the file
// the Rust side is held to) are read by the REAL client over a fake fetch and a
// fake socket, and the view's feed holds what comes out. The compile check that
// `RosettaClient` is a `ConversationSessionClient` is `rosetta-client.ts`, held
// by the room's typecheck; this file holds the same two together at run time.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { ApiRequestError, RosettaClient } from "../../ts/client.ts";
import { TurnsUnsupportedError } from "../../ts/turns.ts";
import { PROTOCOL_VERSION } from "../../ts/protocol-version.mjs";
import { createConversationFeed } from "../../room/src/conversation/feed.ts";
import { markOfTurn } from "../../room/src/conversation/feed-reads.ts";
import { conversationRowsOf, knownParts, turnStateOf } from "../../room/src/conversation/model.ts";
import { isTurnsUnsupported } from "../../room/src/conversation/ports.ts";
import { createSessionLeases } from "../../room/src/lib/session-leases.ts";

const BASE = "http://127.0.0.1:4641";
const golden = JSON.parse(readFileSync(new URL("../../../crates/protocol/tests/golden/wire.json", import.meta.url), "utf8"));
const [SNAPSHOT, CHANGED] = golden.turn_frames;

const tick = () => new Promise((resolve) => setImmediate(resolve));
const settle = async () => {
  for (let i = 0; i < 30; i += 1) await tick();
};

/** Answers each request with `answer(url)`: `{ status, body }`. A daemon asked for more than a few dozen reads in one
 * test is refused, so a feed that never stops asking fails the test instead of the run. */
function fakeFetch(answer) {
  const calls = [];
  const fetchFn = async (url) => {
    calls.push(url);
    const { status = 200, body = {} } = calls.length > 40 ? { status: 500, body: "too many reads" } : answer(url);
    return new Response(typeof body === "string" ? body : JSON.stringify(body), {
      status,
      headers: { "x-rosetta-protocol-version": String(PROTOCOL_VERSION) },
    });
  };
  return { calls, fetchFn };
}

/** Sockets the test drives as the daemon would. */
function fakeSockets() {
  const opened = [];
  class FakeSocket {
    constructor(url, protocols) {
      this.url = url;
      this.protocols = protocols;
      opened.push(this);
    }
    greet() {
      this.onopen?.();
      this.send({ frame: "hello", protocol_version: PROTOCOL_VERSION, stamp: null });
    }
    send(frame) {
      this.onmessage?.({ data: JSON.stringify(frame) });
    }
    close() {
      queueMicrotask(() => this.onclose?.());
    }
  }
  return { opened, FakeSocket };
}

/** The golden's turn, for each turn of its outline: the one body the wire gives, with each mark's key, range and state. */
const bodies = golden.turn_outline.turns.map((mark) => ({
  ...golden.turn_page.turns[0],
  key: mark.key, first_ordinal: mark.first_ordinal, last_ordinal: mark.last_ordinal, first_at: mark.first_at, last_at: mark.last_at,
  outcome: { at: mark.last_at, reason: null, state: mark.state === "open" ? "finished" : mark.state },
}));
bodies[1] = golden.turn_page.turns[0];

/** The daemon's own answers to the turn reads: the outline, and a page of the newest turns before `before`. */
const daemon = (url) => {
  if (url.includes("/turns/outline")) return { body: golden.turn_outline };
  if (url.includes("/rows")) return { body: golden.timeline_page };
  const before = Number(new URL(url).searchParams.get("before") ?? Infinity);
  const limit = Number(new URL(url).searchParams.get("limit") ?? 20);
  const older = bodies.filter((turn) => turn.first_ordinal < before);
  return {
    body: { ...golden.turn_page, turns: older.slice(-limit), more_before: older.length > limit, watermark: golden.turn_outline.watermark },
  };
};

/** The client, the port over it (the one a host with one client writes), and the feed over that. */
function feedOverClient(answer = daemon) {
  const { calls, fetchFn } = fakeFetch(answer);
  const { opened, FakeSocket } = fakeSockets();
  const client = new RosettaClient({ baseUrl: BASE, fetchFn, WebSocketImpl: FakeSocket });
  const port = { open: () => client, close() {} };
  const feed = createConversationFeed({ sessions: createSessionLeases(port) });
  return { calls, opened, client, feed };
}

test("a RosettaClient answers every read the view asks of a session", () => {
  const client = new RosettaClient({ baseUrl: BASE });
  for (const name of ["subscribeTurns", "turnOutline", "turns", "turnRows", "readAsset", "readTextAsset"]) {
    assert.equal(typeof client[name], "function", name);
  }
});

test("the daemon's golden turns read through the view's own reads: a turn's mark is the outline's mark of it", () => {
  const [held] = golden.turn_page.turns;
  const outlined = golden.turn_outline.turns.find((mark) => mark.key === held.key);
  assert.deepEqual(markOfTurn(held), outlined, "the daemon's outline and the view's mark of the same turn agree");
  assert.equal(turnStateOf(held.outcome.state), "finished");
  assert.deepEqual(golden.turn_outline.turns.map((mark) => turnStateOf(mark.state)), ["cut_off", "finished", "open"]);
  assert.deepEqual(knownParts(held.parts).map((part) => part.kind), ["run", "reply"], "every part the daemon sent is one the view draws");
  for (const frame of [SNAPSHOT, CHANGED]) {
    for (const turn of frame.turns ?? [frame.turn]) assert.deepEqual(knownParts(turn.parts), turn.parts, "no part is dropped");
  }
  const rows = conversationRowsOf({
    sessions: [{ sessionId: "s1", turns: golden.turn_outline.turns }], items: [], dayOf: (at) => new Date(at).toISOString().slice(0, 10), tail: false,
  });
  assert.equal(rows[0].kind, "boundary");
  assert.deepEqual(rows.filter((row) => row.kind === "turn").map((row) => row.key), golden.turn_outline.turns.map((mark) => `t:s1:${mark.key}`));
});

test("the feed over the real client opens one session, reads its outline and holds the daemon's snapshot", async () => {
  const { calls, opened, feed } = feedOverClient();
  feed.setChain(["s1"]);
  await settle();
  assert.equal(opened.length, 1);
  assert.equal(opened[0].url, "ws://127.0.0.1:4641/ws/sessions/s1?view=turns&limit=20");
  opened[0].greet();
  opened[0].send(SNAPSHOT);
  await settle();

  const state = feed.state();
  assert.equal(state.phase, "ready");
  assert.equal(calls[0], `${BASE}/api/sessions/s1/turns/outline`, "the snapshot's outline is read first");
  assert.ok(calls.length < 10, `${calls.length} reads for three turns`);
  for (const url of calls.slice(1)) {
    assert.match(url, /^http:\/\/127\.0\.0\.1:4641\/api\/sessions\/s1\/turns\?/);
    assert.equal(new URL(url).searchParams.get("watermark"), golden.turn_outline.watermark, "a page is asked under the outline's watermark");
  }
  const [session] = state.sessions;
  assert.deepEqual(session.turns.map((mark) => mark.key), ["t-38", "t-41", "t-48"]);
  assert.deepEqual(feed.body("s1", "t-41"), SNAPSHOT.turns[0], "the daemon's turn is held as sent");
  for (const key of ["t-38", "t-48"]) assert.notEqual(feed.body("s1", key), null, `${key} is read by the page the view asked for`);
  feed.dispose();
});

test("a turn the daemon changes replaces the held one, whole", async () => {
  const { opened, feed } = feedOverClient();
  feed.setChain(["s1"]);
  await settle();
  opened[0].greet();
  opened[0].send(SNAPSHOT);
  await settle();
  const before = feed.state().version;
  opened[0].send(CHANGED);
  await settle();
  assert.ok(feed.state().version > before, "a change is told to the view");
  assert.deepEqual(feed.body("s1", CHANGED.turn.key), CHANGED.turn);
  feed.dispose();
});

test("a daemon with no turn reads is unsupported, told by the client's own error", async () => {
  const none = () => ({ status: 404, body: "" });
  const { client } = feedOverClient(none);
  await assert.rejects(client.turnOutline("s1"), (error) => {
    assert.ok(error instanceof TurnsUnsupportedError);
    assert.equal(isTurnsUnsupported(error), true, "the view reads it by its name");
    return true;
  });
  // The same answer, not unsupported: a session the daemon does not hold.
  const missing = feedOverClient(() => ({ status: 404, body: { error: { code: "not_found", message: "no session" } } }));
  await assert.rejects(missing.client.turnOutline("s1"), (error) => {
    assert.ok(error instanceof ApiRequestError);
    assert.equal(isTurnsUnsupported(error), false);
    return true;
  });
});
