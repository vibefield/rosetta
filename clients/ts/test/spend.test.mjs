// RosettaClient.spend: the window and what is asked of it ride the query string
// exactly as `/api/spend` reads them, absent options stay absent, and the
// bearer rides along: the route spans sessions, so a grant never opens it.
import assert from "node:assert/strict";
import { test } from "node:test";

import { PROTOCOL_VERSION, RosettaClient } from "../dist/client.js";

const BASE = "http://127.0.0.1:4641";

const ANSWER = {
  as_of_ms: 86_401_000,
  since_ms: 1_000,
  until_ms: 86_401_000,
  prices: { name: "prices@2026-12-22+0123456789ab+calc3", date: "2026-12-22" },
  truncated: false,
  sessions: [],
};

test("spend asks for the window, its sessions comma-joined, and nothing it was not given", async () => {
  const calls = [];
  const client = new RosettaClient({
    baseUrl: BASE,
    fetchFn: async (url, init) => {
      calls.push({ url, init });
      return new Response(JSON.stringify(ANSWER), {
        status: 200,
        headers: { "x-rosetta-protocol-version": String(PROTOCOL_VERSION) },
      });
    },
    credential: { kind: "bearer", token: "t".repeat(32) },
  });
  assert.deepEqual(await client.spend({ sinceMs: 1_000 }), ANSWER);
  assert.equal(calls[0].url, `${BASE}/api/spend?since_ms=1000`);
  assert.equal(new Headers(calls[0].init.headers).get("authorization"), `Bearer ${"t".repeat(32)}`);
  await client.spend({
    sinceMs: 0,
    untilMs: 86_401_000,
    stepMs: 30_000,
    sessions: ["s1", "s2"],
    split: "kind",
    members: true,
    worked: true,
  });
  const url = new URL(calls[1].url);
  assert.equal(url.pathname, "/api/spend");
  assert.deepEqual(Object.fromEntries(url.searchParams), {
    since_ms: "0",
    until_ms: "86401000",
    step_ms: "30000",
    sessions: "s1,s2",
    split: "kind",
    members: "true",
    worked: "true",
  });
});
