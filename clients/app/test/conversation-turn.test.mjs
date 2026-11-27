// One turn of the conversation view, drawn on a server: its prompt in the
// person's bubble (or the host's drawing of it), its parts in order, a run as
// one line whose words are the host's, a request and a compaction as quiet
// lines, how it ended, its pictures and videos, the host's lead and the node
// after it. The prose a reply is drawn with, as the entry gives it to a host.
// And the static import graph of a turn stays clear of the file viewer: the
// room's gallery is loaded only on a press.
//
// No DOM, no daemon: the demo's conversation, or rows written here.
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { importGraph } from "./support/import-graph.mjs";
import {
  ConversationCompaction,
  ConversationTurnView,
  omittedPartsWords,
  promptOf,
  turnSlotsOf,
} from "../../room/src/conversation/ConversationTurnView.tsx";
import { ConversationMediaList, lengthText, mediaFactOf } from "../../room/src/conversation/ConversationMedia.tsx";
import {
  ConversationRunRows,
  defaultRunRowWords,
  RUN_ROWS_WORDS,
  rowsOnOpening,
} from "../../room/src/conversation/ConversationRunRows.tsx";
import { defaultRunWords } from "../../room/src/conversation/words.ts";
import * as entry from "../../room/src/conversation/index.ts";
import { createConversationDemo } from "../../room/src/fixtures/index.ts";
import { createRoomStorage } from "../../room/src/lib/room-storage.ts";
import { createSessionLeases } from "../../room/src/lib/session-leases.ts";
import { PartsContext } from "../../room/src/parts-context.tsx";

const ROOM = fileURLToPath(new URL("../../room/", import.meta.url));
const SRC = path.join(ROOM, "src");
const fromRoom = createRequire(path.join(ROOM, "package.json"));
const { createElement } = fromRoom("react");
const { renderToStaticMarkup } = fromRoom("react-dom/server");

// An image tile in the room's rail picks its density from the window; this process has none.
globalThis.window ??= { devicePixelRatio: 1 };

const demo = createConversationDemo({ turns: 60, media: true, seed: 3 });
const client = demo.sessionPort.open("c1");
const { turns } = await client.turns("c1", { limit: 60 });
demo.sessionPort.close("c1");

const shapeOf = (turn) => turn.parts.map((part) => part.kind).join(",");
const find = (test, what) => {
  const turn = turns.find(test);
  assert.ok(turn, `the demo holds ${what}`);
  return turn;
};
const runOf = (turn) => turn.parts.find((part) => part.kind === "run")?.run;

function drawWith({ assets = demo.assets, props = {}, doors = {}, sessionId = "c1", turn, index = 0, lead = false } = {}) {
  const value = { assets, sessions: createSessionLeases(demo.sessionPort), host: null, storage: createRoomStorage("t.", null) };
  const slots = turnSlotsOf(props, { readRows: () => Promise.reject(new Error("no read in a server render")), ...doors });
  return renderToStaticMarkup(createElement(PartsContext.Provider, { value },
    createElement(ConversationTurnView, { sessionId, turn, index, lead, slots })));
}
const inside = (markup, element) => renderToStaticMarkup(createElement(PartsContext.Provider, {
  value: { assets: demo.assets, sessions: createSessionLeases(demo.sessionPort), host: null, storage: createRoomStorage("t.", null) },
}, element));
const order = (markup, ...needles) => {
  let from = 0;
  for (const needle of needles) {
    const at = markup.indexOf(needle, from);
    assert.ok(at >= 0, `${needle} after ${from} in ${markup.slice(0, 400)}`);
    from = at + needle.length;
  }
};

const T0 = Date.UTC(2026, 0, 5, 10);
const row = (ordinal, body, extra = {}) => ({
  timeline_id: `x-r${ordinal}`, session_id: "x", ordinal, group: { id: "g", kind: "agent_cycle", derivation: "native" },
  response: null, block_index: null, native_id: null, parent_native_id: null, at: T0 + ordinal, model: null, effort: null,
  body, parent_tool_native_id: null, usage: {}, provenance: {}, ...extra,
});
const reply = (ordinal, text, attachments = []) => row(ordinal, { type: "agent", text: { type: "inline", text }, attachments, citations: [] });
const turnOf = (parts, extra = {}) => ({
  key: "x-r1", session_id: "x", first_ordinal: 1, last_ordinal: 9,
  prompt: row(1, { type: "user", text: { type: "inline", text: "Show me." }, attachments: [] }),
  parts, parts_omitted: 0, tools: 0, mcp: [], kinds: [], thoughts: 0, failed: 0, running: 0, first_at: T0, last_at: T0 + 9,
  outcome: { state: "finished", reason: null, at: T0 + 9 }, ...extra,
});
const DIGEST = "ab".repeat(32);
const video = (source) => ({
  id: "v1", kind: "video", label: null, name: "clip.mp4", media_type: "video/mp4", byte_len: 1834212,
  source, dimensions: { width: 1280, height: 720 }, message_ranges: [],
});
const recorded = { type: "asset", asset: { url: `/api/assets/${DIGEST}.mp4`, digest: DIGEST, media_type: "video/mp4", byte_len: 1834212 } };

/* ── the prompt and the parts ────────────────────────────────────────── */

test("a turn draws its prompt in the person's bubble, then its parts in order, then nothing more when it finished", () => {
  const turn = find((each) => shapeOf(each) === "reply,run,reply" && each.outcome.state === "finished", "a reply, a run, a reply");
  const markup = drawWith({ turn });
  const prompt = turn.prompt.body.text.text;
  order(markup, 'class="tr-conv__you"', `<p class="tr-conv__bubble">${prompt}</p>`, 'class="tr-conv__reply"',
    'class="tr-conv__run"', 'aria-expanded="false"', 'class="tr-conv__reply"');
  assert.ok(markup.includes(`data-turn-key="${turn.key}"`));
  assert.ok(!markup.includes("tr-conv__outcome"), "a finished turn draws no ending line");
  assert.ok(markup.includes(defaultRunWords(runOf(turn))), "the run says the room's own nouns by default");
});

test("the host draws the prompt its own way, given the prompt and the view's own drawing", () => {
  const turn = turns[4];
  const seen = [];
  const markup = drawWith({ turn, props: { renderPrompt: (prompt, drawn) => {
    seen.push(prompt);
    return createElement("section", { "data-host": prompt.turnKey }, drawn);
  } } });
  assert.equal(seen.length, 1);
  assert.deepEqual(seen[0], promptOf("c1", turn.key, turn.prompt));
  assert.equal(seen[0].text, turn.prompt.body.text.text);
  assert.equal(seen[0].at, turn.prompt.at);
  order(markup, `<section data-host="${turn.key}">`, 'class="tr-conv__you"', "</section>");
});

test("a prompt stored as a member draws its preview until its whole text is read, and the host is given those words", () => {
  // A prompt past the store's inline cap is a member: its row carries a preview, and its whole text is read through
  // the session once the turn is drawn in a window (conversation-media.electron.mjs reads it). A server render runs
  // no read, so the preview stands, in the bubble and in the prompt the host is given.
  const paste = "abcd".repeat(16);
  const stored = { type: "member", preview: "The first lines of a long paste", byte_len: 48 * 1024,
    asset: { url: `/api/assets/${paste}.txt`, digest: paste, media_type: "text/plain", byte_len: 48 * 1024 } };
  const turn = turnOf([{ kind: "reply", row: reply(2, "Read it.") }], { prompt: row(1, { type: "user", text: stored, attachments: [] }) });
  const seen = [];
  const markup = drawWith({ turn });
  assert.ok(markup.includes('<p class="tr-conv__bubble">The first lines of a long paste</p>'), markup.slice(0, 400));
  drawWith({ turn, props: { renderPrompt: (prompt, drawn) => {
    seen.push(prompt.text);
    return drawn;
  } } });
  assert.deepEqual(seen, ["The first lines of a long paste"]);
});

test("a run's line says the host's words, and none at all when the host answers null", () => {
  const turn = find((each) => runOf(each) !== undefined, "a turn with a run");
  const used = drawWith({ turn, props: { runWords: (run) => `Used ${run.tools} tools` } });
  assert.ok(used.includes(`Used ${runOf(turn).tools} tools`));
  const hidden = drawWith({ turn, props: { runWords: () => null } });
  assert.ok(!hidden.includes("tr-conv__run"), "null hides the line");
});

test("a run's line draws the host's lead before its words, in a span of its own, and nothing when there is none", () => {
  const turn = find((each) => runOf(each) !== undefined, "a turn with a run");
  const runs = turn.parts.filter((part) => part.kind === "run").map((part) => part.run);
  const runWords = (run) => `Used ${run.tools} tools`;
  const seen = [];
  const led = drawWith({ turn, props: { runWords, runLead: (run) => {
    seen.push(run);
    return createElement("i", { className: "host-glyph" });
  } } });
  assert.deepEqual(seen, runs, "asked once for each run, with that run");
  order(led, '<button type="button" class="tr-conv__run" aria-expanded="false"><span class="tr-conv__run-lead" aria-hidden="true">'
    + `<i class="host-glyph"></i></span><span class="tr-conv__run-words">${runWords(runs[0])}</span>`);

  const plain = drawWith({ turn, props: { runWords } });
  assert.ok(!plain.includes("tr-conv__run-lead"), "no slot, no lead");
  order(plain, `<button type="button" class="tr-conv__run" aria-expanded="false"><span class="tr-conv__run-words">${runWords(runs[0])}</span>`);
  assert.equal(drawWith({ turn, props: { runWords, runLead: () => null } }), plain, "a lead of null draws the line as with no slot");

  const asked = [];
  const hidden = drawWith({ turn, props: { runWords: () => null, runLead: (run) => {
    asked.push(run);
    return createElement("i", { className: "host-glyph" });
  } } });
  assert.ok(!hidden.includes("host-glyph"), "a hidden line draws no lead");
  assert.deepEqual(asked, [], "and its lead is not asked for");
});

test("a request and a compaction are quiet lines, and a turn that did not finish says how it ended", () => {
  const asked = find((each) => each.parts.some((part) => part.kind === "request"), "a question");
  assert.ok(drawWith({ turn: asked }).includes('class="tr-conv__quiet tr-conv__request"'));
  assert.ok(drawWith({ turn: asked }).includes("Should the old file stay?"));
  assert.ok(!drawWith({ turn: asked, props: { requestWords: () => null } }).includes("tr-conv__request"));

  const compacted = find((each) => each.parts.some((part) => part.kind === "compaction"), "a compaction");
  const marker = drawWith({ turn: compacted });
  order(marker, '<details class="tr-conv__compaction"', "Context compacted", "</summary>");
  assert.ok(!marker.includes("tr-compaction__body"), "the summary is read only once opened");
  assert.ok(drawWith({ turn: compacted, props: { compactionWords: "Shortened" } }).includes("Shortened"));

  const failed = find((each) => each.outcome.state === "failed", "a failed turn");
  const ended = drawWith({ turn: failed });
  assert.ok(ended.includes('<p class="tr-conv__outcome" data-outcome="failed">The turn failed · The service was busy. Try again in a moment.</p>'));
  assert.ok(!drawWith({ turn: failed, props: { outcomeWords: () => null } }).includes("tr-conv__outcome"));
  assert.ok(drawWith({ turn: failed, props: { outcomeWords: (outcome) => `Ended: ${outcome.state}` } }).includes("Ended: failed"));
});

test("a compaction opens to the room's summary body: a stored one is read, an inline one is drawn", () => {
  const compacted = find((each) => each.parts.some((part) => part.kind === "compaction"), "a compaction");
  const stored = compacted.parts.find((part) => part.kind === "compaction").row;
  const open = inside("", createElement(ConversationCompaction, { row: stored, words: "Context compacted", onReceipt() {}, defaultOpen: true }));
  order(open, "<details", " open=\"\"", "tr-compaction__body", "Loading full summary…");
  const inline = row(3, { type: "summary", purpose: "compaction", text: { type: "inline", text: "The work so far, in short." } });
  assert.ok(inside("", createElement(ConversationCompaction, { row: inline, words: "Context compacted", onReceipt() {}, defaultOpen: true }))
    .includes("The work so far, in short."));
  const notice = row(4, { type: "notice", notice: { type: "compaction", reason: null } });
  assert.ok(inside("", createElement(ConversationCompaction, { row: notice, words: "Context compacted", onReceipt() {} }))
    .includes('<p class="tr-conv__quiet tr-conv__compaction"'), "a notice with no summary is a plain line");
});

test("links draw open by default and as their words alone when inert", () => {
  const turn = turnOf([{ kind: "reply", row: reply(2, "Read [the guide](https://example.com/guide).") }]);
  const open = drawWith({ turn });
  assert.ok(open.includes('href="https://example.com/guide"'));
  const inert = drawWith({ turn, props: { links: "inert" } });
  assert.ok(!inert.includes("<a "), "no anchor");
  assert.ok(inert.includes("ah-md__deadlink"));
});

/* ── media ───────────────────────────────────────────────────────────── */

test("one picture draws large from its preview rendition; several draw the room's rail", () => {
  const asked = [];
  const assets = { ...demo.assets, imageAssetUrl: (asset, variant) => { asked.push(variant); return demo.assets.imageAssetUrl(asset, variant); } };
  const one = find((each) => each.parts.some((part) => part.kind === "run" && part.run.media.length === 1), "a run with one picture");
  const drawn = drawWith({ turn: one, assets });
  order(drawn, 'class="tr-conv__run"', '<figure class="tr-conv-media" data-count="1"', '<img src="data:image/svg+xml');
  assert.deepEqual(asked, ["preview"]);
  const several = find((each) => each.parts.some((part) => part.kind === "run" && part.run.media.length >= 2), "a run with several pictures");
  const count = several.parts.find((part) => part.kind === "run" && part.run.media.length >= 2).run.media.length;
  const rail = drawWith({ turn: several });
  order(rail, `<figure class="tr-conv-media" data-count="${count}">`, 'class="tr-attachments"');
  assert.equal(rail.split('class="tr-att__tile"').length - 1, count);
});

test("a video asks for no address before play, whether or not the host offers a first frame", () => {
  const items = [{ timelineId: "x-r2", attachment: video(recorded) }];
  for (const mediaFirstFrame of [undefined, false, true]) {
    let asked = 0;
    const assets = { ...demo.assets, mediaAssetUrl: () => { asked += 1; return "https://media.example/clip.mp4"; },
      ...(mediaFirstFrame === undefined ? {} : { mediaFirstFrame }) };
    const markup = renderToStaticMarkup(createElement(PartsContext.Provider, {
      value: { assets, sessions: createSessionLeases(demo.sessionPort), host: null, storage: createRoomStorage("t.", null) },
    }, createElement(ConversationMediaList, { sessionId: "x", items })));
    assert.equal(asked, 0, `mediaFirstFrame ${mediaFirstFrame}`);
    assert.ok(markup.includes('<figure class="tr-conv-video" data-video="idle"'), markup);
    assert.ok(!markup.includes("<video"), "no element before the address is asked");
  }
  const withoutDoor = inside("", createElement(ConversationMediaList, { sessionId: "x", items }));
  assert.ok(withoutDoor.includes('data-video="idle"'), "a host with no address draws the room's tile");
  assert.ok(withoutDoor.includes("Play video"));
  const reference = inside("", createElement(ConversationMediaList, { sessionId: "x",
    items: [{ timelineId: "x-r2", attachment: video({ type: "reference", reference: { type: "file", path: "/tmp/clip.mp4", resolved: true } }) }] }));
  assert.ok(reference.includes('<figure class="tr-conv-video" data-video="uncaptured"'));
  assert.ok(reference.includes("Video not captured"));
});

test("a medium is keyed as the room keys a message's own, and a length reads as a clock", () => {
  const fact = mediaFactOf("s1", { timelineId: "t9", attachment: video(recorded) });
  assert.equal(fact.key, "s1:t9:attachment:v1");
  assert.equal(fact.kind, "video");
  assert.equal(fact.width, 1280);
  assert.equal(lengthText(7), "0:07");
  assert.equal(lengthText(750), "12:30");
  assert.equal(lengthText(3723), "1:02:03");
  for (const unknown of [null, 0, Number.POSITIVE_INFINITY, Number.NaN]) assert.equal(lengthText(unknown), null);
});

/* ── the lines a host may say in its own words ───────────────────────── */

const HOST_WORDS = Object.freeze({
  runReading: "Reading the steps",
  runFailed: () => "These steps could not be read.",
  runEarlier: "Older steps",
  omittedParts: (count) => `${count} older steps left out`,
  mediaFailed: "This picture could not be loaded.",
  mediaRetry: "Again",
  mediaPlay: "Play it",
});

test("a turn's parts left out are said in the host's words when it gives them, else in rosetta's", () => {
  const turn = turnOf([{ kind: "reply", row: reply(3, "Here it is.") }], { parts_omitted: 3 });
  assert.ok(drawWith({ turn, props: { words: HOST_WORDS } }).includes('<p class="tr-conv__quiet tr-conv__omitted">3 older steps left out</p>'));
  assert.ok(drawWith({ turn }).includes(`<p class="tr-conv__quiet tr-conv__omitted">${omittedPartsWords(3)}</p>`));
  const some = drawWith({ turn, props: { words: { mediaPlay: "Play it" } } });
  assert.ok(some.includes(omittedPartsWords(3)), "a slot the host leaves out is rosetta's");
});

test("a run's rows say the host's lines whole: the view adds nothing, and the failed line is handed the read's reason", () => {
  const run = { first_ordinal: 2, last_ordinal: 3, first_at: null, last_at: null, tools: 2, mcp: [], kinds: [], thoughts: 0,
    failed: 0, running: 0, media: [], media_omitted: 0 };
  const reasons = [];
  const { words } = turnSlotsOf({ words: { ...HOST_WORDS, runFailed: (reason) => {
    reasons.push(reason);
    return HOST_WORDS.runFailed();
  } } }, { readRows: () => Promise.reject(new Error("no read in a server render")) });
  const rows = (state, given) => inside("", createElement(ConversationRunRows, { run, read: () => new Promise(() => {}),
    rowWords: () => null, state, onState() {}, ...(given === undefined ? {} : { words: given }) }));
  const failedState = { rows: [], cursor: null, reading: false, failed: "The daemon is gone" };
  assert.ok(rows(failedState, words).includes('<p class="tr-conv__rows-status" role="status">These steps could not be read.</p>'));
  assert.deepEqual(reasons, ["The daemon is gone"]);
  assert.ok(rows(null, words).includes('<p class="tr-conv__rows-status" role="status">Reading the steps</p>'));
  assert.ok(rows({ rows: [], cursor: "w|9", reading: false, failed: null }, words)
    .includes('<button type="button" class="tr-conv__rows-earlier">Older steps</button>'));
  // Rosetta's own, unchanged: the failed line with the reason after it.
  assert.ok(rows(failedState).includes(`<p class="tr-conv__rows-status" role="status">${RUN_ROWS_WORDS.failed}. The daemon is gone</p>`));
  assert.ok(rows(null).includes(RUN_ROWS_WORDS.reading));
});

test("a picture that could not load and a video's play say the host's words, and the spoken labels join by a comma", () => {
  const one = find((each) => each.parts.some((part) => part.kind === "run" && part.run.media.length === 1), "a run with one picture");
  const missing = { ...demo.assets, imageAssetUrl: () => null };
  const failed = drawWith({ turn: one, assets: missing, props: { words: HOST_WORDS } });
  order(failed, '<div class="tr-conv-media__missing" role="status"><span>This picture could not be loaded.</span>',
    '<button type="button">Again</button>');
  order(drawWith({ turn: one, assets: missing }), "<span>Could not load image</span>", '<button type="button">Retry</button>');
  const opener = drawWith({ turn: one }).match(/class="tr-conv-media__open"[^>]*aria-label="([^"]*)"/)?.[1];
  assert.ok(opener !== undefined && /^Open Image, picture-\d+\.png$/.test(opener), `the open label: ${opener}`);

  const items = [{ timelineId: "x-r2", attachment: video(recorded) }];
  const assets = { ...demo.assets, mediaAssetUrl: () => "https://media.example/clip.mp4", mediaFirstFrame: true };
  const play = (words) => renderToStaticMarkup(createElement(PartsContext.Provider, {
    value: { assets, sessions: createSessionLeases(demo.sessionPort), host: null, storage: createRoomStorage("t.", null) },
  }, createElement(ConversationMediaList, { sessionId: "x", items, ...(words === undefined ? {} : { words }) })))
    .match(/class="tr-conv-video__play" aria-label="([^"]*)"/)?.[1];
  const { words } = turnSlotsOf({ words: HOST_WORDS }, { readRows: () => Promise.reject(new Error("unread")) });
  assert.match(play(words), /^Play it, clip\.mp4 · \S/);
  assert.match(play(), /^Play video, clip\.mp4 · \S/);
});

/* ── the host's lead and node, and what a turn holds that it cannot draw ─ */

test("the host's lead draws on the turn's first part only when the turn leads", () => {
  const turn = turns[2];
  const lead = createElement("i", { className: "host-lead" });
  const leading = drawWith({ turn, lead: true, props: { agentLead: lead } });
  order(leading, '<div class="tr-conv__agent" data-gutter="true">', '<div class="tr-conv__lead" aria-hidden="true"><i class="host-lead"></i></div>');
  const following = drawWith({ turn, lead: false, props: { agentLead: lead } });
  assert.ok(following.includes('<div class="tr-conv__lead" aria-hidden="true"></div>'), "the gutter stays, empty");
  assert.ok(!drawWith({ turn, lead: true }).includes("data-gutter"), "no lead given, no gutter");
});

test("a part this build does not know is skipped, the parts a read left out are said, and the host's node follows with the turn's facts", () => {
  const turn = turnOf([{ kind: "a_kind_from_later", row: reply(2, "?") }, { kind: "reply", row: reply(3, "Here it is.") }],
    { parts_omitted: 3, tools: 4, mcp: [{ server: "notes", calls: 1 }] });
  const seen = [];
  const markup = drawWith({ turn, index: 5, props: { renderAfterTurn: (facts) => {
    seen.push(facts);
    return createElement("hr", { "data-after": facts.turnKey });
  } } });
  order(markup, omittedPartsWords(3), "Here it is.", '<hr data-after="x-r1"/>');
  assert.equal(omittedPartsWords(1), "1 earlier step not shown");
  assert.deepEqual(seen, [{ sessionId: "c1", turnKey: "x-r1", index: 5, outcome: turn.outcome, tools: 4,
    mcp: [{ server: "notes", calls: 1 }], firstAt: T0, lastAt: T0 + 9 }]);
});

test("the turn is a memo over its record and its slots", () => {
  assert.equal(ConversationTurnView.$$typeof, Symbol.for("react.memo"));
  assert.equal(ConversationTurnView.compare, null, "shallow: a new record or new slots draw it again, nothing else does");
  assert.equal(ConversationTurnView.type.name, "ConversationTurnView");
});

/* ── the prose a host draws a growing reply with ─────────────────────── */

const MARKDOWN = [
  "## Done", "", "The **parser** reads `CRLF` endings now; [the notes](https://example.com/notes) say how.", "",
  "- one", "- two", "", "```ts", "const endings = 2;", "```", "", "> Nothing else moved.",
].join("\n");

test("the entry's prose draws a reply's words exactly as the view draws a landed reply's", () => {
  const { ConversationProse } = entry;
  assert.equal(typeof ConversationProse, "function", "the conversation entry exports it");
  for (const links of ["open", "inert"]) {
    const landed = drawWith({ turn: turnOf([{ kind: "reply", row: reply(2, MARKDOWN) }]), props: { links } });
    const growing = inside("", createElement(ConversationProse, { text: MARKDOWN, links }));
    order(growing, '<h2>Done</h2>', "<strong>parser</strong>", '<div class="tr-code">', "<blockquote>");
    assert.ok(landed.includes(`<div class="tr-conv__reply" data-timeline-id="x-r2">${growing}</div>`),
      `${links}: the reply's text is the prose's markup, whole\n${landed}\n${growing}`);
  }
  const plain = inside("", createElement(ConversationProse, { text: MARKDOWN }));
  assert.equal(plain, inside("", createElement(ConversationProse, { text: MARKDOWN, links: "open" })), "links open by default, as the view's");
  assert.ok(plain.includes('href="https://example.com/notes"'));
});

/* ── a run's rows ────────────────────────────────────────────────────── */

test("a run's rows say the room's line words by default, and the host's when it gives its own", async () => {
  const shell = find((each) => runOf(each)?.kinds.some((kind) => kind.kind === "shell"), "a run with a command");
  const run = runOf(shell);
  const opened = demo.sessionPort.open("c1");
  const page = await opened.turnRows("c1", shell.key, { first: run.first_ordinal, last: run.last_ordinal, limit: 200 });
  demo.sessionPort.close("c1");
  const command = page.entries.find((entry) => entry.body.type === "tool_use" && entry.body.tool.action.type === "shell");
  const words = defaultRunRowWords(command);
  assert.ok(words.words.includes(command.body.tool.action.command.text), JSON.stringify(words));
  const thought = page.entries.find((entry) => entry.body.type === "thinking");
  if (thought !== undefined) assert.deepEqual(defaultRunRowWords(thought), { words: thought.body.text.text });
  assert.deepEqual(defaultRunRowWords(row(3, { type: "notice", notice: { type: "permission_requested", request_id: null, scope: "Bash" } })),
    { words: "permission requested · Bash" });
  assert.equal(defaultRunRowWords(reply(4, "Not a step.")), null);

  const state = { rows: page.entries, cursor: "w|9", reading: false, failed: null };
  const drawn = inside("", createElement(ConversationRunRows, { run, read: () => Promise.reject(new Error("unread")),
    rowWords: (each) => (each === command ? { words: "Ran the tests", detail: "12s" } : null), state, onState() {} }));
  order(drawn, RUN_ROWS_WORDS.earlier, `<li data-timeline-id="${command.timeline_id}"><span class="tr-conv__row-words">Ran the tests</span><span class="tr-conv__row-detail">12s</span></li>`);
  assert.equal(drawn.split("<li").length - 1, 1, "a row the host says nothing of draws no line");
  const reading = inside("", createElement(ConversationRunRows, { run, read: () => new Promise(() => {}), rowWords: () => null, state: null, onState() {} }));
  assert.ok(reading.includes(RUN_ROWS_WORDS.reading));
  const failed = inside("", createElement(ConversationRunRows, { run, read: () => new Promise(() => {}), rowWords: () => null,
    state: { rows: [], cursor: null, reading: false, failed: "The daemon is gone" }, onState() {} }));
  assert.ok(failed.includes(`${RUN_ROWS_WORDS.failed}. The daemon is gone`));
});

test("a run opened again over a first read that failed reads again; anything it read stays", () => {
  // The read itself, failing and then answering, is in a window (conversation-media.electron.mjs): a server render
  // runs no read.
  const failedFirst = { rows: [], cursor: null, reading: false, failed: "The daemon is gone" };
  assert.equal(rowsOnOpening(failedFirst), null, "nothing was read: read again");
  assert.equal(rowsOnOpening(null), null);
  const read = { rows: [reply(2, "a row")], cursor: null, reading: false, failed: null };
  assert.equal(rowsOnOpening(read), read, "what was read is drawn again, and nothing is read");
  const earlierFailed = { rows: [reply(2, "a row")], cursor: "w|1", reading: false, failed: "The daemon is gone" };
  assert.equal(rowsOnOpening(earlierFailed), earlierFailed, "an earlier page that failed is asked again by its own press");
});

/* ── the static graph ────────────────────────────────────────────────── */

test("a turn's static import graph reaches no file viewer dialog, view, registry, gallery, chart, room context, mille or Radix", () => {
  const graph = importGraph(["ConversationTurnView.tsx", "ConversationMedia.tsx", "ConversationRunRows.tsx"]
    .map((file) => path.join(SRC, "conversation", file)));
  const rel = (file) => path.relative(SRC, file).split(path.sep).join("/");
  const files = [...graph.files].map(rel);
  const reached = files.filter((at) =>
    (at.startsWith("components/file-viewer/") && !["kinds.ts", "image-resource.ts", "syntax", "markdown", "types.ts"].some((ok) => at.startsWith(`components/file-viewer/${ok}`)))
    || /(?:^|\/)(?:charts|worktree|git|search)\//.test(at) || at === "room-context.tsx" || at === "HistoryRoom.tsx"
    || at === "conversation/ConversationGallery.tsx" || at === "styles/room.css");
  assert.deepEqual(reached, [], reached.map((at) => graph.chain(path.join(SRC, at))).join("\n"));
  const packages = [...graph.packages];
  assert.deepEqual(packages.filter((name) => name.startsWith("@vibecook/") || name.startsWith("@radix-ui/")), []);
  assert.ok(files.includes("components/transcript/Prose.tsx"), "the room's own prose draws a reply");
  assert.ok(files.includes("conversation/ConversationProse.tsx"), "through the one module the entry gives a host");
});
