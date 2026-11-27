// The conversation entry (`@vibefield/rosetta-room/conversation`) stays a small door. A host that draws a
// conversation loads the view, its window and its words, and nothing of the room's file viewer, charts, worktree,
// git or search, no mille and no Radix package, and a stylesheet that imports none either. The entry is walked as
// a bundler walks it: its static imports, every one resolved to a file (support/import-graph.mjs).
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { importGraph } from "./support/import-graph.mjs";

const SRC = fileURLToPath(new URL("../../room/src/", import.meta.url));
const ENTRY = path.join(SRC, "conversation", "index.ts");
const graph = importGraph([ENTRY]);
const reached = graph.files.map((file) => path.relative(SRC, file).split(path.sep).join("/")).sort();

// The only parts of the file viewer the entry may reach: what a reply's text and a picture's address are made with.
const VIEWER_HELPERS = [/^components\/file-viewer\/image-resource\.ts$/, /^components\/file-viewer\/kinds\.ts$/,
  /^components\/file-viewer\/markdown\//, /^components\/file-viewer\/syntax\//];

test("the entry reaches no dialog, view, chart, worktree, git, search or whole room", () => {
  const forbidden = [
    /^components\/(?:charts|git|search|worktree|projects|sessions|artifacts|ui)\//,
    /^components\/[A-Za-z]+\.tsx$/,
    /^HistoryRoom\.tsx$/, /^TranscriptReader\.tsx$/, /^room-context\.tsx$/, /^host-inputs\.ts$/, /^fixtures\//,
    /ConversationGallery/, /FileViewerDialog/, /ImageGalleryDialog/, /rosetta-client/,
  ];
  const found = reached.filter((file) => forbidden.some((pattern) => pattern.test(file)));
  assert.deepEqual(found, [], `the entry's graph reaches ${found.join(", ")}`);
  const viewer = reached.filter((file) => file.startsWith("components/file-viewer/"));
  assert.deepEqual(viewer.filter((file) => !VIEWER_HELPERS.some((pattern) => pattern.test(file))), [],
    "of the file viewer, only the helpers a reply's text is made with");
  assert.ok(reached.includes("conversation/ConversationView.tsx") && reached.includes("conversation/feed.ts"), "and it does reach the view");
});

test("it imports no package but React and the virtualizer, and not the room's whole sheet", () => {
  const allowed = new Set(["react", "react-dom", "@tanstack/react-virtual"]);
  const stray = graph.packages.filter((name) => !allowed.has(name));
  assert.deepEqual(stray, [], `a package the entry should not import: ${stray.map((name) => graph.chain(name).join(" → ")).join("; ")}`);
  assert.deepEqual(graph.packages.filter((name) => /^@(?:vibecook|radix-ui)\//.test(name)), []);
  const sheets = reached.filter((file) => file.endsWith(".css"));
  assert.deepEqual(sheets.filter((file) => /room\.css$|history-room/.test(file)), [], "the room's sheet is a host's choice");
});

test("conversation.css imports no mille sheet, and no sheet of its own imports one", () => {
  for (const name of ["conversation.css", "conversation-turn.css"]) {
    const sheet = readFileSync(path.join(SRC, "styles", name), "utf8");
    for (const [, specifier] of sheet.matchAll(/@import\s+(?:url\()?\s*["']?([^"')\s;]+)/g)) {
      assert.match(specifier, /^\.\//, `${name} imports ${specifier}`);
      assert.doesNotMatch(specifier, /vibecook|mille|radix/i, `${name} imports ${specifier}`);
    }
    assert.doesNotMatch(sheet, /@vibecook|mille-ui/, `${name} names a mille package`);
  }
});

test("the entry loads and names the view", async () => {
  const entry = await import(new URL(`file://${ENTRY}`).href);
  assert.ok(entry.ConversationView, "ConversationView");
  assert.equal(typeof entry.conversationRowsOf, "function");
  assert.equal(typeof entry.isTurnsUnsupported, "function");
  assert.equal(entry.CONVERSATION_WORDS.label, "Conversation");
});
