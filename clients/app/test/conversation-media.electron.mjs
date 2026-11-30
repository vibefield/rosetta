// A turn and its media in a real window (conversation-media.fixture.jsx):
//
//   1. A reply's one video, behind a host address offered before play, draws
//      its first frame (`data-video="frame"`) with a length the element read
//      from the clip, then plays in place: the same element, its controls
//      on, its time moving.
//   2. A run's line opens to its rows, read once: closed and opened again,
//      it reads nothing more.
//   3. A reply's one picture draws large from its preview rendition, and a
//      press opens the room's gallery, whose code is loaded only then.
//   4. A prompt stored as a member draws its preview, then its whole text once
//      it is read through the session; the host's prompt is given the same.
//   5. A run whose first read of its rows failed says so in the host's line,
//      whole, and reads them again when it is opened again.
//
// Hidden window; no input event is sent (a press is the element's own
// `click()`). The clip is recorded in the page from a painted canvas.
import assert from "node:assert/strict";
import { mkdtempSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { app, BrowserWindow } from "electron";

const root = fileURLToPath(new URL("..", import.meta.url));
const temporary = mkdtempSync(path.join(os.tmpdir(), "rosetta-conversation-media-"));
const headlessCi = process.platform === "linux" && Boolean(process.env.CI);
if (headlessCi) app.disableHardwareAcceleration();
app.setPath("userData", path.join(temporary, "user-data"));
app.on("window-all-closed", () => {});
const pulse = setInterval(() => {}, 50);
const deadline = setTimeout(() => { console.error("Conversation media check timed out"); app.exit(1); }, 120000);
let win, server, failed = false;
const errors = [];
const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const check = (fn, ...args) => win.webContents.executeJavaScript(`(${fn.toString()})(...${JSON.stringify(args)})`);
async function until(fn, message, ...args) {
  for (let i = 0; i < 600; i++) {
    if (await check(fn, ...args)) return;
    await pause(25);
  }
  throw new Error(message);
}
const click = (selector) => check((s) => {
  const element = document.querySelector(s);
  if (!element) throw new Error(`no ${s}`);
  element.click();
  return true;
}, selector);

async function run() {
  try {
    await app.whenReady();
    clearInterval(pulse);
    const { createServer } = await import("vite");
    server = await createServer({ configFile: path.join(root, "vite.config.ts"), root, logLevel: "error",
      server: { host: "127.0.0.1", port: 0, strictPort: false, open: false, hmr: false, watch: null } });
    await server.listen();
    win = new BrowserWindow({ width: 900, height: 900, show: false,
      webPreferences: { backgroundThrottling: false, contextIsolation: true, nodeIntegration: false } });
    win.webContents.on("console-message", (event) => { if (event.level === "error") errors.push(event.message); });
    await win.loadURL(`http://127.0.0.1:${server.httpServer.address().port}/test/conversation-media.html`);
    await until(() => window.mediaFixture?.ready === true || window.mediaFixture?.error !== null && window.mediaFixture?.error !== undefined,
      "the page should record its clip and mount");
    const recorded = await check(() => ({ error: window.mediaFixture.error, type: window.mediaFixture.type }));
    assert.equal(recorded.error, null, recorded.error);

    // 1. The first frame, then play in place.
    await until(() => document.querySelector('figure.tr-conv-video[data-video="frame"]') !== null,
      "the video should draw its first frame from the host's address");
    const frame = await check(() => {
      const video = document.querySelector("figure.tr-conv-video video");
      video.dataset.probe = "same";
      return { duration: video.duration, width: video.videoWidth, height: video.videoHeight, readyState: video.readyState,
        preload: video.preload, src: video.getAttribute("src"), controls: video.controls,
        facts: document.querySelector(".tr-conv-video__facts")?.textContent ?? null, asked: window.mediaFixture.media };
    });
    assert.ok(frame.duration > 0, `the element read a length (${frame.duration})`);
    assert.ok(frame.width > 0 && frame.height > 0, "and a size");
    assert.ok(frame.readyState >= 2, "the first frame is decoded");
    assert.equal(frame.preload, "metadata");
    assert.ok(frame.src.endsWith("#t=0.001"));
    assert.equal(frame.controls, false, "no controls before play");
    assert.equal(frame.asked, 1, "the address was asked once, at mount");
    assert.ok(frame.facts.startsWith("clip.mp4"), frame.facts);
    await click("button.tr-conv-video__play");
    await until(() => document.querySelector('figure.tr-conv-video[data-video="ready"]') !== null, "the press should play the video");
    await until(() => (document.querySelector("figure.tr-conv-video video")?.currentTime ?? 0) > 0.05, "its time should move");
    const playing = await check(() => {
      const video = document.querySelector("figure.tr-conv-video video");
      return { same: video.dataset.probe === "same", controls: video.controls, paused: video.paused,
        play: document.querySelector("button.tr-conv-video__play") !== null };
    });
    assert.deepEqual(playing, { same: true, controls: true, paused: false, play: false }, "it plays in place");
    console.log(`media: a first frame drawn and played in place (recorded ${recorded.type}, length ${Number.isFinite(frame.duration) ? `${frame.duration.toFixed(2)} s` : String(frame.duration)}, ${frame.width}×${frame.height})`);

    // 2. A run's rows, read once.
    await click("button.tr-conv__run");
    await until(() => document.querySelectorAll(".tr-conv__rows li").length === 2, "the open run should draw its two rows");
    const rows = await check(() => ({ reads: window.mediaFixture.rowReads,
      words: [...document.querySelectorAll(".tr-conv__row-words")].map((each) => each.textContent),
      expanded: document.querySelector("button.tr-conv__run").getAttribute("aria-expanded") }));
    assert.equal(rows.reads, 1);
    assert.equal(rows.expanded, "true");
    assert.ok(rows.words[0].includes("npm test") && rows.words[1].includes("npm run build"), rows.words.join(" | "));
    await click("button.tr-conv__run");
    await until(() => document.querySelector(".tr-conv__rows") === null, "a second press closes it");
    await click("button.tr-conv__run");
    await until(() => document.querySelectorAll(".tr-conv__rows li").length === 2, "opened again, it draws what it read");
    await pause(100);
    assert.equal(await check(() => window.mediaFixture.rowReads), 1, "and reads nothing more");
    console.log("media: a run's rows read once, drawn again on a second opening");

    // 3. One picture, large; a press opens the room's gallery.
    await until(() => document.querySelector('figure.tr-conv-media[data-count="1"] img')?.complete === true, "the picture should draw");
    const picture = await check(() => {
      const figure = document.querySelector('figure.tr-conv-media[data-count="1"]');
      return { width: figure.getBoundingClientRect().width, image: figure.querySelector("img").naturalWidth,
        variants: [...window.mediaFixture.images] };
    });
    assert.ok(picture.image > 0);
    assert.ok(picture.width > 300 && picture.width <= 420, `as wide as the reply up to the measure (${picture.width})`);
    assert.ok(picture.variants.includes("preview"));
    assert.equal(await check(() => document.querySelector(".ah-layer.ah-fileview") === null), true);
    await click("button.tr-conv-media__open");
    // One picture in its row: the gallery is the file viewer's dialog on it
    // (the thumbnail rail is drawn for two or more), styled by the room's sheet
    // the gallery brought with it.
    await until(() => document.querySelector(".ah-layer.ah-fileview") !== null, "the press should open the room's gallery");
    const dialog = await check(() => {
      const element = document.querySelector(".ah-layer.ah-fileview");
      const box = element.getBoundingClientRect();
      return { position: getComputedStyle(element).position, width: box.width, height: box.height };
    });
    assert.ok(dialog.width > 100 && dialog.height > 100 && dialog.position !== "static", JSON.stringify(dialog));
    console.log("media: one picture drawn large from its preview, and the gallery opened on its press");

    // 4. A prompt stored as a member: its preview until the read answers, then its whole text.
    const before = await check(() => ({ bubble: document.querySelector('[data-turn-key="m-r7"] .tr-conv__bubble')?.textContent ?? null,
      reads: window.mediaFixture.textReads, told: window.mediaFixture.prompts.at(-1) ?? null, preview: window.mediaFixture.preview }));
    assert.equal(before.bubble, before.preview, "the preview stands before the read");
    assert.equal(before.told, before.preview, "and the host is given it");
    assert.equal(before.reads, 1, "the whole text is asked once");
    await check(() => { window.mediaFixture.releaseText(); return true; });
    await until(() => document.querySelector('[data-turn-key="m-r7"] .tr-conv__bubble')?.textContent === window.mediaFixture.whole,
      "the read text should replace the preview in the bubble");
    assert.equal(await check(() => window.mediaFixture.prompts.at(-1) === window.mediaFixture.whole), true, "the host is given the whole text");
    assert.equal(await check(() => window.mediaFixture.textReads), 1);
    console.log("media: a prompt stored as a member drew its preview, then its whole text once read");

    // 5. A run's first read fails: the host's line, whole; opened again, it reads again.
    const retry = '[data-turn-key="m-r9"] button.tr-conv__run';
    await click(retry);
    await until(() => document.querySelector('[data-turn-key="m-r9"] .tr-conv__rows-status')?.textContent === window.mediaFixture.retryFailed,
      "the failed read should say the host's line, whole");
    const failedRead = await check(() => ({ reads: window.mediaFixture.retryReads, reasons: [...new Set(window.mediaFixture.retryReasons)] }));
    assert.deepEqual(failedRead, { reads: 1, reasons: ["The daemon is gone"] }, "the line was handed the read's own reason");
    await click(retry);
    await until(() => document.querySelector('[data-turn-key="m-r9"] .tr-conv__rows') === null, "a second press closes it");
    await click(retry);
    await until(() => document.querySelectorAll('[data-turn-key="m-r9"] .tr-conv__rows li').length === 1,
      "opened again, it should read its rows again and draw them");
    const readAgain = await check(() => ({ reads: window.mediaFixture.retryReads,
      status: document.querySelector('[data-turn-key="m-r9"] .tr-conv__rows-status')?.textContent ?? null,
      words: document.querySelector('[data-turn-key="m-r9"] .tr-conv__row-words')?.textContent ?? "" }));
    assert.equal(readAgain.reads, 2);
    assert.equal(readAgain.status, null, "no line of the failure is left");
    assert.ok(readAgain.words.includes("npm run lint"), readAgain.words);
    console.log("media: a run whose first read failed said the host's line, and read again when opened again");

    assert.deepEqual(errors, []);
    console.log("PASS: a video's first frame and play in place, a run's rows read once, a picture large and its gallery, a stored prompt whole, a failed run read again.");
  } catch (error) {
    failed = true;
    console.error(error);
    if (errors.length > 0) console.error(errors.join("\n"));
    console.error(`Artifacts: ${temporary}`);
  } finally {
    clearInterval(pulse);
    clearTimeout(deadline);
    win?.destroy();
    await Promise.race([server?.close(), pause(1000)]);
    app.exit(failed ? 1 : 0);
  }
}
void run();
