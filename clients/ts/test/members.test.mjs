// RosettaClient's ranged member reads and a video's address, held to the
// byte-range cases every client shares (crates/server/tests/fixtures/ranges.json).
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { ApiRequestError, MAX_RANGE_BYTES, PROTOCOL_VERSION, RosettaClient, parseContentRange } from "../dist/index.js";

const BASE = "http://127.0.0.1:4641";
const GRANT = { kind: "grant", grant: "eyJ2IjoxfQ.bWFj" };
const ranges = JSON.parse(
  readFileSync(new URL("../../../crates/server/tests/fixtures/ranges.json", import.meta.url), "utf8"),
);
const DIGEST = "1f".repeat(32);
const VIDEO = { url: `/api/assets/${DIGEST}.mp4`, digest: DIGEST, media_type: "video/mp4", byte_len: ranges.member_len };
const MEMBER = Uint8Array.from({ length: ranges.member_len }, (_, i) => i % 251);

/** Answers each request with `answer(url, init)`: `{ status, body, headers }`. */
function fakeFetch(answer) {
  const calls = [];
  const fetchFn = async (url, init) => {
    calls.push({ url, init });
    const { status = 200, body = null, headers = {} } = answer(url, init);
    return new Response(body, {
      status,
      headers: { "x-rosetta-protocol-version": String(PROTOCOL_VERSION), ...headers },
    });
  };
  return { calls, fetchFn };
}

/** A daemon's ranged answer: `bytes [first, last]` of MEMBER, or `sent` in its place. */
const partial = (first, last, { sent, contentRange } = {}) => () => ({
  status: 206,
  body: sent ?? MEMBER.slice(first, last + 1),
  headers: {
    "content-range": contentRange === undefined ? `bytes ${first}-${last}/${MEMBER.length}` : contentRange,
    "content-type": "video/mp4",
    etag: `"${DIGEST}"`,
    "accept-ranges": "bytes",
  },
});

test("Content-Range is read as the shared cases state it", () => {
  let read = 0;
  for (const c of ranges.cases) {
    if (c.content_range === null) continue;
    read += 1;
    const parsed = parseContentRange(c.content_range);
    if (c.status === 206) assert.deepEqual(parsed, { start: c.first, end: c.last, total: ranges.member_len }, c.range);
    else assert.deepEqual(parsed, { unsatisfied: true, total: ranges.member_len }, c.range);
  }
  assert.equal(read, 5);
  for (const value of ["", "bytes 0-1", "bytes 0-1/*", "bytes 2-1/10", "bytes 0-10/10", "items 0-1/10", "bytes -1-2/10",
    "bytes 0-1/10, 3-4/10", "bytes 0-99999999999999999999/100000000000000000000"]) {
    assert.equal(parseContentRange(value), null, value);
  }
  assert.deepEqual(parseContentRange("Bytes 0-0/1"), { start: 0, end: 0, total: 1 });
});

test("a ranged read sends one bytes= range with the credential and answers the daemon's bytes", async () => {
  const { calls, fetchFn } = fakeFetch(partial(0, 1));
  const client = new RosettaClient({ baseUrl: BASE, fetchFn, credential: GRANT });
  const range = await client.readAssetRange(VIDEO, { start: 0, end: 1 });
  assert.deepEqual(range, {
    bytes: MEMBER.slice(0, 2), start: 0, end: 1, total: MEMBER.length, mediaType: "video/mp4", etag: `"${DIGEST}"`,
  });
  assert.equal(calls[0].url, `${BASE}/api/assets/${DIGEST}.mp4`);
  const headers = new Headers(calls[0].init.headers);
  assert.equal(headers.get("range"), "bytes=0-1");
  assert.equal(headers.get("authorization"), `Rosetta-Grant ${GRANT.grant}`);

  // An ask past the end is answered to the end, which covers it.
  const { fetchFn: clamped } = fakeFetch(partial(990, 999));
  const tail = await new RosettaClient({ baseUrl: BASE, fetchFn: clamped }).readAssetRange(VIDEO, { start: 990, end: 5000 });
  assert.deepEqual([tail.start, tail.end, tail.total, tail.bytes.length], [990, 999, 1000, 10]);
});

test("a whole answer means the daemon does not serve byte ranges: its body is cancelled and the read throws", async () => {
  let cancelled = false;
  const { fetchFn } = fakeFetch(() => ({
    status: 200,
    body: new ReadableStream({
      pull: (controller) => controller.enqueue(MEMBER),
      cancel: () => { cancelled = true; },
    }),
    headers: { "content-type": "video/mp4" },
  }));
  const client = new RosettaClient({ baseUrl: BASE, fetchFn });
  await assert.rejects(client.readAssetRange(VIDEO, { start: 0, end: 1 }), (error) => {
    assert.ok(error instanceof ApiRequestError);
    assert.equal(error.status, 200);
    assert.equal(error.code, null);
    assert.match(error.message, /does not serve byte ranges/);
    return true;
  });
  assert.equal(cancelled, true);
});

test("a 416, and a 206 that does not cover the ask, are refused", async () => {
  const unsatisfiable = () => ({
    status: 416,
    body: JSON.stringify({ error: { code: "bad_request", message: "range not satisfiable" } }),
    headers: { "content-range": `bytes */${MEMBER.length}` },
  });
  const { fetchFn } = fakeFetch(unsatisfiable);
  await assert.rejects(new RosettaClient({ baseUrl: BASE, fetchFn }).readAssetRange(VIDEO, { start: 1000, end: 1001 }),
    (error) => error instanceof ApiRequestError && error.status === 416 && error.code === "bad_request");

  for (const [label, answer] of [
    ["a shorter range", partial(0, 0)],
    ["another range", partial(5, 6)],
    ["no Content-Range", partial(0, 1, { contentRange: null })],
    ["an unsatisfied Content-Range on a 206", partial(0, 1, { contentRange: `bytes */${MEMBER.length}` })],
    ["a body shorter than its range", partial(0, 1, { sent: MEMBER.slice(0, 1) })],
  ]) {
    const { fetchFn: answered } = fakeFetch(() => {
      const reply = answer();
      if (reply.headers["content-range"] === null) delete reply.headers["content-range"];
      return reply;
    });
    await assert.rejects(new RosettaClient({ baseUrl: BASE, fetchFn: answered }).readAssetRange(VIDEO, { start: 0, end: 1 }),
      (error) => error instanceof ApiRequestError && error.status === 206, label);
  }
});

test("an ask over the bound, or not a range, throws before any request", async () => {
  const { calls, fetchFn } = fakeFetch(() => ({ status: 200, body: "" }));
  const client = new RosettaClient({ baseUrl: BASE, fetchFn });
  for (const range of [{ start: 0, end: MAX_RANGE_BYTES }, { start: 5, end: 4 }, { start: -1, end: 2 }, { start: 0.5, end: 2 },
    { start: 0, end: Number.NaN }]) {
    await assert.rejects(client.readAssetRange(VIDEO, range), RangeError, JSON.stringify(range));
  }
  assert.equal(calls.length, 0);
  // Exactly the bound is asked.
  await assert.rejects(client.readAssetRange(VIDEO, { start: 0, end: MAX_RANGE_BYTES - 1 }), /does not serve byte ranges/);
  assert.equal(new Headers(calls[0].init.headers).get("range"), `bytes=0-${MAX_RANGE_BYTES - 1}`);
  assert.equal(MAX_RANGE_BYTES, 16 * 1024 * 1024);
});

test("a member on another origin is never asked", async () => {
  const { calls, fetchFn } = fakeFetch(partial(0, 1));
  const client = new RosettaClient({ baseUrl: BASE, fetchFn, credential: GRANT });
  for (const url of [`http://elsewhere.example/api/assets/${DIGEST}.mp4`, `file:///api/assets/${DIGEST}.mp4`]) {
    await assert.rejects(client.readAssetRange({ ...VIDEO, url }, { start: 0, end: 1 }), /unsupported address/);
  }
  assert.equal(calls.length, 0);
});

test("a video's address is this daemon's own, for mp4 and quicktime alone, and carries no credential", () => {
  const client = new RosettaClient({ baseUrl: `${BASE}/`, credential: GRANT });
  assert.equal(client.mediaAssetUrl(VIDEO), `${BASE}/api/assets/${DIGEST}.mp4`);
  const mov = { ...VIDEO, url: `/api/assets/${DIGEST}.mov`, media_type: "video/quicktime" };
  assert.equal(client.mediaAssetUrl(mov), `${BASE}/api/assets/${DIGEST}.mov`);
  assert.equal(client.mediaAssetUrl({ ...VIDEO, url: `${BASE}/api/assets/${DIGEST}.mp4` }), `${BASE}/api/assets/${DIGEST}.mp4`);
  for (const asset of [
    { ...VIDEO, media_type: "image/png", url: `/api/assets/${DIGEST}.png` },
    { ...VIDEO, media_type: "video/webm" },
    { ...VIDEO, url: `http://elsewhere.example/api/assets/${DIGEST}.mp4` },
    { ...VIDEO, url: `file:///api/assets/${DIGEST}.mp4` },
  ]) {
    assert.equal(client.mediaAssetUrl(asset), null, asset.url);
  }
  assert.doesNotMatch(client.mediaAssetUrl(VIDEO), /grant|token|authorization|\?/i);
});
