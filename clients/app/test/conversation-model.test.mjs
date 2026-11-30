// The conversation view's ground: where every row stands, which rows carry the
// agent's lead, a row's estimated height, the reader's rules for a turn's state
// and parts, rosetta's own default words, and the synthetic conversation the
// view, its bench and a host's catalog draw it with.
//
// Pure: no DOM, no daemon. The demo's port is the only "daemon" here.
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { crc32, inflateSync } from "node:zlib";
import { ApiRequestError, CursorExpiredError } from "../../ts/client.ts";
import { importGraph } from "./support/import-graph.mjs";
import {
  conversationLeads,
  conversationRowsAfter,
  conversationRowsOf,
  estimateRowHeight,
  knownParts,
  turnStateOf,
} from "../../room/src/conversation/model.ts";
import { isTurnsUnsupported, TURNS_UNSUPPORTED_ERROR } from "../../room/src/conversation/ports.ts";
import {
  CONVERSATION_WORDS,
  defaultOutcomeWords,
  defaultRequestWords,
  defaultRunWords,
} from "../../room/src/conversation/words.ts";
import { createConversationDemo } from "../../room/src/fixtures/index.ts";

const SRC = fileURLToPath(new URL("../../room/src/", import.meta.url));
const MINUTE = 60_000;
const DAY = 86_400_000;
const T0 = Date.UTC(2026, 0, 5, 10, 0);
/** Calendar days in a fixed zone (UTC), so no test depends on the machine's. */
const dayOf = (at) => new Date(at).toISOString().slice(0, 10);
const keys = (rows) => rows.map((row) => row.key);
const rowsOf = (sessions, o = {}) => conversationRowsOf({ sessions, items: o.items ?? [], dayOf, tail: o.tail ?? false });

/* ── where every row stands ──────────────────────────────────────────── */

test("a chain of two sessions: a boundary per session, then per turn its day row (on a change) and its turn row", () => {
  const rows = rowsOf([
    { sessionId: "s1", turns: [{ key: "a", first_at: T0 }, { key: "b", first_at: T0 + MINUTE }] },
    { sessionId: "s2", turns: [{ key: "c", first_at: T0 + DAY }, { key: "d", first_at: T0 + DAY + MINUTE }] },
  ]);
  assert.deepEqual(keys(rows), ["b:s1", "d:s1:a", "t:s1:a", "t:s1:b", "b:s2", "d:s2:c", "t:s2:c", "t:s2:d"]);
  assert.deepEqual(rows[0], { kind: "boundary", key: "b:s1", sessionId: "s1" });
  assert.deepEqual(rows[1], { kind: "day", key: "d:s1:a", sessionId: "s1", turnKey: "a" });
  assert.deepEqual(rows[2], { kind: "turn", key: "t:s1:a", sessionId: "s1", turnKey: "a" });
});

test("a day row stands on the chain's first turn and on a change of day only, across sessions too", () => {
  const rows = rowsOf([
    { sessionId: "s1", turns: [{ key: "a", first_at: T0 }, { key: "b", first_at: T0 + 3 * 60 * MINUTE }] },
    { sessionId: "s2", turns: [{ key: "c", first_at: T0 + 4 * 60 * MINUTE }, { key: "e", first_at: T0 + 2 * DAY }] },
  ]);
  assert.deepEqual(keys(rows), ["b:s1", "d:s1:a", "t:s1:a", "t:s1:b", "b:s2", "t:s2:c", "d:s2:e", "t:s2:e"],
    "a session that starts on the day the last one ended draws no day row");
  // The zone decides the day: the same two instants fall on one day in UTC and
  // on two days in a zone ten hours ahead.
  const evening = Date.UTC(2026, 0, 5, 12);
  const later = Date.UTC(2026, 0, 5, 15);
  const sessions = [{ sessionId: "s", turns: [{ key: "x", first_at: evening }, { key: "y", first_at: later }] }];
  assert.deepEqual(keys(rowsOf(sessions)), ["b:s", "d:s:x", "t:s:x", "t:s:y"]);
  const ahead = (at) => new Date(at + 10 * 60 * MINUTE).toISOString().slice(0, 10);
  assert.deepEqual(keys(conversationRowsOf({ sessions, items: [], dayOf: ahead, tail: false })),
    ["b:s", "d:s:x", "t:s:x", "d:s:y", "t:s:y"]);
});

test("a turn with no time takes the time of the turn before it; a first turn with no time draws no day row", () => {
  assert.deepEqual(keys(rowsOf([{ sessionId: "s", turns: [
    { key: "a", first_at: T0 }, { key: "b", first_at: null }, { key: "c", first_at: T0 + DAY },
  ] }])), ["b:s", "d:s:a", "t:s:a", "t:s:b", "d:s:c", "t:s:c"]);
  assert.deepEqual(keys(rowsOf([{ sessionId: "s", turns: [
    { key: "x", first_at: null }, { key: "y", first_at: T0 }, { key: "z", first_at: null },
  ] }])), ["b:s", "t:s:x", "d:s:y", "t:s:y", "t:s:z"]);
  // An item is placed by that borrowed time: after `c`, whose time is `b`'s.
  const items = [{ key: "late", at: T0 + DAY + 1, side: "agent" }];
  assert.deepEqual(keys(rowsOf([{ sessionId: "s", turns: [
    { key: "a", first_at: T0 }, { key: "b", first_at: T0 + DAY }, { key: "c", first_at: null }, { key: "d", first_at: T0 + 2 * DAY },
  ] }], { items })), ["b:s", "d:s:a", "t:s:a", "d:s:b", "t:s:b", "t:s:c", "i:late", "d:s:d", "t:s:d"]);
});

test("a host's items stand by time: after the last turn at or before them, a tie in the host's order", () => {
  const sessions = [
    { sessionId: "s1", turns: [{ key: "a", first_at: T0 }, { key: "b", first_at: T0 + 10 * MINUTE }] },
    { sessionId: "s2", turns: [{ key: "c", first_at: T0 + 20 * MINUTE }] },
  ];
  const items = [
    { key: "second", at: T0 + 12 * MINUTE, side: "agent" },
    { key: "first", at: T0 + 10 * MINUTE, side: "person" },     // after the same row as `second`, earlier, given later
    { key: "same", at: T0 + 12 * MINUTE, side: "none" },        // `second`'s time: the host's order
    { key: "early", at: T0 - MINUTE, side: "agent" },
    { key: "last", at: T0 + 30 * MINUTE, side: "agent" },
  ];
  const rows = rowsOf(sessions, { items, tail: true });
  assert.deepEqual(keys(rows), [
    "b:s1", "i:early", "d:s1:a", "t:s1:a", "t:s1:b", "i:first", "i:second", "i:same", "b:s2", "t:s2:c", "i:last", "tail",
  ]);
  assert.deepEqual(keys(rowsOf(sessions, { items: [items[2], items[0]] })).filter((key) => key.startsWith("i:")),
    ["i:same", "i:second"], "two items of one time keep the host's order");
  assert.deepEqual(rows[1], { kind: "item", key: "i:early", itemKey: "early" });
  assert.deepEqual(rows.at(-1), { kind: "tail", key: "tail" });
  // An item at exactly a turn's time stands after that turn.
  assert.deepEqual(keys(rowsOf(sessions, { items: [{ key: "tie", at: T0 + 20 * MINUTE, side: "agent" }] })),
    ["b:s1", "d:s1:a", "t:s1:a", "t:s1:b", "b:s2", "t:s2:c", "i:tie"]);
  // Times out of order still answer "the last turn at or before".
  assert.deepEqual(keys(rowsOf([{ sessionId: "s", turns: [
    { key: "a", first_at: T0 }, { key: "b", first_at: T0 + 30 * MINUTE }, { key: "c", first_at: T0 + 5 * MINUTE },
  ] }], { items: [{ key: "x", at: T0 + 10 * MINUTE, side: "agent" }] })),
    ["b:s", "d:s:a", "t:s:a", "t:s:b", "t:s:c", "i:x"]);
});

test("the tail is last when asked and absent when not; an empty chain has only items and the tail", () => {
  const sessions = [{ sessionId: "s", turns: [{ key: "a", first_at: T0 }] }];
  assert.equal(rowsOf(sessions, { tail: false }).some((row) => row.kind === "tail"), false);
  assert.equal(rowsOf(sessions, { tail: true }).at(-1).key, "tail");
  assert.deepEqual(rowsOf([]), []);
  assert.deepEqual(keys(rowsOf([], { tail: true })), ["tail"]);
  assert.deepEqual(keys(rowsOf([], { items: [{ key: "hello", at: T0, side: "agent" }], tail: true })), ["i:hello", "tail"]);
  // A session with no turn yet still has its boundary; items stand after it.
  assert.deepEqual(keys(rowsOf([{ sessionId: "s", turns: [] }], { items: [{ key: "x", at: T0, side: "none" }] })), ["b:s", "i:x"]);
});

/* ── the rows grown as turns arrive ──────────────────────────────────── */

/** A seeded stream of numbers in [0, 1). */
function seededRandom(seed) {
  let state = seed >>> 0;
  return () => {
    state = (Math.imul(state, 1664525) + 1013904223) >>> 0;
    return state / 2 ** 32;
  };
}

test("rows grown as turns arrive are conversationRowsOf's, whatever the items, the times and the tail", () => {
  for (let seed = 1; seed <= 60; seed += 1) {
    const next = seededRandom(seed);
    let clock = T0;
    let n = 0;
    const turn = () => {
      clock += next() < 0.2 ? DAY : next() < 0.1 ? -30 * MINUTE : 7 * MINUTE;
      n += 1;
      return { key: `k${n}`, first_at: next() < 0.15 ? null : clock };
    };
    const sessions = [];
    for (let s = 0; s < 1 + Math.floor(next() * 3); s += 1) {
      sessions.push({ sessionId: `s${s}`, turns: Array.from({ length: Math.floor(next() * 4) }, turn) });
    }
    const items = Array.from({ length: Math.floor(next() * 5) }, (_, i) => ({
      key: `it${i}`, at: T0 + Math.floor(next() * 40) * 30 * MINUTE, side: "agent",
    }));
    const tail = next() < 0.5;
    let made = null;
    for (let step = 0; step < 25; step += 1) {
      const input = { sessions: sessions.map((session) => ({ ...session })), items, dayOf, tail };
      made = conversationRowsAfter(made, input);
      assert.deepEqual(made.rows, conversationRowsOf(input), `seed ${seed}, step ${step}`);
      // One or two turns arrive at the end of the chain's last session; now and
      // then another session is reached, or a turn's time is read again.
      const last = sessions.at(-1);
      const roll = next();
      if (roll < 0.06) sessions.push({ sessionId: `s${sessions.length}`, turns: [turn()] });
      else if (roll < 0.1 && last.turns.length > 0) last.turns = last.turns.map((each, i) => (i === 0 ? { ...each, first_at: clock } : each));
      else last.turns = [...last.turns, ...Array.from({ length: 1 + Math.floor(next() * 2) }, turn)];
    }
  }
});

test("an arriving turn reads the day of the new turn alone, at 5,000 turns as at 200", () => {
  const calls = { n: 0 };
  const counted = (at) => { calls.n += 1; return dayOf(at); };
  const items = [];   // the host's same items: another array is other items
  for (const size of [200, 5000]) {
    const turns = Array.from({ length: size }, (_, i) => ({ key: `k${i}`, first_at: T0 + i * MINUTE }));
    let made = conversationRowsAfter(null, { sessions: [{ sessionId: "s", turns }], items, dayOf: counted, tail: true });
    calls.n = 0;
    const grown = [...turns, { key: "new", first_at: T0 + size * MINUTE }];
    made = conversationRowsAfter(made, { sessions: [{ sessionId: "s", turns: grown }], items, dayOf: counted, tail: true });
    assert.ok(calls.n <= 2, `${size} turns: an arrival read ${calls.n} days`);
    assert.deepEqual(keys(made.rows.slice(-2)), ["t:s:new", "tail"]);
  }
});

/* ── the agent's lead ────────────────────────────────────────────────── */

test("the lead draws once per run of the agent's rows, again after a day row or a person's row", () => {
  const row = (kind, key) => ({ kind, key });
  const rows = [
    row("boundary", "b:s"), row("day", "d:1"),
    row("turn", "t:prompted"),      // a prompt, then the agent's parts: the lead is inside, after the prompt
    row("item", "i:a1"), row("item", "i:a2"),   // two of the agent's items after it: no lead
    row("day", "d:2"), row("item", "i:a3"),     // a day row breaks the run
    row("item", "i:p"), row("item", "i:a4"),    // so does a person's item
    row("turn", "t:bare"),          // a turn with no prompt after the agent's row: no lead
    row("turn", "t:waiting"),       // a prompt with no part yet: no lead, and it ends on the person
    row("item", "i:a5"),
    row("item", "i:none"), row("turn", "t:after-none"),   // an item that is no one's breaks the run too
  ];
  const SIDES = {
    "t:prompted": ["person", "agent"], "t:bare": ["agent", "agent"], "t:waiting": ["person", "person"],
    "t:after-none": ["agent", "agent"], "i:p": ["person", "person"], "i:none": ["none", "none"],
  };
  const sideOf = (each) => {
    const [first, last] = SIDES[each.key] ?? (each.kind === "item" ? ["agent", "agent"] : ["none", "none"]);
    return { first, last };
  };
  assert.deepEqual([...conversationLeads(rows, sideOf)], ["t:prompted", "i:a3", "i:a4", "i:a5", "t:after-none"]);
  assert.deepEqual([...conversationLeads([], sideOf)], []);
});

/* ── a row's height before it is measured ────────────────────────────── */

test("a row's estimate: 48 + 0.35 × the preview for a turn, 28 for a day or a boundary", () => {
  assert.equal(estimateRowHeight({ kind: "turn", key: "t:s:a" }, 100), 83);
  assert.equal(estimateRowHeight({ kind: "turn", key: "t:s:a" }, 0), 48);
  assert.equal(estimateRowHeight({ kind: "turn", key: "t:s:a" }, 160), 104);
  assert.equal(estimateRowHeight({ kind: "day", key: "d:s:a" }, 160), 28);
  assert.equal(estimateRowHeight({ kind: "boundary", key: "b:s" }, 0), 28);
  assert.equal(estimateRowHeight({ kind: "item", key: "i:x" }, 0), 48);
  assert.equal(estimateRowHeight({ kind: "tail", key: "tail" }, 0), 48);
});

/* ── the reader's rules ──────────────────────────────────────────────── */

test("a turn's state reads as itself when known, and as unknown when not", () => {
  for (const state of ["finished", "failed", "stopped", "cut_off", "open", "unknown"]) assert.equal(turnStateOf(state), state);
  for (const state of ["paused", "", "FINISHED", "toString", "__proto__"]) assert.equal(turnStateOf(state), "unknown", state);
});

test("a part this build does not know is skipped; with none skipped the same array comes back", () => {
  const reply = { kind: "reply", row: { timeline_id: "r1" } };
  const run = { kind: "run", run: { first_ordinal: 2, last_ordinal: 3 } };
  const vote = { kind: "vote", row: { timeline_id: "v1" } };
  assert.deepEqual(knownParts([reply, vote, run]), [reply, run]);
  const known = [reply, run, { kind: "request", row: {} }, { kind: "compaction", row: {} }];
  assert.equal(knownParts(known), known);
  assert.deepEqual(knownParts([]), []);
});

test("the client's unsupported error is told by its name", () => {
  const unsupported = Object.assign(new Error("no turn reads"), { name: TURNS_UNSUPPORTED_ERROR });
  assert.equal(isTurnsUnsupported(unsupported), true);
  assert.equal(isTurnsUnsupported(new Error("TurnsUnsupportedError")), false);
  assert.equal(isTurnsUnsupported(new CursorExpiredError("expired")), false);
  assert.equal(isTurnsUnsupported({ code: "not_found", message: "no", name: TURNS_UNSUPPORTED_ERROR }), false);
});

/* ── rosetta's own words ─────────────────────────────────────────────── */

const run = (o = {}) => ({
  first_ordinal: 2, last_ordinal: 9, first_at: null, last_at: null, tools: 0, mcp: [], kinds: [], thoughts: 0,
  failed: 0, running: 0, media: [], media_omitted: 0, ...o,
});
const kinds = (...pairs) => pairs.map(([kind, count]) => ({ kind, count }));

test("a run's default words: the room's nouns, acts before looks, larger counts first, ties in the run's order", () => {
  assert.equal(defaultRunWords(run({ tools: 10, kinds: kinds(["file_read", 3], ["shell", 5], ["file_change", 2]) })),
    "2 edits · 5 commands · 3 reads");
  assert.equal(defaultRunWords(run({ tools: 4, kinds: kinds(["file_read", 2], ["file_search", 2]) })), "2 reads · 2 searches");
  assert.equal(defaultRunWords(run({ tools: 4, kinds: kinds(["file_search", 2], ["file_read", 2]) })), "2 searches · 2 reads");
  assert.equal(defaultRunWords(run({ tools: 2, kinds: kinds(["file_read", 1], ["question", 1]) })), "1 question · 1 read");
});

test("a run's default words say what failed, fall back to its thoughts, and hide an empty run", () => {
  assert.equal(defaultRunWords(run({ tools: 6, failed: 1, kinds: kinds(["shell", 6]) })), "6 commands · 1 failed");
  assert.equal(defaultRunWords(run({ thoughts: 2 })), "2 thoughts");
  assert.equal(defaultRunWords(run({ thoughts: 1 })), "1 thought");
  assert.equal(defaultRunWords(run({ thoughts: 3, tools: 1, kinds: kinds(["file_read", 1]) })), "1 read", "thoughts are silent beside tools");
  assert.equal(defaultRunWords(run()), null);
  assert.equal(defaultRunWords(run({ failed: 1 })), "1 failed", "a run whose only fact is a failure still says it");
});

test("a run's default words count every call, an MCP server's too, and a kind this build does not know as a call", () => {
  assert.equal(defaultRunWords(run({ tools: 3, mcp: [{ server: "notes", calls: 2 }], kinds: kinds(["external", 2], ["file_read", 1]) })),
    "2 calls · 1 read");
  assert.equal(defaultRunWords(run({ tools: 1, kinds: kinds(["teleport", 1]) })), "1 call");
  assert.equal(defaultRunWords(run({ tools: 1, kinds: kinds(["file_read", 0], ["shell", 1]) })), "1 command");
});

test("a turn's outcome line, and a request's", () => {
  assert.equal(defaultOutcomeWords({ state: "failed", reason: "API Error: 529 Overloaded", at: 1 }), "The turn failed · API Error: 529 Overloaded");
  assert.equal(defaultOutcomeWords({ state: "failed", reason: null, at: 1 }), "The turn failed");
  assert.equal(defaultOutcomeWords({ state: "stopped", reason: "interrupted", at: 1 }), "Stopped");
  assert.equal(defaultOutcomeWords({ state: "cut_off", reason: null, at: null }), "Cut off");
  for (const state of ["finished", "open", "unknown", "later"]) assert.equal(defaultOutcomeWords({ state, reason: null, at: null }), null, state);
  const row = (body) => ({ timeline_id: "r", body });
  assert.equal(defaultRequestWords(row({ type: "tool_use", tool: { action: { type: "question", answers: [], questions: [
    { id: "q", prompt: { type: "inline", text: "Keep the old file?\nIt is still read." }, header: null, options: [], allow_multiple: false },
  ] } } })), "Keep the old file?");
  assert.equal(defaultRequestWords(row({ type: "tool_use", tool: { action: { type: "question", answers: [], questions: [] } } })),
    CONVERSATION_WORDS.request.question);
  assert.equal(defaultRequestWords(row({ type: "notice", notice: { type: "permission_requested", request_id: null, scope: "Bash" } })),
    "Permission requested · Bash");
  assert.equal(defaultRequestWords(row({ type: "notice", notice: { type: "permission_requested", request_id: null, scope: null } })),
    "Permission requested");
  assert.equal(defaultRequestWords(row({ type: "agent", text: null, attachments: [], citations: [] })), null);
});

test("the view's default words are one frozen object, taken from the room's own phrasing where it has one", () => {
  assert.deepEqual(CONVERSATION_WORDS, {
    label: "Conversation",
    reading: "Loading messages…",
    empty: "Nothing readable yet",
    catchingUp: "Catching up…",
    unavailable: { unsupported: "Conversations need a newer index", refused: "Could not open this conversation", closed: "This conversation was closed" },
    outcome: { failed: "The turn failed", stopped: "Stopped", cut_off: "Cut off" },
    compaction: "Context compacted",
    request: { question: "Asked a question", permission: "Permission requested" },
  });
  for (const value of [CONVERSATION_WORDS, CONVERSATION_WORDS.unavailable, CONVERSATION_WORDS.outcome, CONVERSATION_WORDS.request]) {
    assert.equal(Object.isFrozen(value), true);
  }
  const transcript = path.join(SRC, "components", "transcript");
  const said = readdirSync(transcript).filter((name) => name.endsWith(".tsx")).map((name) => readFileSync(path.join(transcript, name), "utf8")).join("\n");
  for (const words of [CONVERSATION_WORDS.reading, CONVERSATION_WORDS.empty, CONVERSATION_WORDS.compaction]) {
    assert.equal(said.includes(words), true, `the room says "${words}"`);
  }
});

/* ── the entry's start stays light ───────────────────────────────────── */

test("the ports, the model and the words reach no file viewer, chart, room context, mille or Radix", () => {
  const graph = importGraph(["conversation/ports.ts", "conversation/model.ts", "conversation/words.ts"].map((file) => path.join(SRC, file)));
  const rel = (file) => path.relative(SRC, file).split(path.sep).join("/");
  const reached = [];
  for (const file of graph.files) {
    const at = rel(file);
    if (at.startsWith("components/file-viewer/") && at !== "components/file-viewer/kinds.ts") reached.push(at);
    if (/(?:^|\/)charts\//.test(at) || at === "room-context.tsx") reached.push(at);
  }
  for (const name of graph.packages) if (/^@vibecook\/|^@radix-ui\//.test(name)) reached.push(name);
  assert.deepEqual(reached, []);
  assert.equal([...graph.files].map(rel).includes("lib/transcript/vocabulary.ts"), true, "the walk reached the words' one import");
});

/* ── the synthetic conversation ──────────────────────────────────────── */

async function read(demo, sessionId, o) {
  const client = await demo.sessionPort.open(sessionId);
  try {
    return { outline: await client.turnOutline(sessionId), page: await client.turns(sessionId, o ?? { limit: 100 }) };
  } finally {
    demo.sessionPort.close(sessionId);
  }
}

test("the demo is deterministic: the same seed gives the same outlines and pages, another seed another", async () => {
  const options = { turns: 30, sessions: 2, media: true, seed: 7 };
  const one = createConversationDemo(options);
  const two = createConversationDemo(options);
  assert.deepEqual(one.chain, ["c1", "c2"]);
  assert.deepEqual(two.chain, one.chain);
  for (const sessionId of one.chain) assert.deepEqual(await read(one, sessionId), await read(two, sessionId));
  const other = createConversationDemo({ ...options, seed: 8 });
  assert.notDeepEqual(await read(other, "c1"), await read(one, "c1"));
  // Times come from a fixed instant, or from `now`: the newest turn begins there.
  assert.deepEqual(await read(createConversationDemo(), "c1"), await read(createConversationDemo(), "c1"));
  const now = Date.UTC(2026, 10, 1, 9, 30);
  const { outline } = await read(createConversationDemo({ ...options, now }), "c2");
  assert.equal(outline.turns.at(-1).first_at, now);
  // The turns are shared out over the sessions, and every turn opens on a prompt.
  const counts = await Promise.all(one.chain.map(async (sessionId) => (await read(one, sessionId)).outline.turns.length));
  assert.deepEqual(counts, [15, 15]);
  for (const mark of (await read(one, "c1")).outline.turns) assert.equal(typeof mark.preview, "string");
});

test("the demo's turns page back to the first turn, oldest first, under one watermark", async () => {
  const demo = createConversationDemo({ turns: 45, seed: 3 });
  const client = await demo.sessionPort.open("c1");
  const outline = await client.turnOutline("c1");
  const first = await client.turns("c1");
  assert.equal(first.turns.length, 20);
  assert.equal(first.more_before, true);
  assert.equal(first.withheld, false);
  const second = await client.turns("c1", { before: first.turns[0].first_ordinal, watermark: first.watermark });
  const third = await client.turns("c1", { before: second.turns[0].first_ordinal, watermark: first.watermark });
  assert.deepEqual([second.turns.length, second.more_before, third.turns.length, third.more_before], [20, true, 5, false]);
  const paged = [...third.turns, ...second.turns, ...first.turns];
  assert.deepEqual(paged.map((turn) => turn.key), outline.turns.map((mark) => mark.key));
  for (const [index, turn] of paged.entries()) {
    const mark = outline.turns[index];
    assert.deepEqual([turn.first_ordinal, turn.last_ordinal, turn.first_at, turn.outcome.state],
      [mark.first_ordinal, mark.last_ordinal, mark.first_at, mark.state]);
    assert.notEqual(turn.prompt, null);
  }
  // `since` bounds the read from below.
  const since = await client.turns("c1", { since: outline.turns[40].first_ordinal, limit: 100 });
  assert.deepEqual([since.turns.length, since.more_before], [5, false]);
  await assert.rejects(client.turns("c1", { limit: 0 }), (error) => error instanceof ApiRequestError && error.status === 400);
  await assert.rejects(client.turns("nobody"), (error) => error instanceof ApiRequestError && error.code === "not_found");
  demo.sessionPort.close("c1");
});

test("a stale watermark rejects as CursorExpiredError, and a reset expires the one before it", async () => {
  const demo = createConversationDemo({ turns: 25 });
  const client = await demo.sessionPort.open("c1");
  const page = await client.turns("c1");
  await assert.rejects(client.turns("c1", { before: page.turns[0].first_ordinal, watermark: "0.0" }), CursorExpiredError);
  demo.reset();
  await assert.rejects(client.turns("c1", { before: page.turns[0].first_ordinal, watermark: page.watermark }), CursorExpiredError);
  const fresh = await client.turns("c1");
  assert.notEqual(fresh.watermark, page.watermark);
  demo.sessionPort.close("c1");
});

test("a run's rows are read inside its range, clamped to the turn, newest first by pages", async () => {
  const demo = createConversationDemo({ turns: 20, seed: 5 });
  const client = await demo.sessionPort.open("c1");
  const { turns } = await client.turns("c1", { limit: 100 });
  const turn = turns.find((each) => each.parts.some((part) => part.kind === "run" && part.run.last_ordinal - part.run.first_ordinal >= 2));
  assert.ok(turn, "the demo holds a run of three rows or more");
  const { run: digest } = turn.parts.find((part) => part.kind === "run");
  const range = (rows) => rows.map((row) => row.ordinal);
  const whole = await client.turnRows("c1", turn.key, { first: digest.first_ordinal, last: digest.last_ordinal });
  assert.deepEqual(range(whole.entries), Array.from({ length: digest.last_ordinal - digest.first_ordinal + 1 }, (_, i) => digest.first_ordinal + i));
  assert.equal(whole.cursor, null);
  const newest = await client.turnRows("c1", turn.key, { first: digest.first_ordinal, last: digest.last_ordinal, limit: 2 });
  assert.deepEqual(range(newest.entries), [digest.last_ordinal - 1, digest.last_ordinal]);
  assert.notEqual(newest.cursor, null);
  const older = await client.turnRows("c1", turn.key, { first: digest.first_ordinal, last: digest.last_ordinal, limit: 200, cursor: newest.cursor });
  assert.deepEqual(range(older.entries), range(whole.entries).slice(0, -2));
  const clamped = await client.turnRows("c1", turn.key, { first: 0, last: 1e9 });
  assert.deepEqual(range(clamped.entries).slice(0, 1), [turn.first_ordinal]);
  assert.equal(clamped.entries.at(-1).ordinal, turn.last_ordinal);
  await assert.rejects(client.turnRows("c1", "no-such-turn"), (error) => error instanceof ApiRequestError && error.code === "not_found");
  demo.sessionPort.close("c1");
});

test("a subscription gets one snapshot, then each append as the turn before it and the new turn", async () => {
  const demo = createConversationDemo({ turns: 30, sessions: 2 });
  const client = await demo.sessionPort.open("c2");
  const heard = [];
  const snapshot = new Promise((resolve) => {
    client.subscribeTurns("c2", {
      onStatus: (status) => heard.push(`status:${status}`),
      onSnapshot: (s) => { heard.push("snapshot"); resolve(s); },
      onTurn: (turn) => heard.push(turn),
      onReset: () => heard.push("reset"),
    }, { limit: 5, outline: true });
  });
  const first = await snapshot;
  assert.equal(first.turns.length, 5);
  assert.equal(first.moreBefore, true);
  assert.equal(first.withheld, false, "the snapshot says the session is readable, as the client's does");
  assert.equal(first.outline.turns.length, 15);
  assert.equal(first.outline.turns.at(-1).key, first.turns.at(-1).key);
  demo.append("Make the list shorter.");
  const told = heard.filter((each) => typeof each === "object");
  assert.deepEqual(told.map((turn) => turn.key).slice(0, 1), [first.turns.at(-1).key], "the turn before it first");
  const added = told.at(-1);
  assert.equal(added.prompt.body.text.text, "Make the list shorter.");
  assert.equal(added.outcome.state, "finished");
  assert.equal(added.parts.some((part) => part.kind === "reply"), true);
  const { turns } = await client.turns("c2", { limit: 100 });
  assert.equal(turns.at(-1).key, added.key);
  // A reset tells onReset, then a fresh snapshot under a new watermark.
  heard.length = 0;
  demo.reset();
  assert.deepEqual(heard.slice(0, 3), ["reset", "status:resyncing", "snapshot"]);
  assert.equal(heard.at(-1), "status:live");
  demo.sessionPort.close("c2");
});

test("a live demo leaves its newest turn open until the next append ends it", async () => {
  const demo = createConversationDemo({ turns: 6, live: true });
  const client = await demo.sessionPort.open("c1");
  const before = await client.turns("c1");
  const open = before.turns.at(-1);
  assert.deepEqual([open.outcome.state, open.running > 0, open.parts.some((part) => part.kind === "reply")], ["open", true, false]);
  const told = [];
  const ready = new Promise((resolve) => client.subscribeTurns("c1", { onSnapshot: resolve, onTurn: (turn) => told.push(turn) }));
  await ready;
  demo.append("Is it done?");
  // The turn that was at work ends; the new one is left at work; oldest first.
  const ended = told.find((turn) => turn.key === open.key);
  assert.deepEqual([ended.outcome.state, ended.running, ended.parts.some((part) => part.kind === "reply")], ["finished", 0, true]);
  assert.deepEqual([told.at(-1).outcome.state, told.at(-1).prompt.body.text.text], ["open", "Is it done?"]);
  const order = told.map((turn) => turn.first_ordinal);
  assert.deepEqual(order, [...order].sort((a, b) => a - b));
  demo.sessionPort.close("c1");
});

test("after unsupported(), every later open answers a client with no turn reads", async () => {
  const demo = createConversationDemo();
  const earlier = await demo.sessionPort.open("c1");
  demo.unsupported();
  const later = await demo.sessionPort.open("c1");
  assert.equal(typeof earlier.subscribeTurns, "function");
  for (const read of ["subscribeTurns", "turnOutline", "turns", "turnRows"]) assert.equal(later[read], undefined, read);
  assert.equal(typeof later.readAsset, "function");
  assert.equal(typeof later.readTextAsset, "function");
  demo.sessionPort.close("c1");
  demo.sessionPort.close("c1");
});

test("every open of the demo's port can be closed, once", async () => {
  const demo = createConversationDemo({ sessions: 3, turns: 9 });
  for (const sessionId of demo.chain) {
    await demo.sessionPort.open(sessionId);
    await demo.sessionPort.open(sessionId);
  }
  for (const sessionId of demo.chain) {
    demo.sessionPort.close(sessionId);
    demo.sessionPort.close(sessionId);
  }
  assert.throws(() => demo.sessionPort.close("c1"), /had not opened/);
  // A subscription closed before its snapshot hears nothing.
  const client = await demo.sessionPort.open("c3");
  let heard = 0;
  client.subscribeTurns("c3", { onSnapshot: () => { heard += 1; }, onStatus: () => { heard += 1; } }).close();
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.equal(heard, 0);
  demo.sessionPort.close("c3");
});

test("the demo's media: one picture on some runs, several on others, as real PNG bytes behind drawn addresses", async () => {
  const demo = createConversationDemo({ turns: 40, media: true, seed: 11 });
  const client = await demo.sessionPort.open("c1");
  const { turns } = await client.turns("c1", { limit: 100 });
  const runs = turns.flatMap((turn) => turn.parts.filter((part) => part.kind === "run").map((part) => part.run));
  const counts = new Set(runs.map((each) => each.media.length));
  assert.equal(counts.has(1), true, "a run with one picture");
  assert.equal([...counts].some((n) => n >= 2), true, "a run with several");
  const outline = await client.turnOutline("c1");
  assert.equal(outline.turns.reduce((sum, mark) => sum + mark.media, 0), runs.reduce((sum, each) => sum + each.media.length, 0));
  const { attachment } = runs.find((each) => each.media.length > 0).media[0];
  assert.equal(attachment.kind, "image");
  assert.match(demo.assets.imageAssetUrl(attachment.source.asset, "preview"), /^data:image\/svg\+xml,/);
  assert.equal(demo.assets.attachmentAssetUrl(attachment.source.asset), attachment.source.asset.url);
  assert.equal(demo.assets.mediaAssetUrl, undefined, "no video, and no address before play");
  const bytes = await client.readAsset(attachment.source.asset);
  assert.equal(bytes.length, attachment.byte_len);
  assert.deepEqual([...bytes.subarray(0, 8)], [137, 80, 78, 71, 13, 10, 26, 10]);
  // Every chunk's CRC holds, and the image data inflates to its rows.
  const view = Buffer.from(bytes);
  let at = 8;
  let pixels = null;
  let size = null;
  while (at < view.length) {
    const length = view.readUInt32BE(at);
    const type = view.toString("latin1", at + 4, at + 8);
    assert.equal(view.readUInt32BE(at + 8 + length), crc32(view.subarray(at + 4, at + 8 + length)), type);
    if (type === "IHDR") size = [view.readUInt32BE(at + 8), view.readUInt32BE(at + 12)];
    if (type === "IDAT") pixels = inflateSync(view.subarray(at + 8, at + 8 + length));
    at += 12 + length;
  }
  assert.deepEqual(size, [attachment.dimensions.width, attachment.dimensions.height]);
  assert.equal(pixels.length, size[1] * (1 + size[0] * 3));
  await assert.rejects(client.readAsset({ ...attachment.source.asset, digest: "0".repeat(64) }),
    (error) => error instanceof ApiRequestError && error.code === "not_found");
  demo.sessionPort.close("c1");
});

test("a compaction opens some turns, its summary a stored member the demo answers as text", async () => {
  const demo = createConversationDemo({ turns: 12 });
  const client = await demo.sessionPort.open("c1");
  const { turns } = await client.turns("c1", { limit: 100 });
  const part = turns.flatMap((turn) => turn.parts).find((each) => each.kind === "compaction");
  assert.ok(part, "the demo holds a compaction");
  assert.equal(part.row.body.type, "summary");
  const text = await client.readTextAsset(part.row.body.text.asset);
  assert.equal(text.startsWith(part.row.body.text.preview), true);
  demo.sessionPort.close("c1");
});

test("the demo's outlines lay out as rows: one turn row per turn, a boundary per session", async () => {
  const demo = createConversationDemo({ turns: 50, sessions: 3, seed: 2 });
  const sessions = [];
  for (const sessionId of demo.chain) sessions.push({ sessionId, turns: (await read(demo, sessionId)).outline.turns });
  const rows = conversationRowsOf({ sessions, items: [], dayOf, tail: true });
  assert.equal(rows.filter((row) => row.kind === "turn").length, 50);
  assert.equal(rows.filter((row) => row.kind === "boundary").length, 3);
  assert.equal(rows.filter((row) => row.kind === "day").length >= 1, true);
  assert.equal(new Set(keys(rows)).size, rows.length, "every key once");
});
