// The transcript's shared parts without the room around them. The reply's
// prose, the attachment rail, a video's tile, the compaction marker and the
// attachment reader are drawn by the room's reader and by a lighter
// conversation view with no room above it. Three promises make that possible:
//
// - Their static import graph reaches no file viewer dialog, view or
//   registry, no chart, worktree, git or search part, no room shell, and no
//   mille or Radix package, so a host can load them apart from the room.
// - They read a small context of their own (`PartsContext`). The room
//   provides it from its own ports, so History draws them as it always has.
// - Prose can draw its links inert, for a host that opens nothing from a
//   message it shows.
//
// Server rendering only: no DOM, no daemon, every fixture synthesized here.
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { importGraph } from "./support/import-graph.mjs";
import { kindOfName } from "../../room/src/components/file-viewer/kinds.ts";
import { MarkdownBlocks } from "../../room/src/components/file-viewer/markdown/render.tsx";
import { parseMarkdown } from "../../room/src/components/file-viewer/markdown/index.ts";
import { resolveKind } from "../../room/src/components/file-viewer/registry.ts";
import { Attachments } from "../../room/src/components/transcript/Attachments.tsx";
import { Compaction, SummaryBody } from "../../room/src/components/transcript/Compaction.tsx";
import { Prose } from "../../room/src/components/transcript/Prose.tsx";
import { VideoTile } from "../../room/src/components/transcript/VideoTile.tsx";
import { attachmentViewerName } from "../../room/src/components/transcript/attachment-file-source.ts";
import { createDemoPorts } from "../../room/src/fixtures/index.ts";
import { createRoomStorage } from "../../room/src/lib/room-storage.ts";
import { createSessionLeases } from "../../room/src/lib/session-leases.ts";
import { PartsContext, ReadingSessionProvider, useCopyText, useParts } from "../../room/src/parts-context.tsx";
import { RoomProvider, useRoom } from "../../room/src/room-context.tsx";

const ROOM = fileURLToPath(new URL("../../room/", import.meta.url));
const SRC = path.join(ROOM, "src");
const fromRoom = createRequire(path.join(ROOM, "package.json"));
const { createElement } = fromRoom("react");
const { renderToStaticMarkup } = fromRoom("react-dom/server");

/* ── the import graph ────────────────────────────────────────────────── */

const PARTS = [
  "components/transcript/Prose.tsx",
  "components/transcript/Attachments.tsx",
  "components/transcript/VideoTile.tsx",
  "components/transcript/Compaction.tsx",
  "components/transcript/attachment-file-source.ts",
];
const FORBIDDEN_FILES = [
  ["the file viewer's index", (rel) => rel === "components/file-viewer/index.ts"],
  ["the file viewer's dialog", (rel) => /(?:^|\/)FileViewerDialog\.tsx?$/.test(rel)],
  ["the file viewer's registry", (rel) => rel === "components/file-viewer/registry.ts"],
  ["a file view", (rel) => rel.startsWith("components/file-viewer/views/")],
  ["the minimap", (rel) => rel.startsWith("components/file-viewer/minimap/")],
  ["a chart", (rel) => /(?:^|\/)charts\//.test(rel)],
  ["the worktree", (rel) => /(?:^|\/)worktree\//.test(rel)],
  ["git", (rel) => /(?:^|\/)git\//.test(rel)],
  ["search", (rel) => /(?:^|\/)search\//.test(rel)],
  ["the room", (rel) => /(?:^|\/)HistoryRoom\.tsx?$/.test(rel)],
];
const FORBIDDEN_PACKAGES = [/^@vibecook\//, /^@radix-ui\//];

test("the shared parts' static imports reach no viewer, chart, worktree, git, search or room, and no mille or Radix", () => {
  const graph = importGraph(PARTS.map((part) => path.join(SRC, part)));
  const rel = (file) => path.relative(SRC, file).split(path.sep).join("/");
  const shown = (node) => graph.chain(node).map((step) => (path.isAbsolute(step) ? rel(step) : step)).join(" → ");
  const reached = [];
  for (const file of graph.files) {
    for (const [what, matches] of FORBIDDEN_FILES) {
      if (matches(rel(file))) reached.push(`${what}: ${shown(file)}`);
    }
  }
  for (const name of graph.packages) {
    if (FORBIDDEN_PACKAGES.some((pattern) => pattern.test(name))) reached.push(`a package: ${shown(name)}`);
  }
  assert.deepEqual(reached, []);
  // The walk did reach the parts' own pieces, so an empty answer means something.
  for (const piece of ["components/file-viewer/markdown/render.tsx", "components/file-viewer/kinds.ts",
    "components/transcript/video-source.ts", "components/transcript/MessagePreview.tsx", "parts-context.tsx"]) {
    assert.ok(graph.files.some((file) => rel(file) === piece), piece);
  }
  // Nor do they read the room's own context.
  assert.equal(graph.files.some((file) => rel(file) === "room-context.tsx"), false, shown(path.join(SRC, "room-context.tsx")));
  assert.ok(graph.packages.includes("react"));
});

test("the walker keeps an import of types alone out of the graph, and follows a re-export", () => {
  // attachment-file-source imports the file viewer's types with `import type`:
  // erased, so no edge to them.
  const graph = importGraph([path.join(SRC, "components/transcript/attachment-file-source.ts")]);
  const rel = (file) => path.relative(SRC, file).split(path.sep).join("/");
  assert.equal(graph.files.some((file) => rel(file) === "components/file-viewer/types.ts"), false);
  // The room's context re-exports the parts' hooks: a re-export is an edge.
  const room = importGraph([path.join(SRC, "room-context.tsx")]);
  assert.ok(room.files.some((file) => rel(file) === "parts-context.tsx"));
});

/* ── a file's kind, without its viewer ───────────────────────────────── */

test("a name's kind is the registry's, view for view", () => {
  for (const name of ["shot.png", "SHOT.JPG", "x.jpeg", "a.gif", "a.webp", "a.avif", "a.bmp", "a.ico", "a.apng",
    "diagram.svg", "notes.md", "page.html", "main.rs", "index.ts", "data.json", "Makefile", "README", "clip.mp4",
    "clip.mov", "archive.tar.gz", "font.woff2", "odd.xyz", "", "Image"]) {
    const named = kindOfName(name);
    const resolved = resolveKind(name);
    assert.equal(named.viewer, resolved.viewer.id, name);
    assert.equal(named.label, resolved.label, name);
    assert.equal(named.language, resolved.language, name);
    assert.equal(named.mime, resolved.mime, name);
  }
});

test("an attachment's viewer name is unchanged by the table's move", () => {
  const fact = (name, mediaType) => ({ key: "k", kind: "image", name, mediaType, byteLen: 1, width: null, height: null,
    missing: false, caption: "", ref: null });
  assert.equal(attachmentViewerName(fact("shot.png", "image/png")), "shot.png");
  assert.equal(attachmentViewerName(fact("diagram.svg", "image/svg+xml")), "diagram.svg");
  assert.equal(attachmentViewerName(fact("Screenshot", "image/png")), "Screenshot.png");
  assert.equal(attachmentViewerName(fact(null, "image/webp")), "Image.webp");
});

/* ── links ───────────────────────────────────────────────────────────── */

const LINKED = [
  "See [the docs](https://example.com/docs) and [a path](./notes.md).",
  "",
  "- [one](https://one.example)",
  "",
  "> [two](https://two.example)",
  "",
  "**[three](https://three.example)**",
  "",
  "| head |",
  "| --- |",
  "| [four](https://four.example) |",
].join("\n");
const anchors = (markup) => [...markup.matchAll(/<a\b[^>]*>/g)].map((match) => match[0]);
const deadLinks = (markup) => [...markup.matchAll(/<span class="ah-md__deadlink"([^>]*)>(.*?)<\/span>/g)]
  .map(([, attrs, words]) => ({ attrs, words }));

test("prose draws links the shell can open by default, as before", () => {
  const markup = renderToStaticMarkup(createElement(Prose, { text: LINKED, onReceipt() {} }));
  assert.deepEqual(anchors(markup), [
    '<a href="https://example.com/docs" target="_blank" rel="noreferrer">',
    '<a href="https://one.example" target="_blank" rel="noreferrer">',
    '<a href="https://two.example" target="_blank" rel="noreferrer">',
    '<a href="https://three.example" target="_blank" rel="noreferrer">',
    '<a href="https://four.example" target="_blank" rel="noreferrer">',
  ]);
  // A link the shell cannot open stays its words, with its address on hover.
  assert.deepEqual(deadLinks(markup), [{ attrs: ' title="./notes.md"', words: "a path" }]);
  assert.equal(renderToStaticMarkup(createElement(Prose, { text: LINKED, onReceipt() {}, links: "open" })), markup);
});

test("inert, every link is its words alone: no anchor, no address", () => {
  const markup = renderToStaticMarkup(createElement(Prose, { text: LINKED, onReceipt() {}, links: "inert" }));
  assert.deepEqual(anchors(markup), []);
  assert.deepEqual(deadLinks(markup), ["the docs", "a path", "one", "two", "three", "four"]
    .map((words) => ({ attrs: "", words })));
  assert.doesNotMatch(markup, /title=|href=/);
  // The words around the links, and the blocks, are drawn as before.
  assert.match(markup, /<ul[^>]*><li>/);
  assert.match(markup, /<blockquote>/);
  assert.match(markup, /<strong><span class="ah-md__deadlink">three<\/span><\/strong>/);
  assert.match(markup, /<table>/);
});

test("the shared markdown renderer takes the same choice, open by default", () => {
  const blocks = parseMarkdown("[here](https://example.com)");
  assert.match(renderToStaticMarkup(createElement(MarkdownBlocks, { blocks })), /<a href="https:\/\/example\.com"/);
  assert.equal(renderToStaticMarkup(createElement(MarkdownBlocks, { blocks, links: "inert" })),
    '<p><span class="ah-md__deadlink">here</span></p>');
});

/* ── the parts' own context ──────────────────────────────────────────── */

const BASE = "http://127.0.0.1:4640";
const hex = (digit) => digit.repeat(64);
const PNG = { url: `/api/assets/${hex("1")}.png`, digest: hex("1"), media_type: "image/png", byte_len: 4096 };
const MP4 = { url: `/api/assets/${hex("a")}.mp4`, digest: hex("a"), media_type: "video/mp4", byte_len: 3_562_144 };
function fact(key, kind, asset, name) {
  return {
    key, kind, name, mediaType: asset.media_type, byteLen: asset.byte_len, width: 1440, height: 900, missing: false,
    caption: "", ref: { id: key, kind, label: null, name, media_type: asset.media_type, byte_len: asset.byte_len,
      dimensions: { width: 1440, height: 900 }, message_ranges: [], source: { type: "asset", asset } },
  };
}

/** A view's own ports: addresses it records being asked, and a session port
 * whose client makes only the parts' two reads. */
function partsAlone() {
  const asked = [];
  const opened = [];
  const client = {
    readAsset: async () => new Uint8Array(0),
    readTextAsset: async () => "The stored recap.",
  };
  const value = {
    assets: {
      imageAssetUrl: (asset, variant) => {
        asked.push(`image ${asset.url} ${variant}`);
        return `${BASE}${asset.url}?image=${variant}`;
      },
      attachmentAssetUrl: (asset) => {
        asked.push(`attachment ${asset.url}`);
        return `${BASE}${asset.url}`;
      },
    },
    sessions: createSessionLeases({ open: (id) => { opened.push(id); return client; }, close() {} }),
    host: null,
    storage: createRoomStorage("t.", null),
  };
  const render = (element) => renderToStaticMarkup(createElement(PartsContext.Provider, { value },
    createElement(ReadingSessionProvider, { value: "s1" }, element)));
  return { value, asked, opened, client, render };
}

test("the parts render under the parts' context alone, with no room above them", () => {
  const { render, asked } = partsAlone();
  // An image tile picks its density from the window; this process has none.
  globalThis.window ??= { devicePixelRatio: 1 };

  const prose = render(createElement(Prose, { text: "Hello **there**.\n\n```ts\nconst a = 1;\n```", onReceipt() {} }));
  assert.match(prose, /<strong>there<\/strong>/);
  assert.match(prose, /<div class="tr-code">/);

  const rail = render(createElement(Attachments, {
    facts: [fact("img", "image", PNG, "shot.png"), fact("vid", "video", MP4, "clip.mp4")],
    onOpenAttachment() {},
  }));
  assert.match(rail, /<figure data-attachment-id="img"[^>]*><button type="button" class="tr-att__tile"/);
  assert.match(rail, /<figure class="tr-att__video" data-attachment-id="vid" data-video="idle"/);
  assert.doesNotMatch(rail, /<video|tr-att__tile--missing/);
  // The addresses came from the parts' own assets: each member's identity, the
  // picture's tile, and nothing for the video before play.
  assert.deepEqual([...new Set(asked)].sort(),
    [`attachment ${PNG.url}`, `attachment ${MP4.url}`, `image ${PNG.url} tile`].sort());

  const tile = render(createElement(VideoTile, { fact: fact("vid", "video", MP4, "clip.mp4"), index: 0 }));
  assert.match(tile, /data-video="idle"/);
  assert.match(tile, /aria-label="Play video — clip\.mp4 · /);

  const recap = { type: "inline", text: "# Recap\n\nKept." };
  const marker = render(createElement(Compaction, { text: recap, domId: "c1", timelineId: "t1", hit: false,
    forceOpen: true, onReceipt() {} }));
  assert.match(marker, /<details class="tr-compaction" id="c1" data-timeline-id="t1" open="">/);
  assert.match(marker, /Context compacted/);
  assert.match(marker, /<h1>Recap<\/h1>/);
  assert.match(marker, /copy summary/);

  const stored = { type: "member", preview: "Only a preview", asset: { digest: hex("c"), url: `/api/assets/${hex("c")}.txt` } };
  const body = render(createElement(SummaryBody, { canonical: stored, messageKey: "m", matched: false, onReceipt() {} }));
  assert.match(body, /Loading full summary…/);
  assert.doesNotMatch(body, /Only a preview/, "a stored recap's preview is never shown as the recap");
});

test("a part that reads a session or an address says so when no context is above it", () => {
  globalThis.window ??= { devicePixelRatio: 1 };
  assert.throws(() => renderToStaticMarkup(createElement(Attachments, { facts: [fact("img", "image", PNG, "shot.png")],
    onOpenAttachment() {} })), /read their ports from <PartsContext>/);
  // Prose reads neither, and copies through the page's clipboard there.
  assert.match(renderToStaticMarkup(createElement(Prose, { text: "plain", onReceipt() {} })), /<p>plain<\/p>/);
});

test("the room provides the parts' context from its own values", () => {
  const seen = [];
  function Probe() {
    seen.push({ room: useRoom(), parts: useParts(), copy: useCopyText() });
    return null;
  }
  renderToStaticMarkup(createElement(RoomProvider, { ports: createDemoPorts(), options: { storage: null } },
    createElement(Probe)));
  assert.equal(seen.length, 1);
  const [{ room, parts, copy }] = seen;
  assert.equal(parts.assets, room.assets);
  assert.equal(parts.sessions, room.sessions);
  assert.equal(parts.host, room.host);
  assert.equal(parts.storage, room.storage);
  assert.equal(typeof copy, "function");
});

test("the parts lease a client of their two reads alone, one open per session", async () => {
  const opened = [];
  const closed = [];
  const leases = createSessionLeases({
    open: (id) => {
      opened.push(id);
      return Promise.resolve({ readAsset: async () => new Uint8Array([1]), readTextAsset: async () => "words" });
    },
    close: (id) => closed.push(id),
  });
  const held = leases.acquire("s1");
  assert.equal(held.client, null, "null while the port answers");
  assert.deepEqual(await leases.run("s1", (client) => client.readAsset()), new Uint8Array([1]));
  assert.equal(await leases.run("s1", (client) => client.readTextAsset()), "words");
  assert.deepEqual([opened, closed], [["s1"], []]);
  held.release();
  assert.deepEqual([opened, closed], [["s1"], ["s1"]]);
});
