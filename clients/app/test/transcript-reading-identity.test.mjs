// What one arriving row costs History's reader, counted rather than felt.
//
// The reader is rendered two ways here. To markup by `react-dom/server`, as
// the other transcript tests do. And into a small in-memory document by
// `react-dom/client`, so that a second render (an arriving row, a press on a
// run's head) can be counted: the in-memory document holds only what React's
// client writes to it, with no layout, and React's commit hook says which
// components rendered in each commit. No window opens and nothing is pressed
// but a run's own handler, called as React calls it.
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import path from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath } from "node:url";

/* ── an in-memory document, for React's client ────────────────────────── */

const XHTML = "http://www.w3.org/1999/xhtml";

class FakeNode {
  constructor(ownerDocument, nodeType, nodeName) {
    this.ownerDocument = ownerDocument;
    this.nodeType = nodeType;
    this.nodeName = nodeName;
    this.parentNode = null;
    this.childNodes = [];
  }
  get firstChild() { return this.childNodes[0] ?? null; }
  get lastChild() { return this.childNodes[this.childNodes.length - 1] ?? null; }
  get nextSibling() {
    const siblings = this.parentNode?.childNodes;
    return siblings === undefined ? null : siblings[siblings.indexOf(this) + 1] ?? null;
  }
  get previousSibling() {
    const siblings = this.parentNode?.childNodes;
    return siblings === undefined ? null : siblings[siblings.indexOf(this) - 1] ?? null;
  }
  get parentElement() { return this.parentNode?.nodeType === 1 ? this.parentNode : null; }
  appendChild(child) { return this.insertBefore(child, null); }
  insertBefore(child, before) {
    if (child.nodeType === 11) {
      for (const node of [...child.childNodes]) this.insertBefore(node, before);
      return child;
    }
    child.parentNode?.removeChild(child);
    const at = before == null ? -1 : this.childNodes.indexOf(before);
    if (at < 0) this.childNodes.push(child);
    else this.childNodes.splice(at, 0, child);
    child.parentNode = this;
    return child;
  }
  removeChild(child) {
    const at = this.childNodes.indexOf(child);
    if (at >= 0) this.childNodes.splice(at, 1);
    child.parentNode = null;
    return child;
  }
  contains(node) {
    for (let at = node; at !== null && at !== undefined; at = at.parentNode) if (at === this) return true;
    return false;
  }
  getRootNode() {
    let at = this;
    while (at.parentNode !== null) at = at.parentNode;
    return at;
  }
  addEventListener() {}
  removeEventListener() {}
  dispatchEvent() { return true; }
  get textContent() { return this.childNodes.map((node) => node.textContent).join(""); }
  set textContent(value) {
    for (const node of this.childNodes) node.parentNode = null;
    this.childNodes = [];
    const text = value === null || value === undefined ? "" : String(value);
    if (text !== "") this.appendChild(this.ownerDocument.createTextNode(text));
  }
}

class FakeText extends FakeNode {
  constructor(ownerDocument, data, nodeType = 3, nodeName = "#text") {
    super(ownerDocument, nodeType, nodeName);
    this.data = data;
  }
  get nodeValue() { return this.data; }
  set nodeValue(value) { this.data = String(value); }
  get textContent() { return this.data; }
  set textContent(value) { this.data = String(value); }
}

class FakeStyle {
  setProperty(name, value) { this[name] = value; }
  removeProperty(name) { delete this[name]; }
  getPropertyValue(name) { return this[name] ?? ""; }
}

const NO_RECT = Object.freeze({ top: 0, left: 0, right: 0, bottom: 0, width: 0, height: 0, x: 0, y: 0 });

class FakeElement extends FakeNode {
  constructor(ownerDocument, namespaceURI, localName) {
    super(ownerDocument, 1, namespaceURI === XHTML ? localName.toUpperCase() : localName);
    this.namespaceURI = namespaceURI;
    this.localName = localName;
    this.tagName = this.nodeName;
    this.attributes = new Map();
    this.style = new FakeStyle();
    this.onclick = null;
    this.scrollTop = 0;
    this.scrollLeft = 0;
    this.clientWidth = 0;
    this.clientHeight = 0;
    this.scrollWidth = 0;
    this.scrollHeight = 0;
    this.offsetHeight = 0;
  }
  setAttribute(name, value) { this.attributes.set(name, String(value)); }
  setAttributeNS(_namespace, name, value) { this.setAttribute(name, value); }
  getAttribute(name) { return this.attributes.get(name) ?? null; }
  hasAttribute(name) { return this.attributes.has(name); }
  removeAttribute(name) { this.attributes.delete(name); }
  removeAttributeNS(_namespace, name) { this.removeAttribute(name); }
  toggleAttribute(name, force) {
    const on = force ?? !this.hasAttribute(name);
    if (on) this.setAttribute(name, "");
    else this.removeAttribute(name);
    return on;
  }
  get id() { return this.getAttribute("id") ?? ""; }
  get className() { return this.getAttribute("class") ?? ""; }
  get classList() {
    const names = () => this.className.split(" ").filter(Boolean);
    return { contains: (name) => names().includes(name) };
  }
  get children() { return this.childNodes.filter((node) => node.nodeType === 1); }
  getClientRects() { return []; }
  getBoundingClientRect() { return NO_RECT; }
  focus() {}
  blur() {}
  scrollIntoView() {}
  scrollBy() {}
  scrollTo() {}
  animate() { return { cancel() {}, onfinish: null, finished: Promise.resolve() }; }
  closest() { return null; }
  matches() { return false; }
  querySelector() { return null; }
  querySelectorAll() { return []; }
}

class FakeDocument extends FakeNode {
  constructor() {
    super(null, 9, "#document");
    this.documentElement = this.createElement("html");
    this.head = this.createElement("head");
    this.body = this.createElement("body");
    this.documentElement.appendChild(this.head);
    this.documentElement.appendChild(this.body);
    this.appendChild(this.documentElement);
    this.activeElement = this.body;
    this.visibilityState = "visible";
    this.defaultView = globalThis;
  }
  createElement(name) { return new FakeElement(this, XHTML, String(name).toLowerCase()); }
  createElementNS(namespace, name) { return new FakeElement(this, namespace, name); }
  createTextNode(text) { return new FakeText(this, String(text)); }
  createComment(text) { return new FakeText(this, String(text), 8, "#comment"); }
  getElementById(id) { return elementsUnder(this).find((element) => element.id === id) ?? null; }
  querySelector() { return null; }
  querySelectorAll() { return []; }
}

/** Every element under a node, in document order. */
function elementsUnder(node) {
  const out = [];
  const stack = [...node.childNodes].reverse();
  while (stack.length > 0) {
    const at = stack.pop();
    if (at.nodeType !== 1) continue;
    out.push(at);
    for (let index = at.childNodes.length - 1; index >= 0; index -= 1) stack.push(at.childNodes[index]);
  }
  return out;
}
const hasClass = (element, name) => element.className.split(" ").includes(name);

const document = new FakeDocument();
const inert = () => {};
Object.assign(globalThis, {
  window: globalThis,
  document,
  Node: FakeNode,
  Element: FakeElement,
  HTMLElement: FakeElement,
  HTMLIFrameElement: class HTMLIFrameElement {},
  addEventListener: inert,
  removeEventListener: inert,
  requestAnimationFrame: () => 0,
  cancelAnimationFrame: inert,
  matchMedia: () => ({ matches: false, media: "", addEventListener: inert, removeEventListener: inert,
    addListener: inert, removeListener: inert }),
  getComputedStyle: () => new FakeStyle(),
  getSelection: () => null,
  ResizeObserver: class { observe() {} unobserve() {} disconnect() {} },
  IntersectionObserver: class { observe() {} unobserve() {} disconnect() {} takeRecords() { return []; } },
  devicePixelRatio: 1,
  CSS: { escape: (value) => String(value), supports: () => false },
  IS_REACT_ACT_ENVIRONMENT: true,
});

/* ── React's commit hook: which components rendered in each commit ────── */

// The flag React sets on a fiber whose component ran in this render. A fiber
// that is the same object as at the last commit was not visited at all.
const PERFORMED_WORK = 1;
const WATCHED = new Set(["ReadingBlockView", "ReadingSittingView", "ActivityGroup", "Prompt", "AuthoredMessage"]);
const previousByRoot = new WeakMap();
let tally = null;
/** The keys of the reading blocks that rendered, while a step is counted. */
let blockKeys = null;
let onCommit = null;
globalThis.__REACT_DEVTOOLS_GLOBAL_HOOK__ = {
  supportsFiber: true,
  isDisabled: false,
  renderers: new Map(),
  inject: () => 1,
  checkDCE() {},
  onCommitFiberUnmount() {},
  onPostCommitFiberRoot() {},
  onCommitFiberRoot(_renderer, root) {
    const previous = previousByRoot.get(root) ?? new Set();
    const current = new Set();
    const stack = [root.current];
    while (stack.length > 0) {
      const fiber = stack.pop();
      const name = typeof fiber.type === "function" ? fiber.type.name : null;
      if (name !== null && WATCHED.has(name)) {
        current.add(fiber);
        const rendered = !previous.has(fiber) && (fiber.flags & PERFORMED_WORK) !== 0;
        if (rendered && tally !== null) tally.set(name, (tally.get(name) ?? 0) + 1);
        if (rendered && blockKeys !== null && name === "ReadingBlockView") blockKeys.push(fiber.memoizedProps.block.key);
      }
      if (fiber.sibling !== null) stack.push(fiber.sibling);
      if (fiber.child !== null) stack.push(fiber.child);
    }
    previousByRoot.set(root, current);
    onCommit?.();
  },
};

/* ── the room, loaded after the document exists ───────────────────────── */

const ROOM = fileURLToPath(new URL("../../room/", import.meta.url));
const fromRoom = createRequire(path.join(ROOM, "package.json"));
const React = fromRoom("react");
const { createElement, useMemo, act } = React;
const { createRoot } = fromRoom("react-dom/client");
const { renderToStaticMarkup } = fromRoom("react-dom/server");
const { TranscriptDocument } = await import("../../room/src/components/transcript/Document.tsx");
const { transcriptModel } = await import("../../room/src/components/transcript/document-model.ts");
const { activityCuts, activityPlan } = await import("../../room/src/components/transcript/activity-plan.ts");
const { readingBlockRows, retainReadingIdentity, sameValue } = await import("../../room/src/components/transcript/reading-identity.ts");
const { buildThreadIndex, messageDomId } = await import("../../room/src/components/transcript/thread-index.ts");
const { useTranscriptTail } = await import("../../room/src/lib/transcript/use-transcript-tail.ts");
const { RoomProvider } = await import("../../room/src/room-context.tsx");
const { ports } = await import("./support/room-ports.mjs");
const { entry, inline, read, shell } = await import("./support/ledger-fixtures.mjs");

/* ── a synthetic conversation ─────────────────────────────────────────── */

const NOW = Date.UTC(2026, 9, 2, 12);
const MINUTE = 60_000;
const START = NOW - 3 * 24 * 60 * MINUTE;
const nothing = () => undefined;
const SESSION = {
  id: "s1", native_session_id: "s1-native", runtime_id: "rt", project_id: "p", cwd: "/work",
  parent_session_id: null, delegation: null, root_session_id: "s1", role: "main", title: "Reading",
  summary: null, started_at: START, updated_at: START, activity: { first_at: START, last_at: START },
  stream_state: "indexed",
};
const INDEX = buildThreadIndex([SESSION]);
const runtimeKind = () => "claude-code";

/** A turn is a prompt, a reply, a run of five commands and a closing reply;
 * one second apart, and a twenty-minute pause before every fiftieth turn, so
 * the document has sittings as a working day does. The count cuts the last
 * turn where it falls. */
function conversation(count) {
  const rows = [];
  let at = START;
  for (let turn = 0; rows.length < count; turn += 1) {
    if (turn > 0 && turn % 50 === 0) at += 20 * MINUTE;
    const group = { id: `g${turn}`, kind: "agent_cycle", derivation: "native" };
    const parts = [
      (ordinal) => entry({ type: "user", text: inline(`Step ${turn}: carry on.`), attachments: [] },
        { timeline_id: `r${ordinal}`, ordinal, at, group: { id: `u${turn}`, kind: "user_turn", derivation: "native" } }),
      (ordinal) => reply(ordinal, at, group, `Looking at step ${turn}.`),
      ...Array.from({ length: 5 }, (_, command) => (ordinal) => command_(ordinal, at, group, `make step-${turn}-${command}`)),
      (ordinal) => reply(ordinal, at, group, `Step ${turn} is done.`),
    ];
    for (const part of parts) {
      if (rows.length === count) break;
      const ordinal = rows.length + 1;
      rows.push(part(ordinal));
      at += 1000;
    }
  }
  return rows;
}
function reply(ordinal, at, group, text) {
  return entry({ type: "agent", text: inline(text), attachments: [], citations: [] },
    { timeline_id: `r${ordinal}`, ordinal, at, group, model: "model-a" });
}
function command_(ordinal, at, group, text) {
  return shell(text, { timeline_id: `r${ordinal}`, ordinal, at, group });
}
/** One more row after the last: a command in the last turn, as a live agent sends. */
function arriving(rows) {
  const last = rows.at(-1);
  return [...rows, command_(last.ordinal + 1, last.at + 1000, last.group, "make arrival")];
}

function feedOf(rows) {
  return {
    rows, snapshotReady: true, error: null, retry: nothing, timelineMeta: null, status: "live",
    watermark: null, earlier: { kind: "none" }, earlierNotice: null, earlierAbove: null,
    landed: null, holdEarlier: nothing, revealEarlier: nothing, retryEarlier: nothing,
    dismissEarlierNotice: nothing, canLoadEarlier: false, loadEarlier: nothing,
    loadAnchor: async () => false,
  };
}

/** The document as History's column draws it: the model derived from the
 * loaded rows, the document over it. */
function Reader({ rows, focus = null, highlight = null, index = INDEX }) {
  const model = useMemo(() => transcriptModel(rows, SESSION, null, NOW), [rows]);
  const feed = useMemo(() => feedOf(rows), [rows]);
  return createElement(TranscriptDocument, {
    session: SESSION, model, feed, duringBackfill: false, index, focus, highlightedTimelineId: highlight,
    onFocusConsumed: nothing, onReceipt: nothing, onOpenAttachment: nothing, onOpenPath: nothing,
    getRuntimeKind: runtimeKind, homeDirectory: null, onPillPress: null,
  });
}
const inRoom = (element) => createElement(RoomProvider, { ports, options: { storage: null } }, element);

async function mount(props) {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  await act(async () => root.render(inRoom(createElement(Reader, props))));
  return {
    container,
    async render(next) { await act(async () => root.render(inRoom(createElement(Reader, next)))); },
    async unmount() {
      await act(async () => root.unmount());
      document.body.removeChild(container);
    },
  };
}
/** The renders of the watched components while `step` runs, all its commits. */
async function counted(step) {
  tally = new Map();
  try {
    await step();
    return Object.fromEntries(WATCHED.values().map((name) => [name, tally.get(name) ?? 0]));
  } finally {
    tally = null;
  }
}
/** Call a run head's own press handler, as React calls it on a click. */
async function press(button) {
  const key = Object.keys(button).find((name) => name.startsWith("__reactProps$"));
  assert.ok(key, "the run's head carries its handlers");
  await act(async () => button[key].onClick({ currentTarget: button, target: button }));
}
const lists = (container) => elementsUnder(container).filter((element) => hasClass(element, "tr-activity__list"));
const heads = (container) => elementsUnder(container).filter((element) => hasClass(element, "tr-activity__head"));

/** The reading blocks the document derives, retained across `previous`: its
 * own call, option for option. */
function readingOf(rows, previous = []) {
  const model = transcriptModel(rows, SESSION, null, NOW);
  const cuts = activityCuts(rows, null, rows);
  return retainReadingIdentity(previous, activityPlan(model.plan, {
    gaps: cuts.gaps, watermarkId: cuts.watermarkId, trailingGap: cuts.trailingGap, partial: false,
  }));
}
const blocksOf = (reading) => reading.flatMap((sitting) => sitting.blocks);

/* ── a closed run ─────────────────────────────────────────────────────── */

/** A recorded image, as a tool row carries it. */
const optimized = (digit) => ({ url: `/api/assets/${digit.repeat(64)}.webp`, digest: digit.repeat(64),
  media_type: "image/webp", byte_len: 42 });
const PICTURE = { id: "1", kind: "image", label: "[Image #1]", name: "screen.png", media_type: "image/webp",
  byte_len: 42, dimensions: null, message_ranges: [], source: { type: "asset", asset: { ...optimized("a"),
    image_variants: { rail: optimized("b"), tile: optimized("c"), tile2x: optimized("d"), preview: optimized("e") } } } };

describe("a closed run", () => {
  it("mounts none of its rows, and keeps its line and its rail", () => {
    const rows = conversation(2);
    const group = rows[1].group;
    rows.push(read("/work/screen.png", { timeline_id: "r3", ordinal: 3, at: rows[1].at + 1000, group,
      attachments: [PICTURE] }));
    rows.push(command_(4, rows[2].at + 1000, group, "make check"), reply(5, rows[2].at + 2000, group, "Done."));
    const markup = renderToStaticMarkup(inRoom(createElement(Reader, { rows })));
    assert.equal((markup.match(/class="tr-line tr-fold tr-activity__head"/g) ?? []).length, 1, "the run's line is drawn");
    assert.match(markup, /class="tr-attachments"/, "the run's rail is drawn while it is closed");
    const list = markup.match(/<div id="[^"]*" class="tr-activity__list" hidden="">(.*?)<\/div>/);
    assert.ok(list, "the run's list is there, closed");
    assert.equal(list[1], "", "a closed run's list holds no element");
    assert.equal(markup.includes(`id="${messageDomId("s1", "r4")}"`), false, "no row of the run is mounted");
  });

  it("opens in the landing's own commit when a search lands inside it after the reader closed it", async () => {
    const rows = conversation(8);
    const target = rows[2].timeline_id;
    const reader = await mount({ rows });
    try {
      const [head] = heads(reader.container);
      await press(head);
      assert.equal(head.getAttribute("aria-expanded"), "true", "the first press opens the run");
      await press(head);
      assert.equal(head.getAttribute("aria-expanded"), "false", "the second press closes it");
      let landing = null;
      onCommit = () => {
        if (landing !== null) return;
        const element = document.getElementById(messageDomId("s1", target));
        const [list] = lists(reader.container);
        landing = { element: element !== null, hidden: list.hasAttribute("hidden") };
      };
      try {
        await reader.render({ rows, focus: { sessionId: "s1", timelineId: target } });
      } finally {
        onCommit = null;
      }
      assert.deepEqual(landing, { element: true, hidden: false },
        "the landing's first commit holds the row's element, in an open run");
    } finally {
      await reader.unmount();
    }
  });

  // What a window test finds a closed run by, now that its rows are not there:
  // its rail, whose figures name the rows they came from, and its line, which
  // changes when a row joins the run.
  it("is found by its rail and its line while closed, and a row that joins it mounts when it opens", async () => {
    const rows = conversation(2);
    const group = rows[1].group;
    rows.push(read("/work/screen.png", { timeline_id: "r3", ordinal: 3, at: rows[1].at + 1000, group,
      attachments: [PICTURE] }));
    rows.push(command_(4, rows[1].at + 2000, group, "make check"));
    // A peer's message keeps a row of its own in the run (a second command
    // would join the first command's line).
    const joined = [...rows, entry({ type: "collaboration", event: { kind: "message", channel: "peer",
      sender: "reviewer", recipient: null, team: null, color: null, summary: null, body: inline("Also check the lint."),
      attachments: [], task_id: null, delivery_id: null, status: null, authored_at: null, source_session_id: null,
      source_response_id: null, work_start_timeline_id: null, work_end_timeline_id: null } },
    { timeline_id: "r5", ordinal: 5, at: rows[1].at + 3000, group })];
    const marked = (element) => elementsUnder(element).filter((node) => node.hasAttribute("data-timeline-id"));
    const reader = await mount({ rows });
    try {
      const runs = elementsUnder(reader.container).filter((element) => hasClass(element, "tr-activity"));
      assert.equal(runs.length, 1, "one run");
      const [run] = runs;
      const [head] = heads(reader.container);
      assert.equal(head.getAttribute("aria-expanded"), "false", "the run is closed");
      const rail = run.children.find((element) => hasClass(element, "tr-attachments"));
      assert.ok(rail, "the rail is the run's own child");
      const figures = elementsUnder(rail).filter((element) => element.localName === "figure");
      assert.deepEqual(figures.map((figure) => figure.getAttribute("data-attachment-id").startsWith("s1:r3:")), [true],
        "the rail's figure names the row it came from");
      assert.equal(marked(run).length, 0, "no row of the closed run is there");
      const line = head.getAttribute("aria-label");
      await reader.render({ rows: joined });
      assert.equal(head.getAttribute("aria-expanded"), "false", "a row joining the run leaves it closed");
      assert.notEqual(head.getAttribute("aria-label"), line, "the run's line changes when a row joins it");
      assert.match(head.getAttribute("aria-label"), /\b1 peer message\b/, "and names what joined");
      assert.equal(marked(run).length, 0, "and the row that joined is not there");
      await press(head);
      assert.equal(head.getAttribute("aria-expanded"), "true");
      assert.ok(marked(run).some((node) => node.getAttribute("data-timeline-id") === "r5"),
        "the row that joined is there once the run opens");
    } finally {
      await reader.unmount();
    }
  });
});

/* ── a reading block's identity ───────────────────────────────────────── */

describe("a reading block's identity", () => {
  it("is kept by every block but the last when one row arrives at the end", () => {
    // 65 turns: two sittings, either side of the pause before the fiftieth.
    const rows = conversation(520);
    const before = readingOf(rows);
    assert.equal(before.length, 2);
    const at = rows.at(-1);
    const prompt = entry({ type: "user", text: inline("And the next step."), attachments: [] },
      { timeline_id: "r521", ordinal: 521, at: at.at + 1000, group: { id: "u-next", kind: "user_turn", derivation: "native" } });
    const after = readingOf([...rows, prompt], before);
    const old = blocksOf(before);
    const next = blocksOf(after);
    assert.equal(next.length, old.length + 1, "the prompt is one new block");
    const same = next.slice(0, -1).filter((block, index) => block === old[index]).length;
    console.log(`identity: ${same} of ${old.length} blocks are the same object after one arriving prompt`);
    assert.equal(same, old.length, "every block but the last is the previous object");
    assert.equal(after.slice(0, -1).every((sitting, index) => sitting === before[index]), true,
      "every sitting but the last is the previous object");
  });
});

/* ── a missing stretch before a session's last, finished end ─────────── */

/** A prompt and its reply, then rows 3 to 5 missing, then the turn's end: it
 * finished, so it draws nothing, and nothing drawn follows it. */
function endedAfterAStretch() {
  const rows = conversation(2);
  const end = entry({ type: "notice", notice: { type: "turn_ended", outcome: "finished", reason: null } },
    { timeline_id: "r6", ordinal: 6, at: rows[1].at + 1000, group: rows[1].group });
  return [...rows, end];
}

describe("an ended session whose last turn finished after missing rows", () => {
  it("ends the document's reading in one gap block of their count", () => {
    const rows = endedAfterAStretch();
    const blocks = blocksOf(readingOf(rows));
    assert.deepEqual(blocks.map((block) => block.kind), ["prompt", "reply", "gap"]);
    assert.equal(blocks[2].count, 3);
    assert.equal(blocks[2].key, "gap:s1:r6");
  });

  it("is drawn by the document itself", () => {
    const markup = renderToStaticMarkup(inRoom(createElement(Reader, { rows: endedAfterAStretch() })))
      .replaceAll("<!-- -->", "");
    assert.equal((markup.match(/class="tr-mark tr-mark--gap"/g) ?? []).length, 1, "one gap is drawn");
    assert.match(markup, /gap · 3 messages not indexed/);
  });
});

/* ── the tail's count of new messages ─────────────────────────────────── */

/** The column's tail hook over a scroller of the in-memory document, told
 * each layout the document draws, as the column tells it. */
async function mountTail() {
  const scroller = document.createElement("div");
  const container = document.createElement("div");
  document.body.appendChild(container);
  const ref = { current: scroller };
  let tail = null;
  function Tail() {
    tail = useTranscriptTail(ref, "s1", true, false);
    return null;
  }
  const root = createRoot(container);
  await act(async () => root.render(createElement(Tail)));
  return {
    get unseen() { return tail.unseen; },
    async layout(rows) {
      await act(async () => tail.onLayout({ sessionId: "s1", rows, ready: true, readySessionIds: ["s1"],
        elementForRow: () => null }));
    },
    async pause() { await act(async () => tail.pause()); },
    async unmount() {
      await act(async () => root.unmount());
      document.body.removeChild(container);
    },
  };
}

describe("the tail's count of new messages", () => {
  const ending = (rows, outcome) => {
    const last = rows.at(-1);
    return [...rows, entry({ type: "notice", notice: { type: "turn_ended", outcome, reason: null } },
      { timeline_id: `r${last.ordinal + 1}`, ordinal: last.ordinal + 1, at: last.at + 1000, group: last.group })];
  };
  const prompting = (rows) => {
    const last = rows.at(-1);
    return [...rows, entry({ type: "user", text: inline("And the next step."), attachments: [] },
      { timeline_id: `r${last.ordinal + 1}`, ordinal: last.ordinal + 1, at: last.at + 1000,
        group: { id: "u-next", kind: "user_turn", derivation: "native" } })];
  };

  it("counts no turn that finished while the reader is away, and counts what is drawn after it", async () => {
    const tail = await mountTail();
    try {
      const opened = conversation(2);
      await tail.layout(opened);
      await tail.pause();
      const ended = ending(opened, "finished");
      await tail.layout(ended);
      assert.equal(tail.unseen, 0, "a turn that finished is not a new message");
      await tail.layout(prompting(ended));
      assert.equal(tail.unseen, 1, "the prompt after it is one");
    } finally {
      await tail.unmount();
    }
  });

  it("counts a turn that failed, which is drawn", async () => {
    const tail = await mountTail();
    try {
      const opened = conversation(2);
      await tail.layout(opened);
      await tail.pause();
      await tail.layout(ending(opened, "failed"));
      assert.equal(tail.unseen, 1);
    } finally {
      await tail.unmount();
    }
  });
});

/* ── one arriving row ─────────────────────────────────────────────────── */

describe("one arriving row", () => {
  it("renders at most three reading blocks, and a closed run mounts nothing, at 200 rows and at 5,188", async () => {
    // Measured for both sizes first, then held to the budget: the pair is
    // printed on a tree that misses it too.
    const measured = [];
    for (const count of [200, 5188]) {
      const rows = conversation(count);
      const next = arriving(rows);
      const before = readingOf(rows);
      const old = new Set(blocksOf(before));
      const reused = blocksOf(readingOf(next, before)).filter((block) => old.has(block)).length;
      const reader = await mount({ rows });
      try {
        const elements = elementsUnder(reader.container).length;
        const inside = lists(reader.container).reduce((sum, list) => sum + elementsUnder(list).length, 0);
        const renders = await counted(() => reader.render({ rows: next }));
        const runs = blocksOf(before).filter((block) => block.kind === "activity").length;
        console.log(`pair: rows=${count} runs=${runs} blocks=${old.size} sittings=${before.length} · ` +
          `elements mounted with every run closed=${elements} (inside closed lists ${inside}) · ` +
          `blocks reused across one arrival=${reused} of ${old.size} · renders for one arrival: ` +
          Object.entries(renders).map(([name, value]) => `${name}=${value}`).join(" "));
        measured.push({ count, inside, renders });
      } finally {
        await reader.unmount();
      }
    }
    for (const { count, inside, renders } of measured) {
      assert.equal(inside, 0, `${count} rows: no element inside a closed run's list`);
      assert.ok(renders.ReadingBlockView > 0, `${count} rows: an arrival renders its own block`);
      assert.ok(renders.ReadingBlockView <= 3, `${count} rows: ${renders.ReadingBlockView} blocks rendered for one arrival`);
    }
  });
});

/* ── one run's disclosure ─────────────────────────────────────────────── */

describe("one run's disclosure", () => {
  it("re-renders that run's group alone, at 16, 200 and 5,188 rows", async () => {
    const measured = [];
    for (const count of [16, 200, 5188]) {
      const rows = conversation(count);
      const reader = await mount({ rows });
      try {
        const drawn = heads(reader.container);
        const [first, second] = drawn;
        assert.ok(first && second, "two runs are drawn");
        const renders = await counted(() => press(first));
        assert.equal(first.getAttribute("aria-expanded"), "true");
        assert.equal(second.getAttribute("aria-expanded"), "false");
        console.log(`press: rows=${count} runs=${drawn.length} · run groups rendered for one press=${renders.ActivityGroup}`);
        measured.push({ count, groups: renders.ActivityGroup });
      } finally {
        await reader.unmount();
      }
    }
    for (const { count, groups } of measured) {
      assert.equal(groups, 1, `${count} rows: one press rendered ${groups} run groups`);
    }
  });
});

/* ── a press on a forced run ──────────────────────────────────────────── */

/** A peer's message, which keeps a row of its own in a run. */
function peer(ordinal, at, group, text) {
  return entry({ type: "collaboration", event: { kind: "message", channel: "peer", sender: "reviewer",
    recipient: null, team: null, color: null, summary: null, body: inline(text), attachments: [], task_id: null,
    delivery_id: null, status: null, authored_at: null, source_session_id: null, source_response_id: null,
    work_start_timeline_id: null, work_end_timeline_id: null } }, { timeline_id: `r${ordinal}`, ordinal, at, group });
}
/** A delegate line: the first one to name a worker owns its thread, a later
 * one is a link back to it. */
function delegate(ordinal, at, group, childId) {
  return entry({ type: "tool_use", tool: {
    correlation: { key: `d${ordinal}`, derivation: "native_id" },
    native: { id: `d${ordinal}`, namespace: null, name: "Agent", provider: null },
    status: { value: "succeeded", basis: "native_terminal_record" },
    action: { type: "delegate", agent_kind: "general-purpose", name: childId, model: null, mode: null, team: null,
      color: null, objective: inline(`Work for ${childId}.`), child_session_id: childId, resume_id: null,
      background: true, orphan_result_summary: null },
    attachments: [], failure: null, timing: null,
  } }, { timeline_id: `r${ordinal}`, ordinal, at, group });
}
const worker = (id, title, role = "subagent") => ({ ...SESSION, id, native_session_id: `${id}-native`,
  parent_session_id: "s1", root_session_id: "s1", role, title });
const opening = (ordinal, at, text) => entry({ type: "user", text: inline(text), attachments: [] },
  { timeline_id: `r${ordinal}`, ordinal, at, group: { id: `u${ordinal}`, kind: "user_turn", derivation: "native" } });

const runsIn = (container) => elementsUnder(container).filter((element) => hasClass(element, "tr-activity"));
const markedIn = (element) => elementsUnder(element)
  .filter((node) => node.hasAttribute("data-timeline-id")).map((node) => node.getAttribute("data-timeline-id"));
/** The n-th run: whether its head says open, whether its list is hidden, and
 * the rows mounted under it. */
function runState(container, at = 0) {
  const run = runsIn(container)[at];
  const head = run.children.find((element) => hasClass(element, "tr-activity__head"));
  const list = run.children.find((element) => hasClass(element, "tr-activity__list"));
  return { open: head.getAttribute("aria-expanded") === "true", hidden: list.hasAttribute("hidden"), rows: markedIn(run) };
}
const CLOSED = { open: false, hidden: true, rows: [] };
const runHead = (container, at = 0) => heads(container)[at];
const lineOf = (container, id) => elementsUnder(container)
  .find((element) => hasClass(element, "tr-line") && element.getAttribute("data-timeline-id") === id);
/** What `read` finds in the first commit `step` makes. */
async function firstCommit(step, read) {
  let first = null;
  onCommit = () => { if (first === null) first = read(); };
  try {
    await step();
  } finally {
    onCommit = null;
  }
  return first;
}

describe("a press on a forced run", () => {
  /** A prompt, a reply, a run of a command and a peer's message (each keeps an
   * element of its own), and a closing reply. */
  function landingRun() {
    const rows = conversation(2);
    const group = rows[1].group;
    const at = rows[1].at;
    rows.push(command_(3, at + 1000, group, "make check"), peer(4, at + 2000, group, "Also check the lint."),
      reply(5, at + 3000, group, "Done."));
    return rows;
  }

  it("closes a run a landing opened; another landing opens it again; the ring's end leaves it as the reader left it", async () => {
    const rows = landingRun();
    const reader = await mount({ rows });
    try {
      assert.deepEqual(runState(reader.container), CLOSED, "the run starts closed");
      const landed = await firstCommit(() => reader.render({ rows, focus: { sessionId: "s1", timelineId: "r3" } }),
        () => runState(reader.container));
      assert.deepEqual(landed, { open: true, hidden: false, rows: ["r3", "r4"] }, "the landing's own commit opens the run");
      // The column consumes the focus and rings the row it landed on.
      await reader.render({ rows, highlight: "r3" });
      assert.equal(runState(reader.container).open, true);
      await press(runHead(reader.container));
      assert.deepEqual(runState(reader.container), CLOSED, "a press closes the run while the ring stands");
      await reader.render({ rows, highlight: "r3" });
      assert.deepEqual(runState(reader.container), CLOSED, "and it stays closed while the same ring stands");
      const again = await firstCommit(
        () => reader.render({ rows, focus: { sessionId: "s1", timelineId: "r4" }, highlight: "r3" }),
        () => runState(reader.container));
      assert.deepEqual(again, { open: true, hidden: false, rows: ["r3", "r4"] },
        "a landing on another row of the run opens it again, in its own commit");
      await reader.render({ rows, highlight: "r4" });
      assert.equal(runState(reader.container).open, true);
      await reader.render({ rows });
      assert.deepEqual(runState(reader.container), CLOSED,
        "once the ring clears, the run is as the reader left it before the first landing");
    } finally {
      await reader.unmount();
    }
  });

  it("keeps a landing's run open after its ring clears when the reader did not press it", async () => {
    const rows = landingRun();
    const reader = await mount({ rows });
    try {
      await reader.render({ rows, focus: { sessionId: "s1", timelineId: "r4" } });
      await reader.render({ rows, highlight: "r4" });
      const cleared = await firstCommit(() => reader.render({ rows }), () => runState(reader.container));
      assert.equal(cleared.open, true, "the run the landing opened stays open in the commit the ring clears");
      assert.equal(runState(reader.container).open, true, "and after it");
      await press(runHead(reader.container));
      assert.deepEqual(runState(reader.container), CLOSED, "a press closes it, as any open run");
    } finally {
      await reader.unmount();
    }
  });

  it("closes a run a revealed worker opened; another worker opens it again; the reveal moving away leaves it as the reader left it", async () => {
    // Run 0 owns two workers' threads, run 1 a third's; run 2 links back to all three.
    const group = { id: "g-w", kind: "agent_cycle", derivation: "native" };
    const at = (n) => START + n * 1000;
    const rows = [
      opening(1, at(1), "Send the workers."), reply(2, at(2), group, "Two workers, then a third."),
      delegate(3, at(3), group, "wa"), delegate(4, at(4), group, "wb"),
      reply(5, at(5), group, "The third."), delegate(6, at(6), group, "wc"),
      reply(7, at(7), group, "Checking back."),
      delegate(8, at(8), group, "wa"), delegate(9, at(9), group, "wb"), delegate(10, at(10), group, "wc"),
      reply(11, at(11), group, "All three answered."),
    ];
    const index = buildThreadIndex([SESSION, worker("wa", "Read the parser"), worker("wb", "Read the docs"),
      worker("wc", "Run the checks")]);
    const reader = await mount({ rows, index });
    try {
      assert.equal(runsIn(reader.container).length, 3, "three runs");
      await press(runHead(reader.container, 2));
      assert.deepEqual(runState(reader.container, 2).rows.filter((id) => ["r8", "r9", "r10"].includes(id)),
        ["r8", "r9", "r10"], "the run of links is open");
      assert.deepEqual(runState(reader.container, 0), CLOSED, "the run that owns two threads starts closed");
      const revealed = await firstCommit(() => press(lineOf(reader.container, "r8")), () => runState(reader.container, 0));
      assert.equal(revealed.open, true, "revealing a worker opens its run in that commit");
      assert.ok(revealed.rows.includes("r3"), "with the worker's own line in it");
      await press(runHead(reader.container, 0));
      assert.deepEqual(runState(reader.container, 0), CLOSED, "a press closes the run while the worker stays revealed");
      const other = await firstCommit(() => press(lineOf(reader.container, "r9")), () => runState(reader.container, 0));
      assert.equal(other.open, true, "revealing another worker of the run opens it again, in that commit");
      assert.ok(other.rows.includes("r4"));
      await press(lineOf(reader.container, "r10"));
      assert.equal(runState(reader.container, 1).open, true, "the third worker's run opens");
      assert.deepEqual(runState(reader.container, 0), CLOSED,
        "the first run, no longer revealed, is as the reader left it before the first reveal");
      assert.equal(runState(reader.container, 2).open, true, "the run of links stays as the reader left it");
    } finally {
      await reader.unmount();
    }
  });
});

/* ── reading identity's equality ──────────────────────────────────────── */

describe("reading identity's equality", () => {
  it("compares plain objects by their own keys, and anything else that is not a list, a map or a set by identity", () => {
    class Mark {}
    assert.deepEqual({
      dates: sameValue(new Date(1), new Date(2)),
      patterns: sameValue(/a/, /b/),
      instances: sameValue(new Mark(), new Mark()),
    }, { dates: false, patterns: false, instances: false },
    "two dates of different times, two patterns, two instances of a class with no own keys");
    const day = new Date(1);
    assert.equal(sameValue(day, day), true, "one date is itself");
    assert.equal(sameValue({ a: 1, b: [1, { c: new Map([["d", new Set([2])]]) }] },
      { a: 1, b: [1, { c: new Map([["d", new Set([2])]]) }] }), true, "two plain objects with equal keys");
    assert.equal(sameValue(Object.assign(Object.create(null), { a: 1 }), Object.assign(Object.create(null), { a: 1 })),
      true, "two objects with no prototype and equal keys");
    assert.equal(sameValue({ at: new Date(1) }, { at: new Date(1) }), false, "a plain object holding two dates");
  });
});

/* ── a block that draws a worker's thread ─────────────────────────────── */

describe("a block that draws a worker's thread", () => {
  it("renders again when the index, the focus or the roster changes, and a plain block beside it does not", async () => {
    const group = { id: "g-s", kind: "agent_cycle", derivation: "native" };
    const at = (n) => START + n * 1000;
    const rows = [
      opening(1, at(1), "Send a worker."), reply(2, at(2), group, "Sending one."),
      delegate(3, at(3), group, "wa"),
      reply(4, at(4), group, "While it reads, a check."), command_(5, at(5), group, "make check"),
      reply(6, at(6), group, "Both are done."),
    ];
    const blocks = blocksOf(readingOf(rows));
    const keyOf = (id) => blocks.find((block) => readingBlockRows(block).some((row) => row.timeline_id === id)).key;
    const owner = keyOf("r3");
    const plain = [keyOf("r1"), keyOf("r2"), keyOf("r4"), keyOf("r6")];
    const run = keyOf("r5");
    const first = buildThreadIndex([SESSION, worker("wa", "Read the parser")]);
    const renamed = buildThreadIndex([SESSION, worker("wa", "Read the docs")]);
    const joined = buildThreadIndex([SESSION, worker("wa", "Read the docs"), worker("tm", "Reviewer", "team")]);
    const focus = { sessionId: "wa", timelineId: "wa-r1" };
    const title = (container) => elementsUnder(container)
      .find((element) => hasClass(element, "tr-sub__name"))?.getAttribute("title") ?? null;
    const reader = await mount({ rows, index: first });
    try {
      await press(runHead(reader.container, 0));
      await press(lineOf(reader.container, "r3"));
      assert.equal(title(reader.container), "Read the parser", "the worker's thread is drawn in its run");
      const steps = [
        ["the index", { rows, index: renamed }],
        ["the focus", { rows, index: renamed, focus }],
        ["the roster", { rows, index: joined, focus }],
      ];
      for (const [name, props] of steps) {
        blockKeys = [];
        try {
          await reader.render(props);
          const rendered = [...new Set(blockKeys)];
          console.log(`scope: ${name} changed · reading blocks rendered: ${rendered.map((key) =>
            key === owner ? "the worker's run" : key === run ? "the plain run" : plain.includes(key) ? "a plain block" : key).join(", ")}`);
          assert.ok(rendered.includes(owner), `${name}: the block that draws the worker's thread renders`);
          assert.deepEqual(rendered.filter((key) => plain.includes(key)), [], `${name}: no plain block beside it renders`);
          if (name !== "the roster") assert.deepEqual(rendered, [owner], `${name}: it alone renders`);
        } finally {
          blockKeys = null;
        }
        if (name === "the index") assert.equal(title(reader.container), "Read the docs", "the thread's title follows the index");
      }
    } finally {
      await reader.unmount();
    }
  });
});
