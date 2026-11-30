// RosettaClient's store calls: the list of stores, one store's sessions, the
// reload of the enrollment record and the delete of one store. They need the
// daemon's bearer, and every answer here is the wire golden's.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { ApiRequestError, PROTOCOL_VERSION, RosettaClient, UnauthorizedError } from "../dist/index.js";

const BASE = "http://127.0.0.1:4641";
const BEARER = { kind: "bearer", token: "a-token" };
const golden = JSON.parse(
  readFileSync(new URL("../../../crates/protocol/tests/golden/wire.json", import.meta.url), "utf8"),
);

/** Answers each request with `answer(url, init)`: `{ status, body, headers }`.
 * A string body is sent as it is. */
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

const refusal = (status, code, message) => () => ({ status, body: { error: { code, message } } });

test("the store calls ask their exact routes and methods, with the bearer and no body", async () => {
  const { calls, fetchFn } = fakeFetch((url) => ({
    body: url.endsWith("/api/stores")
      ? golden.stores_response
      : url.includes("/sessions")
        ? golden.store_sessions
        : url.includes("/enrollment/reload")
          ? golden.reload_response
          : golden.delete_store_response,
  }));
  const client = new RosettaClient({ baseUrl: BASE, fetchFn, credential: BEARER });
  assert.deepEqual(await client.stores(), golden.stores_response);
  assert.deepEqual(await client.storeSessions("beta", { limit: 5000, cursor: "c/2" }), golden.store_sessions);
  await client.storeSessions("_legacy");
  assert.deepEqual(await client.reloadEnrollment({ waitMs: 2000 }), golden.reload_response);
  await client.reloadEnrollment();
  assert.deepEqual(await client.deleteStore("beta"), golden.delete_store_response);
  await client.deleteStore("a b/c");
  assert.deepEqual(
    calls.map((call) => `${call.init.method ?? "GET"} ${call.url}`),
    [
      `GET ${BASE}/api/stores`,
      `GET ${BASE}/api/stores/beta/sessions?limit=5000&cursor=c%2F2`,
      `GET ${BASE}/api/stores/_legacy/sessions`,
      `POST ${BASE}/api/enrollment/reload?wait_ms=2000`,
      `POST ${BASE}/api/enrollment/reload`,
      `POST ${BASE}/api/stores/beta/delete`,
      `POST ${BASE}/api/stores/a%20b%2Fc/delete`,
    ],
  );
  for (const call of calls) {
    assert.equal(new Headers(call.init.headers).get("authorization"), "Bearer a-token");
    assert.equal(call.init.body, undefined);
  }
});

test("a reload's figures are on a deleted change alone, and an unmeasured size reads null", async () => {
  const { fetchFn } = fakeFetch((url) => ({
    body: url.includes("reload") ? golden.reload_response : { ...golden.delete_store_response, bytes: null },
  }));
  const client = new RosettaClient({ baseUrl: BASE, fetchFn, credential: BEARER });
  const reload = await client.reloadEnrollment();
  for (const store of reload.stores) {
    assert.equal("sessions" in store, store.change === "deleted", store.name);
    assert.equal("bytes" in store, store.change === "deleted", store.name);
  }
  assert.deepEqual(reload.selected.map((row) => row.state), ["listed"]);
  assert.equal((await client.deleteStore("beta")).bytes, null);
});

test("the daemon's refusals reach the caller with their codes", async () => {
  const cases = [
    [(c) => c.storeSessions("nobody"), refusal(404, "not_found", "no store nobody"), 404, "not_found"],
    [(c) => c.deleteStore("beta"), refusal(409, "invalid_transition", "the record still names beta"), 409, "invalid_transition"],
    [(c) => c.deleteStore("_home"), refusal(400, "bad_request", "_home is never deleted"), 400, "bad_request"],
    [(c) => c.reloadEnrollment(), refusal(400, "bad_request", "--enroll: stores[0]: no sources"), 400, "bad_request"],
    [(c) => c.reloadEnrollment(), refusal(409, "invalid_transition", "the record's format changed"), 409, "invalid_transition"],
    [(c) => c.stores(), refusal(503, "shutting_down", "stopping"), 503, "shutting_down"],
  ];
  for (const [call, answer, status, code] of cases) {
    const { fetchFn } = fakeFetch(answer);
    const client = new RosettaClient({ baseUrl: BASE, fetchFn, credential: BEARER });
    await assert.rejects(call(client), (error) => {
      assert.ok(error instanceof ApiRequestError);
      assert.equal(error.status, status);
      assert.equal(error.code, code);
      return true;
    });
  }
  // The refusal line of a record the daemon would not apply is the message.
  const { fetchFn } = fakeFetch(refusal(400, "bad_request", "--enroll: stores[0]: no sources"));
  const client = new RosettaClient({ baseUrl: BASE, fetchFn, credential: BEARER });
  await assert.rejects(client.reloadEnrollment(), { message: "--enroll: stores[0]: no sources" });
});

test("a grant is refused the store routes, and a daemon before stores answers a bare 404", async () => {
  const grant = { kind: "grant", grant: "eyJ2IjoxfQ.bWFj" };
  const { fetchFn: refused } = fakeFetch(() => ({ status: 401, body: "", headers: { "x-rosetta-auth": "wrong-route" } }));
  const withGrant = new RosettaClient({ baseUrl: BASE, fetchFn: refused, credential: grant });
  for (const call of [() => withGrant.stores(), () => withGrant.storeSessions("beta"), () => withGrant.reloadEnrollment(),
    () => withGrant.deleteStore("beta")]) {
    await assert.rejects(call(), (error) => error instanceof UnauthorizedError && error.reason === "wrong-route");
  }
  // An older daemon has no such route: the caller sees a 404 with no code and
  // restarts it with the record instead.
  const { fetchFn: old } = fakeFetch(() => ({ status: 404, body: "" }));
  const older = new RosettaClient({ baseUrl: BASE, fetchFn: old, credential: BEARER });
  await assert.rejects(older.reloadEnrollment(), (error) =>
    error instanceof ApiRequestError && error.status === 404 && error.code === null && error.name === "ApiRequestError",
  );
});
