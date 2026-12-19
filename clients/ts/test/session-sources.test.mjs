// RosettaClient.sessionSources: whether each session's agent still holds its
// own transcript. It needs the daemon's bearer, asks one route, and its answer
// here is the wire golden's.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  ApiRequestError,
  MAX_SESSION_SOURCES,
  PROTOCOL_VERSION,
  RosettaClient,
  UnauthorizedError,
} from "../dist/index.js";

const BASE = "http://127.0.0.1:4641";
const BEARER = { kind: "bearer", token: "a-token" };
const golden = JSON.parse(
  readFileSync(new URL("../../../crates/protocol/tests/golden/wire.json", import.meta.url), "utf8"),
);

function fakeFetch(answer = () => ({})) {
  const calls = [];
  const fetchFn = async (url, init) => {
    calls.push({ url, init });
    const { status = 200, body = {}, headers = {} } = answer(url, init) ?? {};
    return new Response(typeof body === "string" ? body : JSON.stringify(body), {
      status,
      headers: { "x-rosetta-protocol-version": String(PROTOCOL_VERSION), ...headers },
    });
  };
  return { calls, fetchFn };
}

test("it asks the one route with the ids joined, the bearer, and fresh only when asked", async () => {
  const { calls, fetchFn } = fakeFetch(() => ({ body: golden.session_sources }));
  const client = new RosettaClient({ baseUrl: BASE, fetchFn, credential: BEARER });
  const answer = await client.sessionSources(["c41e", "7d02", "e9b3"]);
  assert.deepEqual(answer, golden.session_sources);
  // The three verdicts stay three: "cannot say" is null, never false.
  assert.deepEqual(answer.sources.map((source) => source.present), [true, false, null]);
  await client.sessionSources(["c41e"], { fresh: true });
  await client.sessionSources(["c41e"], { fresh: false });
  assert.deepEqual(
    calls.map((call) => `${call.init.method ?? "GET"} ${call.url}`),
    [
      `GET ${BASE}/api/session-sources?session_id=c41e%2C7d02%2Ce9b3`,
      `GET ${BASE}/api/session-sources?session_id=c41e&fresh=1`,
      `GET ${BASE}/api/session-sources?session_id=c41e`,
    ],
  );
  for (const call of calls) {
    assert.equal(new Headers(call.init.headers).get("authorization"), "Bearer a-token");
    assert.equal(call.init.body, undefined);
  }
});

test("no id asks nothing, and more ids than a call takes are refused before any request", async () => {
  const { calls, fetchFn } = fakeFetch();
  const client = new RosettaClient({ baseUrl: BASE, fetchFn, credential: BEARER });
  assert.deepEqual(await client.sessionSources([]), { sources: [] });
  const many = Array.from({ length: MAX_SESSION_SOURCES + 1 }, (_, index) => `s${index}`);
  assert.throws(() => client.sessionSources(many), RangeError);
  assert.equal(calls.length, 0);
  await client.sessionSources(many.slice(1));
  assert.equal(calls.length, 1);
});

test("a grant is refused, and a daemon before the route answers a bare 404", async () => {
  const grant = { kind: "grant", grant: "eyJ2IjoxfQ.bWFj" };
  const { fetchFn: refused } = fakeFetch(() => ({ status: 401, body: "", headers: { "x-rosetta-auth": "wrong-route" } }));
  const withGrant = new RosettaClient({ baseUrl: BASE, fetchFn: refused, credential: grant });
  await assert.rejects(
    withGrant.sessionSources(["c41e"]),
    (error) => error instanceof UnauthorizedError && error.reason === "wrong-route",
  );
  // An older daemon has no such route: the caller sees a 404 with no code,
  // and knows nothing about any session.
  const { fetchFn: old } = fakeFetch(() => ({ status: 404, body: "" }));
  const older = new RosettaClient({ baseUrl: BASE, fetchFn: old, credential: BEARER });
  await assert.rejects(
    older.sessionSources(["c41e"]),
    (error) => error instanceof ApiRequestError && error.status === 404 && error.code === null,
  );
});
