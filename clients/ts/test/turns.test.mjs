// RosettaClient's turn reads: the three REST routes, the session socket's
// turns view, and how a daemon without them reads as unsupported (a 401
// `wrong-route` to a grant, a 404 with no code), never a missing session.
// Every answer is the wire golden's, so these hold the client to the daemon's
// own shapes.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  ApiRequestError,
  CursorExpiredError,
  PROTOCOL_VERSION,
  RosettaClient,
  TurnsSubscription,
  TurnsUnsupportedError,
  UnauthorizedError,
} from "../dist/index.js";

const BASE = "http://127.0.0.1:4641";
const WS = "ws://127.0.0.1:4641";
const golden = JSON.parse(
  readFileSync(new URL("../../../crates/protocol/tests/golden/wire.json", import.meta.url), "utf8"),
);
const [SNAPSHOT, CHANGED] = golden.turn_frames;
const GRANT = { kind: "grant", grant: "eyJ2IjoxfQ.bWFj" };

/** Answers each request with `answer(url, init)`: `{ status, body, headers }`,
 * or a promise of one. A string body is sent as it is. */
function fakeFetch(answer = () => ({})) {
  const calls = [];
  const fetchFn = async (url, init) => {
    calls.push({ url, init });
    const { status = 200, body = {}, headers = {} } = (await answer(url, init)) ?? {};
    return new Response(typeof body === "string" ? body : JSON.stringify(body), {
      status,
      headers: { "x-rosetta-protocol-version": String(PROTOCOL_VERSION), ...headers },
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
      this.closed = false;
      opened.push(this);
    }
    /** The daemon's side: open, greet, then frames. */
    greet() {
      this.onopen?.();
      this.send({ frame: "hello", protocol_version: PROTOCOL_VERSION, stamp: null });
    }
    send(frame) {
      this.onmessage?.({ data: JSON.stringify(frame) });
    }
    close() {
      if (this.closed) return;
      this.closed = true;
      queueMicrotask(() => this.onclose?.());
    }
  }
  return { opened, FakeSocket };
}

function recorder() {
  const heard = [];
  const handlers = {
    onSnapshot: (s) => heard.push(["snapshot", s]),
    onTurn: (t) => heard.push(["turn", t]),
    onReset: () => heard.push(["reset"]),
    onStatus: (s) => heard.push(["status", s]),
    onError: (e) => heard.push(["error", e]),
  };
  return { heard, handlers, kinds: () => heard.map(([kind, value]) => (kind === "status" ? `status:${value}` : kind)) };
}

const tick = () => new Promise((resolve) => setImmediate(resolve));
/** Long enough for a fake answer's body to be read and handed over. */
const settle = async () => {
  for (let i = 0; i < 20; i += 1) await tick();
};
const turnOf = (base, key, first, last, extra = {}) => ({ ...base, key, first_ordinal: first, last_ordinal: last, ...extra });

test("the turn reads ask the exact routes, every segment encoded", async () => {
  const { calls, fetchFn } = fakeFetch((url) => ({
    body: url.includes("/outline") ? golden.turn_outline : url.includes("/rows") ? golden.timeline_page : golden.turn_page,
  }));
  const client = new RosettaClient({ baseUrl: BASE, fetchFn });
  assert.deepEqual(await client.turns("s/1", { limit: 20, before: 812, since: 700, watermark: "3.9.120" }), golden.turn_page);
  assert.deepEqual(await client.turnOutline("s/1"), golden.turn_outline);
  assert.deepEqual(
    await client.turnRows("s/1", "t 41", { first: 813, last: 845, limit: 200, cursor: "c=1" }),
    golden.timeline_page,
  );
  await client.turns("s1");
  await client.turnRows("s1", "t-41");
  assert.deepEqual(
    calls.map((call) => call.url),
    [
      `${BASE}/api/sessions/s%2F1/turns?limit=20&before=812&since=700&watermark=3.9.120`,
      `${BASE}/api/sessions/s%2F1/turns/outline`,
      `${BASE}/api/sessions/s%2F1/turns/t%2041/rows?first=813&last=845&limit=200&cursor=c%3D1`,
      `${BASE}/api/sessions/s1/turns`,
      `${BASE}/api/sessions/s1/turns/t-41/rows`,
    ],
  );
  assert.ok(calls.every((call) => (call.init.method ?? "GET") === "GET"));
});

test("a grant rides Authorization on the turn reads and the subprotocol pair on the turns socket", async (t) => {
  const { calls, fetchFn } = fakeFetch(() => ({ body: golden.turn_outline }));
  const { opened, FakeSocket } = fakeSockets();
  const client = new RosettaClient({ baseUrl: BASE, fetchFn, WebSocketImpl: FakeSocket, credential: GRANT });
  await client.turnOutline("s1");
  assert.equal(new Headers(calls[0].init.headers).get("authorization"), `Rosetta-Grant ${GRANT.grant}`);
  const sub = client.subscribeTurns("s1", {});
  t.after(() => sub.close());
  assert.equal(opened[0].url, `${WS}/ws/sessions/s1?view=turns&limit=20`);
  assert.deepEqual(opened[0].protocols, ["rosetta", `rosetta.grant.${GRANT.grant}`]);
});

test("the turns socket asks its view and limit, and a resume joins the pair with &", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { opened, FakeSocket } = fakeSockets();
  const client = new RosettaClient({ baseUrl: BASE, WebSocketImpl: FakeSocket });
  const sub = client.subscribeTurns("s/1", {}, { limit: 5 });
  t.after(() => sub.close());
  assert.equal(opened[0].url, `${WS}/ws/sessions/s%2F1?view=turns&limit=5`);
  opened[0].greet();
  opened[0].send(SNAPSHOT);
  opened[0].close(); // the daemon goes away
  await tick();
  t.mock.timers.tick(500);
  assert.equal(opened[1].url, `${WS}/ws/sessions/s%2F1?view=turns&limit=5&epoch=9&seq=3`);

  // A socket that asks nothing else keeps today's `?` before the pair.
  const session = client.subscribeSession("s1", {});
  t.after(() => session.close());
  const socket = opened.at(-1);
  socket.greet();
  socket.send({ frame: "timeline_snapshot", stamp: { epoch: 4, seq: 2 }, entries: [], cursor: null, watermark: "w",
    timeline_meta: { tasks: [], workflows: [], plans: [], artifacts: [] } });
  socket.close();
  await tick();
  t.mock.timers.tick(500);
  assert.equal(opened.at(-1).url, `${WS}/ws/sessions/s1?epoch=4&seq=2`);
});

test("a 410 on a turn read is the cursor's expiry", async () => {
  const { fetchFn } = fakeFetch(() => ({ status: 410, body: { error: { code: "cursor_expired", message: "read again" } } }));
  const client = new RosettaClient({ baseUrl: BASE, fetchFn });
  for (const read of [
    () => client.turns("s1", { before: 812, watermark: "3.9.119" }),
    () => client.turnRows("s1", "t-41", { cursor: "c" }),
  ]) {
    await assert.rejects(read(), (error) => error instanceof CursorExpiredError && error.status === 410);
  }
});

test("a daemon without the turn routes is unsupported, with a grant or the bearer; a missing session is not", async () => {
  // What a router that has no turn routes answers: its auth layer refuses a
  // grant on a route it does not list, and the bearer gets its bare 404.
  const oldRouter = (credential) => () =>
    credential.kind === "grant"
      ? { status: 401, body: "rosetta: unauthorized\n", headers: { "x-rosetta-auth": "wrong-route" } }
      : { status: 404, body: "" };
  for (const credential of [GRANT, { kind: "bearer", token: "a-token" }]) {
    const { fetchFn } = fakeFetch(oldRouter(credential));
    const client = new RosettaClient({ baseUrl: BASE, fetchFn, credential });
    for (const read of [() => client.turns("s1"), () => client.turnOutline("s1"), () => client.turnRows("s1", "t-41")]) {
      await assert.rejects(read(), (error) => {
        assert.ok(error instanceof TurnsUnsupportedError, `${credential.kind}: ${error}`);
        assert.equal(error.name, "TurnsUnsupportedError");
        assert.ok(error.cause instanceof ApiRequestError);
        return true;
      });
    }
    // Every other route keeps today's errors for the same answers.
    await assert.rejects(client.timeline("s1"), (error) =>
      credential.kind === "grant"
        ? error instanceof UnauthorizedError && error.reason === "wrong-route"
        : error instanceof ApiRequestError && error.status === 404 && error.code === null &&
          !(error instanceof TurnsUnsupportedError),
    );
  }

  // A daemon that has the routes: a 404 `not_found` is a session or turn it
  // does not hold, and another refusal of a grant stays a refusal.
  const { fetchFn } = fakeFetch((url) =>
    url.endsWith("/outline")
      ? { status: 401, body: "", headers: { "x-rosetta-auth": "expired" } }
      : { status: 404, body: { error: { code: "not_found", message: "no such session" } } },
  );
  const client = new RosettaClient({ baseUrl: BASE, fetchFn, credential: GRANT });
  await assert.rejects(client.turns("gone"), (error) =>
    error instanceof ApiRequestError && !(error instanceof TurnsUnsupportedError) && error.code === "not_found" &&
    error.status === 404,
  );
  await assert.rejects(client.turnRows("s1", "gone"), (error) => !(error instanceof TurnsUnsupportedError) && error.code === "not_found");
  await assert.rejects(client.turnOutline("s1"), (error) => error instanceof UnauthorizedError && error.reason === "expired");
});

test("a turns socket answered with a timeline is unsupported: said once, closed, never retried", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { opened, FakeSocket } = fakeSockets();
  const client = new RosettaClient({ baseUrl: BASE, WebSocketImpl: FakeSocket, credential: GRANT });
  const { heard, handlers, kinds } = recorder();
  client.subscribeTurns("s1", handlers);
  opened[0].greet();
  opened[0].send(golden.frames.find((frame) => frame.frame === "timeline_snapshot"));
  const errors = heard.filter(([kind]) => kind === "error").map(([, error]) => error);
  assert.equal(errors.length, 1);
  assert.ok(errors[0] instanceof TurnsUnsupportedError);
  assert.equal(errors[0].name, "TurnsUnsupportedError");
  assert.equal(kinds().at(-1), "status:closed");
  assert.equal(opened[0].closed, true);
  await tick();
  t.mock.timers.tick(60_000);
  assert.equal(opened.length, 1);
});

test("a snapshot hands over the newest turns; a change replaces its turn by key and a newer key is appended", async (t) => {
  const { opened, FakeSocket } = fakeSockets();
  const client = new RosettaClient({ baseUrl: BASE, WebSocketImpl: FakeSocket });
  const { heard, handlers, kinds } = recorder();
  const sub = client.subscribeTurns("s1", handlers);
  t.after(() => sub.close());
  assert.ok(sub instanceof TurnsSubscription);
  const socket = opened[0];
  socket.greet();
  socket.send(SNAPSHOT);
  const [, snapshot] = heard.find(([kind]) => kind === "snapshot");
  assert.deepEqual(snapshot, { turns: SNAPSHOT.turns, outline: null, watermark: "3.9.120", moreBefore: true, withheld: false });
  assert.deepEqual(kinds(), ["status:connecting", "status:syncing", "snapshot", "status:live"]);

  // The golden's change is a newer key: appended.
  socket.send(CHANGED);
  assert.deepEqual(sub.turns().map((turn) => turn.key), ["t-41", "t-48"]);
  // A held key is replaced where it stands.
  const finished = { ...CHANGED.turn, outcome: { state: "finished", reason: null, at: 1764100102000 } };
  socket.send({ frame: "turn_changed", stamp: null, turn: finished });
  assert.deepEqual(sub.turns(), [SNAPSHOT.turns[0], finished]);
  // An older turn that is not held reaches the reader and is not held.
  const older = turnOf(SNAPSHOT.turns[0], "t-38", 790, 811);
  socket.send({ frame: "turn_changed", stamp: null, turn: older });
  assert.deepEqual(sub.turns().map((turn) => turn.key), ["t-41", "t-48"]);
  assert.deepEqual(heard.filter(([kind]) => kind === "turn").map(([, turn]) => turn.key), ["t-48", "t-48", "t-38"]);

  // A part or a frame this build does not know passes untouched or is ignored.
  const unknownPart = { ...finished, parts: [...finished.parts, { kind: "drawing", sketch: { lines: 3 } }] };
  socket.send({ frame: "turn_changed", stamp: null, turn: unknownPart });
  socket.send({ frame: "turns_digest", stamp: null, digest: "later" });
  assert.deepEqual(sub.turns().at(-1), unknownPart);
  assert.equal(heard.filter(([kind]) => kind === "error").length, 0);
});

test("a resync resets the reader, and the held turns stay until the next snapshot replaces them", async (t) => {
  const { opened, FakeSocket } = fakeSockets();
  const client = new RosettaClient({ baseUrl: BASE, WebSocketImpl: FakeSocket });
  const { heard, handlers, kinds } = recorder();
  const sub = client.subscribeTurns("s1", handlers);
  t.after(() => sub.close());
  const socket = opened[0];
  socket.greet();
  socket.send(SNAPSHOT);
  socket.send(CHANGED);
  socket.send({ frame: "resync" });
  assert.deepEqual(kinds().slice(-2), ["reset", "status:resyncing"]);
  assert.deepEqual(sub.turns().map((turn) => turn.key), ["t-41", "t-48"]);

  const fresh = { ...SNAPSHOT, stamp: { epoch: 10, seq: 1 }, watermark: "3.10.1", more_before: false, turns: [CHANGED.turn] };
  socket.send(fresh);
  assert.deepEqual(sub.turns(), [CHANGED.turn]);
  assert.deepEqual(heard.at(-2), ["snapshot", { turns: [CHANGED.turn], outline: null, watermark: "3.10.1", moreBefore: false, withheld: false }]);
  assert.deepEqual(kinds().at(-1), "status:live");
  // One reset per reading again: the snapshot after a resync adds none.
  assert.equal(heard.filter(([kind]) => kind === "reset").length, 1);
});

test("a snapshot says whether the session is withheld, so a reader with no outline tells it from an empty one", async (t) => {
  const { opened, FakeSocket } = fakeSockets();
  const client = new RosettaClient({ baseUrl: BASE, WebSocketImpl: FakeSocket });
  const { heard, handlers } = recorder();
  const sub = client.subscribeTurns("s1", handlers);
  t.after(() => sub.close());
  const socket = opened[0];
  socket.greet();
  // Not yet readable: no turn, and the frame says why.
  socket.send({ ...SNAPSHOT, turns: [], more_before: false, withheld: true });
  // Read since, and empty.
  socket.send({ ...SNAPSHOT, stamp: { epoch: 9, seq: 9 }, turns: [], more_before: false, withheld: false });
  const snapshots = heard.filter(([kind]) => kind === "snapshot").map(([, snapshot]) => snapshot);
  assert.deepEqual(snapshots, [
    { turns: [], outline: null, watermark: "3.9.120", moreBefore: false, withheld: true },
    { turns: [], outline: null, watermark: "3.9.120", moreBefore: false, withheld: false },
  ]);
});

test("with the outline, each snapshot reads it first, and a turn that arrives grows it by its mark", async (t) => {
  // The outline as it stood before t-48 began; the golden's outline holds t-48's mark as the daemon reads it.
  const before = { ...golden.turn_outline, turns: golden.turn_outline.turns.slice(0, -1) };
  let answer = () => ({ body: before });
  const { calls, fetchFn } = fakeFetch((url, init) => answer(url, init));
  const { opened, FakeSocket } = fakeSockets();
  const client = new RosettaClient({ baseUrl: BASE, fetchFn, WebSocketImpl: FakeSocket });
  const { heard, handlers } = recorder();
  const sub = client.subscribeTurns("s1", handlers, { outline: true });
  t.after(() => sub.close());
  const socket = opened[0];
  socket.greet();

  // The snapshot waits for its outline, and so does the change after it.
  let release;
  answer = () => new Promise((resolve) => { release = () => resolve({ body: before }); });
  socket.send(SNAPSHOT);
  socket.send(CHANGED);
  await settle();
  assert.deepEqual(heard.filter(([kind]) => kind !== "status"), []);
  release();
  await settle();
  assert.deepEqual(calls.map((call) => call.url), [`${BASE}/api/sessions/s1/turns/outline`]);
  assert.deepEqual(heard.filter(([kind]) => kind !== "status").map(([kind]) => kind), ["snapshot", "turn"]);
  const [, snapshot] = heard.find(([kind]) => kind === "snapshot");
  assert.deepEqual(snapshot.outline, before);
  // The change grew the outline by t-48's mark, exactly the daemon's.
  assert.deepEqual(sub.outline(), golden.turn_outline);
  assert.equal(snapshot.outline.turns.length, 2, "the outline handed over is not changed in place");

  // A known key's mark takes the turn's state and keeps the daemon's preview.
  const ended = { ...CHANGED.turn, last_ordinal: 852, last_at: 1764100109000,
    outcome: { state: "failed", reason: "The service was busy", at: 1764100109000 } };
  socket.send({ frame: "turn_changed", stamp: null, turn: ended });
  assert.deepEqual(sub.outline().turns.at(-1), { ...golden.turn_outline.turns.at(-1), last_ordinal: 852,
    last_at: 1764100109000, state: "failed" });

  // A new prompt's preview is at most 160 UTF-8 bytes, cut on a character
  // boundary: "a" and 39 four-byte characters are 157 bytes; a 40th would be 161.
  const words = `a${"😀".repeat(50)}`;
  const prompt = { ...CHANGED.turn.prompt, ordinal: 860, body: { ...CHANGED.turn.prompt.body, text: { type: "inline", text: words } } };
  const run = { first_ordinal: 861, last_ordinal: 863, first_at: null, last_at: null, tools: 2, mcp: [], kinds: [],
    thoughts: 0, failed: 0, running: 0, media: [{ timeline_id: "x1", attachment: {} }], media_omitted: 2 };
  socket.send({ frame: "turn_changed", stamp: null,
    turn: turnOf(CHANGED.turn, "t-60", 860, 863, { prompt, parts: [{ kind: "run", run }] }) });
  const mark = sub.outline().turns.at(-1);
  assert.equal(mark.key, "t-60");
  assert.equal(mark.preview, `a${"😀".repeat(39)}`);
  assert.equal(new TextEncoder().encode(mark.preview).length, 157);
  assert.equal(mark.media, 3);

  // The next snapshot reads the outline again.
  answer = () => ({ body: golden.turn_outline });
  socket.send({ frame: "resync" });
  socket.send({ ...SNAPSHOT, stamp: { epoch: 9, seq: 9 } });
  await settle();
  assert.equal(calls.length, 2);
  assert.deepEqual(sub.outline(), golden.turn_outline);
});

test("an outline that cannot be read is said, and the next connection asks for a fresh snapshot", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { fetchFn } = fakeFetch(() => ({ status: 503, body: { error: { code: "not_ready", message: "still reading" } } }));
  const { opened, FakeSocket } = fakeSockets();
  const client = new RosettaClient({ baseUrl: BASE, fetchFn, WebSocketImpl: FakeSocket });
  const { heard, handlers } = recorder();
  const sub = client.subscribeTurns("s1", handlers, { outline: true });
  t.after(() => sub.close());
  opened[0].greet();
  opened[0].send(SNAPSHOT);
  await settle();
  assert.deepEqual(heard.find(([kind]) => kind === "error")?.[1], { code: "not_ready", message: "still reading" });
  assert.equal(heard.some(([kind]) => kind === "snapshot"), false);
  assert.equal(opened[0].closed, true);
  await tick();
  t.mock.timers.tick(500);
  assert.equal(opened[1].url, `${WS}/ws/sessions/s1?view=turns&limit=20`);
});

test("an outline read that outlives its socket is dropped: the next socket hears nothing of it and keeps its deadline", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  let release;
  const { calls, fetchFn } = fakeFetch(
    () => new Promise((resolve) => { release = () => resolve({ body: golden.turn_outline }); }),
  );
  const { opened, FakeSocket } = fakeSockets();
  const client = new RosettaClient({ baseUrl: BASE, fetchFn, WebSocketImpl: FakeSocket });
  const { heard, handlers, kinds } = recorder();
  const sub = client.subscribeTurns("s1", handlers, { outline: true });
  t.after(() => sub.close());
  opened[0].greet();
  opened[0].send(SNAPSHOT);
  await settle();
  assert.equal(calls.length, 1, "the outline is being read");

  // The first socket's 15 s sync deadline passes while the outline is read,
  // and the backoff opens a second socket, which has not greeted.
  t.mock.timers.tick(15_000);
  assert.equal(opened[0].closed, true);
  await tick();
  t.mock.timers.tick(500);
  assert.equal(opened.length, 2);
  assert.equal(opened[1].url, `${WS}/ws/sessions/s1?view=turns&limit=20`);
  assert.equal(kinds().at(-1), "status:connecting");

  // The first socket's outline answers now: nothing is handed over, and the
  // reader is not told the subscription is live.
  release();
  await settle();
  assert.equal(heard.some(([kind]) => kind === "snapshot" || kind === "error"), false);
  assert.equal(kinds().at(-1), "status:connecting");
  assert.deepEqual(sub.turns(), []);

  // The second socket keeps its own deadline: never greeted, it is closed
  // 15 s after it opened, and the backoff tries again.
  t.mock.timers.tick(15_000);
  assert.equal(opened[1].closed, true);
  await tick();
  t.mock.timers.tick(1_000);
  assert.equal(opened.length, 3);
  assert.equal(opened[2].url, `${WS}/ws/sessions/s1?view=turns&limit=20`);
});

test("a snapshot whose socket closed before its outline was read leaves no resume point: the next socket asks afresh", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  let release;
  let answer = () => ({ body: golden.turn_outline });
  const { fetchFn } = fakeFetch((url, init) => answer(url, init));
  const { opened, FakeSocket } = fakeSockets();
  const client = new RosettaClient({ baseUrl: BASE, fetchFn, WebSocketImpl: FakeSocket });
  const { heard, handlers, kinds } = recorder();
  const sub = client.subscribeTurns("s1", handlers, { outline: true });
  t.after(() => sub.close());
  opened[0].greet();
  opened[0].send(SNAPSHOT);
  await settle();
  assert.equal(kinds().at(-1), "status:live");

  // The daemon goes away; the next socket resumes from the snapshot's stamp,
  // and is answered with a fresh snapshot whose outline is still being read
  // when that socket goes away too.
  opened[0].close();
  await tick();
  t.mock.timers.tick(500);
  assert.equal(opened[1].url, `${WS}/ws/sessions/s1?view=turns&limit=20&epoch=9&seq=3`);
  answer = () => new Promise((resolve) => { release = () => resolve({ body: golden.turn_outline }); });
  opened[1].greet();
  opened[1].send({ ...SNAPSHOT, stamp: { epoch: 9, seq: 9 }, watermark: "3.9.130" });
  await settle();
  assert.equal(kinds().at(-1), "reset");
  opened[1].close();
  await tick();
  t.mock.timers.tick(1_000);

  // The reader was told the session is read again, so the old position is
  // not resumed: the third socket asks for a snapshot.
  assert.equal(opened[2].url, `${WS}/ws/sessions/s1?view=turns&limit=20`);
  release();
  await settle();
  assert.equal(heard.filter(([kind]) => kind === "snapshot").length, 1);
  assert.equal(kinds().at(-1), "status:connecting");
  assert.deepEqual(sub.turns(), SNAPSHOT.turns, "the held turns stay until the next snapshot");

  // That snapshot is read with its outline and handed over; one reset in all.
  answer = () => ({ body: golden.turn_outline });
  opened[2].greet();
  opened[2].send({ ...SNAPSHOT, stamp: { epoch: 9, seq: 12 }, watermark: "3.9.140" });
  await settle();
  assert.equal(heard.filter(([kind]) => kind === "snapshot").length, 2);
  assert.equal(heard.at(-2)[1].watermark, "3.9.140");
  assert.equal(kinds().at(-1), "status:live");
  assert.equal(heard.filter(([kind]) => kind === "reset").length, 1);
  assert.equal(heard.some(([kind]) => kind === "error"), false);
});

test("the resume stamp is a snapshot's, a stamped change's or caught_up's, and a reconnect sends it", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { opened, FakeSocket } = fakeSockets();
  const client = new RosettaClient({ baseUrl: BASE, WebSocketImpl: FakeSocket });
  const sub = client.subscribeTurns("s1", {});
  t.after(() => sub.close());
  const reconnect = async () => {
    opened.at(-1).close();
    await tick();
    t.mock.timers.tick(10_000);
    const socket = opened.at(-1);
    socket.greet();
    return socket;
  };
  opened[0].greet();
  opened[0].send(SNAPSHOT);
  let socket = await reconnect();
  assert.match(socket.url, /&epoch=9&seq=3$/);
  // A replayed change carries no stamp, and moves nothing.
  socket.send({ ...CHANGED, stamp: null });
  socket = await reconnect();
  assert.match(socket.url, /&epoch=9&seq=3$/);
  socket.send({ frame: "caught_up", stamp: { epoch: 9, seq: 5 } });
  socket = await reconnect();
  assert.match(socket.url, /&epoch=9&seq=5$/);
  socket.send({ ...CHANGED, stamp: { epoch: 9, seq: 6 } });
  socket = await reconnect();
  assert.match(socket.url, /&epoch=9&seq=6$/);
  // A resync voids the position: the next connection asks for a snapshot.
  socket.send({ frame: "resync" });
  socket = await reconnect();
  assert.equal(socket.url, `${WS}/ws/sessions/s1?view=turns&limit=20`);
});

/* A subscription a handler closes stays closed: `closed` is the last status said, and no snapshot, reset or status
 * follows it, wherever in the frame's handling the handler closed it. */

/** The recorder's handlers, with `close` called from inside the named one. */
function closingIn(name, handlers, sub) {
  return { ...handlers, [name]: (...args) => { handlers[name](...args); sub.current.close(); } };
}

test("a reader that closes in onReset at a resync hears no status after closed", async () => {
  const { opened, FakeSocket } = fakeSockets();
  const client = new RosettaClient({ baseUrl: BASE, WebSocketImpl: FakeSocket });
  const { heard, handlers, kinds } = recorder();
  const sub = {};
  sub.current = client.subscribeTurns("s1", closingIn("onReset", handlers, sub));
  opened[0].greet();
  opened[0].send(SNAPSHOT);
  opened[0].send({ frame: "resync" });
  await settle();
  assert.deepEqual(kinds().slice(-2), ["reset", "status:closed"]);
  assert.equal(heard.some(([kind, value]) => kind === "status" && value === "resyncing"), false);
  assert.equal(opened.length, 1, "nothing connects again");
});

test("a reader that closes in onReset before a snapshot is handed no snapshot, and no outline is read for it", async () => {
  const { opened, FakeSocket } = fakeSockets();
  const client = new RosettaClient({ baseUrl: BASE, WebSocketImpl: FakeSocket });
  const { heard, handlers, kinds } = recorder();
  const sub = {};
  sub.current = client.subscribeTurns("s1", closingIn("onReset", handlers, sub));
  opened[0].greet();
  opened[0].send(SNAPSHOT);
  // A second snapshot over held turns says the reset first.
  opened[0].send({ ...SNAPSHOT, stamp: { epoch: 9, seq: 9 }, watermark: "3.9.130", turns: [CHANGED.turn] });
  await settle();
  assert.equal(heard.filter(([kind]) => kind === "snapshot").length, 1);
  assert.deepEqual(kinds().slice(-2), ["reset", "status:closed"]);
  assert.deepEqual(sub.current.turns(), SNAPSHOT.turns, "what was held stays as it was");

  // With the outline, the closed subscription asks for none.
  const { calls, fetchFn } = fakeFetch(() => ({ body: golden.turn_outline }));
  const sockets = fakeSockets();
  const withOutline = new RosettaClient({ baseUrl: BASE, fetchFn, WebSocketImpl: sockets.FakeSocket });
  const second = recorder();
  const outlined = {};
  outlined.current = withOutline.subscribeTurns("s1", closingIn("onReset", second.handlers, outlined), { outline: true });
  sockets.opened[0].greet();
  sockets.opened[0].send(SNAPSHOT);
  await settle();
  assert.equal(calls.length, 1);
  sockets.opened[0].send({ ...SNAPSHOT, stamp: { epoch: 9, seq: 9 }, watermark: "3.9.130" });
  await settle();
  assert.equal(calls.length, 1, "no outline read after the close");
  assert.equal(second.heard.filter(([kind]) => kind === "snapshot").length, 1);
  assert.deepEqual(second.kinds().slice(-2), ["reset", "status:closed"]);
});

test("a reader that closes in onError hears no reset after closed", async () => {
  const { opened, FakeSocket } = fakeSockets();
  const client = new RosettaClient({ baseUrl: BASE, WebSocketImpl: FakeSocket });
  const { heard, handlers, kinds } = recorder();
  const sub = {};
  sub.current = client.subscribeTurns("s1", closingIn("onError", handlers, sub));
  opened[0].greet();
  opened[0].send(SNAPSHOT);
  // A frame that does not parse is said as an error, and the snapshot held would be reset after it.
  opened[0].onmessage({ data: "{ not a frame" });
  await settle();
  assert.deepEqual(kinds().slice(-2), ["error", "status:closed"]);
  assert.equal(heard.some(([kind]) => kind === "reset"), false);
  assert.equal(opened.length, 1, "nothing connects again");
});
