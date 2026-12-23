import { strict as assert } from "node:assert";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { describe, it } from "node:test";
import { MarkdownView } from "../../room/src/components/file-viewer/views/MarkdownView.tsx";

const fromRoom = createRequire(new URL("../../room/package.json", import.meta.url));
const { createElement } = fromRoom("react");
const { renderToStaticMarkup } = fromRoom("react-dom/server");

const roomCss = readFileSync(new URL("../../room/src/styles/room.css", import.meta.url), "utf8");
// The window's drag region is the app's, not the room's: the room only marks
// its root while one of its dialogs is open (test/room-host covers the mark).
const appCss = readFileSync(new URL("../renderer/src/styles/app.css", import.meta.url), "utf8");

describe("file viewer desktop shell", () => {
  it("reclaims pointer input from the native title-bar drag region", () => {
    assert.match(appCss, /\n\.ah-searchbar\s*{[^}]*-webkit-app-region:\s*drag;/);
    assert.match(
      appCss,
      /\.ah-frame\[data-ah-overlay\] \.ah-searchbar\s*{[^}]*-webkit-app-region:\s*no-drag;/,
    );
    assert.match(
      roomCss,
      /\.ah-fileview\s*{[^}]*-webkit-app-region:\s*no-drag;/s,
    );
  });
});

describe("what a Markdown file opens with", () => {
  const drawn = (text) => renderToStaticMarkup(createElement(MarkdownView, { file: { text }, mode: "rendered" }));

  it("stands apart from the page, whichever way its lines end", () => {
    const front = "name: notes\ndescription: What's new";
    const file = `---\n${front}\n---\n\n# Notes`;
    for (const text of [file, file.replaceAll("\n", "\r\n")]) {
      const [block, page] = drawn(text).split("</pre>");
      assert.equal(block.replace(/<[^>]*>/g, "").replace("&#x27;", "'"), front);
      assert.doesNotMatch(block, /<hr|data-t="string"/);
      assert.match(page, /^<\/div><h1>Notes<\/h1>/);
    }
  });

  it("is the page's own when it names nothing, or never closes", () => {
    for (const text of ["---\n\nNotes\n---\n", "---\nname: notes\n\nNo more."]) assert.doesNotMatch(drawn(text), /<pre/);
  });
});
