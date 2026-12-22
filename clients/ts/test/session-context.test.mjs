// RosettaClient.sessionContext: what a session's context window holds, by
// part. It asks one route with the credential it was given, and its answers
// here are the wire golden's.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { ApiRequestError, PROTOCOL_VERSION, RosettaClient } from "../dist/index.js";

const BASE = "http://127.0.0.1:4641";
const golden = JSON.parse(
  readFileSync(new URL("../../../crates/protocol/tests/golden/wire.json", import.meta.url), "utf8"),
);

function clientOver(answers, credential = { kind: "bearer", token: "a-token" }) {
  const calls = [];
  const fetchFn = async (url, init) => {
    calls.push({ url, init });
    const { status = 200, body = "" } = answers.shift();
    return new Response(typeof body === "string" ? body : JSON.stringify(body), {
      status,
      headers: { "x-rosetta-protocol-version": String(PROTOCOL_VERSION) },
    });
  };
  return { calls, client: new RosettaClient({ baseUrl: BASE, fetchFn, credential }) };
}

test("it asks the session's route, and the parts of a reading add up to what the model counted", async () => {
  const { calls, client } = clientOver([{ body: golden.session_context }]);
  const answer = await client.sessionContext("a/b");
  assert.deepEqual(answer, golden.session_context);
  assert.equal(answer.status, "read");
  const { reading } = answer;
  assert.deepEqual(reading.parts.map((part) => part.id), ["system", "mcp", "skills", "instructions", "conversation"]);
  assert.equal(reading.parts.reduce((sum, part) => sum + (part.tokens ?? 0), 0), reading.used_tokens);
  assert.deepEqual(calls.map((call) => `${call.init.method ?? "GET"} ${call.url}`), [
    `GET ${BASE}/api/sessions/a%2Fb/context`,
  ]);
  assert.equal(new Headers(calls[0].init.headers).get("authorization"), "Bearer a-token");
});

test("a session's own grant opens it, and an answer without a window is an answer", async () => {
  const grant = "eyJ2IjoxfQ.bWFj";
  const { calls, client } = clientOver(
    golden.session_context_unavailable.map((body) => ({ body })),
    { kind: "grant", grant },
  );
  const reasons = [];
  for (const _ of golden.session_context_unavailable) {
    const answer = await client.sessionContext("s1");
    assert.equal(answer.status, "unavailable");
    reasons.push([answer.reason, answer.retryable]);
  }
  assert.deepEqual(reasons, [["unsupported", false], ["missing", true], ["uncounted", true], ["unreadable", true]]);
  assert.equal(new Headers(calls[0].init.headers).get("authorization"), `Rosetta-Grant ${grant}`);
});

test("a daemon before the route answers a bare 404", async () => {
  const { client } = clientOver([{ status: 404 }]);
  await assert.rejects(
    client.sessionContext("s1"),
    (error) => error instanceof ApiRequestError && error.status === 404 && error.code === null,
  );
});
