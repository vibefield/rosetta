// RosettaClient's session subscription (`subscribeSession`) closed from inside
// its own handlers. Any handler may call `close()`: from then on `closed` is
// the last status said, no snapshot, change, work index, reset or error is
// handed over, and no socket is dialled for it. A subscription nobody closes
// says and hands over everything as before. Frames are the wire golden's.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { CursorExpiredError, PROTOCOL_VERSION, RosettaClient } from "../dist/index.js";

const BASE = "http://127.0.0.1:4641";
const golden = JSON.parse(
  readFileSync(new URL("../../../crates/protocol/tests/golden/wire.json", import.meta.url), "utf8"),
);
const SNAPSHOT = golden.frames.find((frame) => frame.frame === "timeline_snapshot");
const SWEPT = golden.frames.find(
  (frame) => frame.frame === "mutation" && frame.mutation.type === "session_swept",
);

/** Answers each request with `answer(url, init)`: `{ status, body, headers }`. */
function fakeFetch(answer = () => ({})) {
  const calls = [];
  const fetchFn = async (url, init) => {
    calls.push({ url, init });
    const { status = 200, body = {}, headers = {} } = (await answer(url, init)) ?? {};
    return new Response(JSON.stringify(body), {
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
    onSnapshot: (page) => heard.push(["snapshot", page]),
    onChange: (entries) => heard.push(["change", entries]),
    onTimelineMetaChange: (meta) => heard.push(["meta", meta]),
    onReset: () => heard.push(["reset"]),
    onStatus: (status) => heard.push(["status", status]),
    onError: (error) => heard.push(["error", error]),
  };
  const kinds = () => heard.map(([kind, value]) => (kind === "status" ? `status:${value}` : kind));
  return { heard, handlers, kinds };
}

/** The recorder's handlers, with `close` called from inside the named one
 * when `when` holds for what it was handed. The first `connecting` is said
 * before the subscription is returned, so nothing closes it there. */
function closingIn(name, handlers, sub, when = () => true) {
  return {
    ...handlers,
    [name]: (...args) => {
      handlers[name](...args);
      if (sub.current !== undefined && when(...args)) sub.current.close();
    },
  };
}

const tick = () => new Promise((resolve) => setImmediate(resolve));
/** Long enough for a fake answer's body to be read and handed over. */
const settle = async () => {
  for (let i = 0; i < 20; i += 1) await tick();
};

/** A subscription of its own client whose `name` handler closes it. */
function subscribed(t, name, when, fetchFn) {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { opened, FakeSocket } = fakeSockets();
  const client = new RosettaClient({ baseUrl: BASE, WebSocketImpl: FakeSocket, ...(fetchFn ? { fetchFn } : {}) });
  const said = recorder();
  const sub = {};
  sub.current = client.subscribeSession("s1", name === null ? said.handlers : closingIn(name, said.handlers, sub, when));
  t.after(() => sub.current.close());
  return { ...said, opened, sub };
}

test("a subscription nobody closes says every status and hands over every change", async (t) => {
  const { heard, kinds, opened } = subscribed(t, null);
  opened[0].greet();
  opened[0].send(SNAPSHOT);
  await settle();
  assert.deepEqual(kinds(), ["status:connecting", "status:syncing", "snapshot", "status:live", "change", "meta"]);
  assert.deepEqual(
    heard[2][1].entries.map((row) => row.timeline_id),
    SNAPSHOT.entries.map((row) => row.timeline_id),
  );
  assert.deepEqual(heard.at(-1)[1].tasks, SNAPSHOT.timeline_meta.tasks);

  // A resync says the reset, then resyncing.
  opened[0].send({ frame: "resync" });
  await settle();
  assert.deepEqual(kinds().slice(-2), ["reset", "status:resyncing"]);

  // A sweep's restart says the reset and connecting, and dials a socket.
  opened[0].send(SNAPSHOT);
  opened[0].send(SWEPT);
  await settle();
  assert.deepEqual(kinds().slice(-2), ["reset", "status:connecting"]);
  assert.equal(opened.length, 2);
  assert.equal(opened[0].closed, true);
});

test("a reader that closes in onSnapshot hears no live after closed, and no change", async (t) => {
  const { kinds, opened } = subscribed(t, "onSnapshot");
  opened[0].greet();
  opened[0].send(SNAPSHOT);
  await settle();
  assert.deepEqual(kinds(), ["status:connecting", "status:syncing", "snapshot", "status:closed"]);
  assert.equal(opened[0].closed, true);
  assert.equal(opened.length, 1, "nothing connects again");
});

test("a reader that closes in onReset before a snapshot over held rows is handed no snapshot", async (t) => {
  const { heard, kinds, opened, sub } = subscribed(t, "onReset");
  opened[0].greet();
  opened[0].send(SNAPSHOT);
  // A second snapshot over held rows says the reset first.
  opened[0].send({ ...SNAPSHOT, stamp: { epoch: 9, seq: 9 }, watermark: "1.2.4" });
  await settle();
  assert.equal(heard.filter(([kind]) => kind === "snapshot").length, 1);
  assert.deepEqual(kinds().slice(-2), ["reset", "status:closed"]);
  assert.deepEqual(sub.current.entries(), [], "nothing of that snapshot is taken");
  assert.equal(opened.length, 1, "nothing connects again");
});

test("a reader that closes in onReset at a resync hears no resyncing after closed", async (t) => {
  const { heard, kinds, opened } = subscribed(t, "onReset");
  opened[0].greet();
  opened[0].send(SNAPSHOT);
  opened[0].send({ frame: "resync" });
  await settle();
  assert.deepEqual(kinds().slice(-2), ["reset", "status:closed"]);
  assert.equal(heard.some(([kind, value]) => kind === "status" && value === "resyncing"), false);
  assert.equal(opened.length, 1, "nothing connects again");
});

test("a reader that closes in onError on a frame it cannot read hears no reset after closed", async (t) => {
  const { heard, kinds, opened } = subscribed(t, "onError");
  opened[0].greet();
  opened[0].send(SNAPSHOT);
  opened[0].onmessage({ data: "{ not a frame" });
  await settle();
  assert.deepEqual(kinds().slice(-2), ["error", "status:closed"]);
  assert.equal(heard.some(([kind]) => kind === "reset"), false);
  assert.equal(opened.length, 1, "nothing connects again");
});

test("a reader that closes in onChange is handed no work index after closed", async (t) => {
  const { heard, kinds, opened } = subscribed(t, "onChange");
  opened[0].greet();
  // The snapshot's rows and its work index are one change, said in that order.
  opened[0].send(SNAPSHOT);
  await settle();
  assert.deepEqual(kinds().slice(-2), ["change", "status:closed"]);
  assert.equal(heard.some(([kind]) => kind === "meta"), false);
});

test("a reader that closes on live is handed no change after closed", async (t) => {
  const { kinds, opened } = subscribed(t, "onStatus", (status) => status === "live");
  opened[0].greet();
  opened[0].send(SNAPSHOT);
  await settle();
  assert.deepEqual(kinds(), ["status:connecting", "status:syncing", "snapshot", "status:live", "status:closed"]);
});

test("a reader that closes in onReset at a sweep's restart is dialled no socket", async (t) => {
  const { kinds, opened } = subscribed(t, "onReset");
  opened[0].greet();
  opened[0].send(SNAPSHOT);
  opened[0].send(SWEPT);
  await settle();
  assert.deepEqual(kinds().slice(-2), ["reset", "status:closed"]);
  assert.equal(opened[0].closed, true);
  assert.equal(opened.length, 1, "no socket is dialled once closed");
});

test("a reader that closes on connecting at a sweep's restart is dialled no socket", async (t) => {
  const { kinds, opened } = subscribed(t, "onStatus", (status) => status === "connecting");
  opened[0].greet();
  opened[0].send(SNAPSHOT);
  opened[0].send(SWEPT);
  await settle();
  assert.deepEqual(kinds().slice(-3), ["reset", "status:connecting", "status:closed"]);
  assert.equal(opened[0].closed, true);
  assert.equal(opened.length, 1, "no socket is dialled once closed");
});

test("a reader that closes in onReset at a rewritten read hears no error after closed, and the read still throws", async (t) => {
  // The page answers with another watermark: the session was rewritten under the read.
  const { calls, fetchFn } = fakeFetch(() => ({ body: { ...golden.timeline_page, watermark: "1.2.4" } }));
  const { heard, kinds, opened, sub } = subscribed(t, "onReset", undefined, fetchFn);
  opened[0].greet();
  opened[0].send(SNAPSHOT);
  await assert.rejects(sub.current.fetchPage("c1"), (error) => error instanceof CursorExpiredError);
  await settle();
  assert.equal(calls.length, 1);
  assert.deepEqual(kinds().slice(-2), ["reset", "status:closed"]);
  assert.equal(heard.some(([kind]) => kind === "error"), false);
  assert.equal(opened.length, 1, "no socket is dialled once closed");
});
