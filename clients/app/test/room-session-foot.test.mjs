// R12 — the host's foot under the conversation (`RoomSessionFoot`). Given
// one for the session ④ shows, the column stands the host's content on the
// transcript's measure in a box of the foot's height at its foot, over a fade
// of the room's own, and carries that height to the lines' end and to the
// floating controls. Given none, or a null for the session, the column is as
// rosetta's app shows it; the reader stands none. The server render covers
// what is drawn; room-host.electron.mjs measures where it stands.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { TranscriptColumn } from "../../room/src/components/Transcript.tsx";
import { createDemoPorts } from "../../room/src/fixtures/index.ts";
import { hostInputsOf } from "../../room/src/host-inputs.ts";
import { RoomProvider } from "../../room/src/room-context.tsx";

const ROOM = fileURLToPath(new URL("../../room/", import.meta.url));
const fromRoom = createRequire(path.join(ROOM, "package.json"));
const { createElement } = fromRoom("react");
const { renderToStaticMarkup } = fromRoom("react-dom/server");
const sheet = (name) => readFileSync(path.join(ROOM, "src/styles", name), "utf8");

const NOW = Date.UTC(2026, 11, 16, 12);
const HOUR = 3_600_000;
const nothing = () => undefined;

function session(id) {
  return {
    id, native_session_id: `${id}-native`, runtime_id: "rt", project_id: "p", cwd: "/work",
    parent_session_id: null, delegation: null, root_session_id: id, role: "main",
    title: `Title ${id}`, summary: null, started_at: NOW - 2 * HOUR, updated_at: NOW - HOUR,
    activity: { first_at: NOW - 2 * HOUR, last_at: NOW - HOUR }, stream_state: "indexed",
  };
}

function feedOf() {
  return {
    rows: [], snapshotReady: true, error: null, retry: nothing, timelineMeta: null, status: "live",
    watermark: null, earlier: { kind: "none" }, earlierNotice: null, earlierAbove: null,
    landed: null, holdEarlier: nothing, revealEarlier: nothing, retryEarlier: nothing,
    dismissEarlierNotice: nothing, canLoadEarlier: false, loadEarlier: nothing,
    loadAnchor: async () => false,
  };
}

/** The column as HistoryRoom draws it, for `row`, with these props of its own. */
function column(row, props = {}) {
  return renderToStaticMarkup(createElement(RoomProvider, { ports: createDemoPorts(), options: { storage: null } },
    createElement(TranscriptColumn, {
      session: row, duringBackfill: false, sessions: row === null ? [] : [row], project: null,
      feed: feedOf(), focus: null, onFocusConsumed: nothing, onReceipt: nothing,
      emptyPrompt: "Pick a session", stepper: null, onStepMatch: nothing, onDismissStepper: nothing,
      getRuntimeKind: () => "claude-code", homeDirectory: null, ...props,
    })));
}

/** A host's foot: its content names the session it was made for. */
const footOf = (row, height = 42) => ({
  content: createElement("div", { "data-host-foot": row.id },
    createElement("button", { type: "button", "data-foot-act": "" }, "Go")),
  height,
});

/** The start tag of the first element whose class list holds `name`. */
function tagOf(markup, name) {
  const found = [...markup.matchAll(/<[a-z][\w-]*\b[^>]*>/g)]
    .map(([tag]) => tag)
    .find((tag) => (tag.match(/\bclass="([^"]*)"/)?.[1] ?? "").split(" ").includes(name));
  return found ?? null;
}

test("with no foot the column stands none, as rosetta's app shows it", () => {
  const markup = column(session("s1"));
  assert.doesNotMatch(markup, /ah-sessionfoot/);
  assert.doesNotMatch(tagOf(markup, "ah-col--measure"), /data-foot/);
  assert.doesNotMatch(tagOf(markup, "ah-col--measure"), /--ah-session-foot/);
});

test("a host's foot stands on the measure at the column's foot, over the room's fade", () => {
  const row = session("s1");
  const markup = column(row, { foot: footOf(row) });
  const col = tagOf(markup, "ah-col--measure");
  assert.match(col, /data-foot=""/);
  assert.match(col, /--ah-session-foot:42px/);
  // one layer: the room's fade, then the measure holding the host's content
  assert.equal(markup.match(/class="ah-sessionfoot"/g)?.length, 1);
  assert.match(markup,
    /<div class="ah-sessionfoot"><div class="ah-sessionfoot__fade" aria-hidden="true"><\/div><div class="ah-sessionfoot__measure"><div data-host-foot="s1"><button type="button" data-foot-act="">Go<\/button><\/div><\/div><\/div>/);
});

test("the foot comes after the lines and the floating controls, so a key reaches it last", () => {
  const row = session("s1");
  const markup = column(row, { foot: footOf(row) });
  const at = (pattern) => markup.search(pattern);
  assert.ok(at(/class="ah-scroll tr-scroll"/) < at(/class="ah-sessionfoot"/));
  assert.ok(at(/class="ah-newpill"/) < at(/class="ah-sessionfoot"/));
  assert.ok(at(/class="tr-prompt-jump"/) < at(/class="ah-sessionfoot"/));
});

test("no session, or the reader, stands no foot", () => {
  const row = session("s1");
  assert.doesNotMatch(column(null, { foot: footOf(row) }), /ah-sessionfoot|data-foot/);
  assert.doesNotMatch(column(row, { foot: footOf(row), reader: true }), /ah-sessionfoot|data-foot/);
});

test("a height that is no length stands the foot at none", () => {
  const row = session("s1");
  assert.match(tagOf(column(row, { foot: footOf(row, Number.NaN) }), "ah-col--measure"), /--ah-session-foot:0px/);
  assert.match(tagOf(column(row, { foot: footOf(row, -8) }), "ah-col--measure"), /--ah-session-foot:0px/);
});

test("the room takes the foot from its props with the host's other inputs", () => {
  const sessionFoot = (row) => footOf(row);
  assert.equal(hostInputsOf({ sessionFoot }).sessionFoot, sessionFoot);
  assert.equal(hostInputsOf({}).sessionFoot, undefined);
});

test("the foot's height reaches the lines' end and the floating controls, and its edges are the lines' own", () => {
  const css = sheet("host-inputs.css");
  const rule = (selector) => {
    const start = css.indexOf(`${selector} {`);
    assert.notEqual(start, -1, selector);
    return css.slice(start, css.indexOf("}", start));
  };
  assert.match(rule(".ah-col--measure[data-foot] .tr-scroll"),
    /padding-bottom: calc\(var\(--ah-scroll-foot, 32px\) \+ var\(--ah-session-foot\)\)/);
  assert.match(rule(".ah-col--measure[data-foot] .tr-scroll"),
    /scroll-padding-bottom: calc\(var\(--ah-scroll-foot, 32px\) \+ var\(--ah-session-foot\)\)/);
  assert.match(rule(".ah-col--measure[data-foot] .ah-newpill"),
    /bottom: calc\(var\(--ah-floating-foot, 24px\) \+ var\(--ah-session-foot\)\)/);
  assert.match(rule(".ah-col--measure[data-foot] .tr-prompt-jump"),
    /bottom: calc\(var\(--composer-h\) \+ 28px \+ var\(--ah-session-foot\)\)/);
  // a conversation's wait ends where the foot begins: the foot stays pressable while the messages load
  assert.match(rule(".ah-col--measure[data-foot] .tr-loading"), /bottom: var\(--ah-session-foot\)/);
  assert.match(rule(".ah-sessionfoot"), /pointer-events: none/);
  assert.match(rule(".ah-sessionfoot"), /container: measure \/ inline-size/);
  // the measure is the transcript's own: its width and gutters, and the gutter it takes in a narrow column
  const lines = sheet("transcript.css");
  const tr = lines.slice(lines.indexOf(".tr {"), lines.indexOf("}", lines.indexOf(".tr {")));
  assert.match(tr, /max-width: 68ch; margin: 0 auto; padding: 28px 28px 30px/);
  assert.match(rule(".ah-sessionfoot__measure"), /max-width: 68ch; margin: 0 auto; padding: 0 28px/);
  assert.match(lines, /@container measure \(max-width: 759\.98px\) \{\n {2}\.tr \{ [^}]*padding-left: 60px; padding-right: 60px; \}/);
  assert.match(css, /@container measure \(max-width: 759\.98px\) \{\n {2}\.ah-sessionfoot__measure \{ padding-left: 60px; padding-right: 60px; \}/);
});
