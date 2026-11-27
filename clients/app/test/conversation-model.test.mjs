// The conversation view's ground: where every row stands, which rows carry the
// agent's lead, a row's estimated height, the reader's rules for a turn's state
// and parts, and rosetta's own default words.
//
// Pure: no DOM, no daemon.
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { CursorExpiredError } from "../../ts/client.ts";
import { importGraph } from "./support/import-graph.mjs";
import {
  conversationLeads,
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

test("a host's items stand by time: after the last turn at or before them, ties in the host's order", () => {
  const sessions = [
    { sessionId: "s1", turns: [{ key: "a", first_at: T0 }, { key: "b", first_at: T0 + 10 * MINUTE }] },
    { sessionId: "s2", turns: [{ key: "c", first_at: T0 + 20 * MINUTE }] },
  ];
  const items = [
    { key: "second", at: T0 + 12 * MINUTE, side: "agent" },
    { key: "first", at: T0 + 10 * MINUTE, side: "person" },     // the same row as `second`, given after it
    { key: "same", at: T0 + 12 * MINUTE, side: "none" },
    { key: "early", at: T0 - MINUTE, side: "agent" },
    { key: "last", at: T0 + 30 * MINUTE, side: "agent" },
  ];
  const rows = rowsOf(sessions, { items, tail: true });
  assert.deepEqual(keys(rows), [
    "b:s1", "i:early", "d:s1:a", "t:s1:a", "t:s1:b", "i:second", "i:first", "i:same", "b:s2", "t:s2:c", "i:last", "tail",
  ]);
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
