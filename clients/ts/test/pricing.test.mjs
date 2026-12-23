// RosettaClient's price calls: what the daemon prices with, and a newer price
// file for it. The file's hash covers its exact text, so the client must send
// that text and nothing it made of it.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { ApiRequestError, PROTOCOL_VERSION, RosettaClient } from "../dist/index.js";

const golden = JSON.parse(
  readFileSync(new URL("../../../crates/protocol/tests/golden/wire.json", import.meta.url), "utf8"),
);

function clientAnswering(status, body) {
  const calls = [];
  const fetchFn = async (url, init) => {
    calls.push({ url, init });
    return new Response(JSON.stringify(body), {
      status,
      headers: { "x-rosetta-protocol-version": String(PROTOCOL_VERSION) },
    });
  };
  const credential = { kind: "bearer", token: "a-token" };
  return { calls, client: new RosettaClient({ baseUrl: "http://127.0.0.1:4641", fetchFn, credential }) };
}

test("a price file goes out as its exact text", async () => {
  const file = '{\n  "format": 1,\n  "hash": "00"\n}\n';
  const { calls, client } = clientAnswering(200, golden.pricing.book);
  assert.deepEqual(await client.adoptPrices(file), golden.pricing.book);
  assert.equal(`${calls[0].init.method} ${calls[0].url}`, "POST http://127.0.0.1:4641/api/pricing");
  assert.equal(calls[0].init.body, file);
});

test("a refused price file keeps the daemon's reason", async () => {
  const message = "it has lost claude-opus-5";
  const { client } = clientAnswering(400, { error: { code: "bad_request", message } });
  await assert.rejects(client.adoptPrices("{}"), (error) => {
    assert.ok(error instanceof ApiRequestError);
    assert.match(error.message, /it has lost claude-opus-5/);
    return true;
  });
});
