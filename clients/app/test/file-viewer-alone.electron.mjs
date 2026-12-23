// The file viewer with no room around it, mounted from the package's root as a
// host mounts it: what it draws, what Escape gives back, whose clipboard its
// copy writes, and what it says of a file whose size nobody knew. A hidden
// window and a disposable profile; nothing is typed or clicked through the OS.
import assert from "node:assert/strict";
import { mkdtempSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { app, BrowserWindow } from "electron";

const root = fileURLToPath(new URL("..", import.meta.url));
app.setPath("userData", path.join(mkdtempSync(path.join(os.tmpdir(), "rosetta-viewer-alone-")), "profile"));
app.on("window-all-closed", () => {});
const pulse = setInterval(() => {}, 50);
const deadline = setTimeout(() => { console.error("File viewer check timed out"); app.exit(1); }, 60_000);
let win, server;
let failed = false;
const errors = [];
const pause = ms => new Promise(resolve => setTimeout(resolve, ms));
const check = (fn, ...args) => win.webContents.executeJavaScript(`(${fn.toString()})(...${JSON.stringify(args)})`);
async function until(fn, message, ...args) {
  for (let i = 0; i < 160; i++) { if (await check(fn, ...args)) return; await pause(25); }
  throw new Error(message);
}
const open = name => check(value => { const row = document.querySelector(`[data-file="${value}"]`); row.focus(); row.click(); }, name);
const copyPath = () => check(() => document.querySelector('[aria-label="Copy path"]').click());
/** Escape, as the element with the focus hears it. */
async function escape() {
  await check(() => { document.activeElement.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true })); });
  await until(() => document.querySelector('[role="dialog"]') === null, "Escape did not close the viewer");
}
/** What the viewer says in place of a file, once it is done reading. */
async function says(name) {
  await open(name);
  await until(() => document.querySelector(".ah-fileview__state:not([data-waiting])") !== null, `${name} drew no words`);
  const words = await check(() => [...document.querySelectorAll(".ah-fileview__state > *")].map(el => el.textContent));
  await escape();
  return words;
}

async function run() {
  try {
    await app.whenReady();
    clearInterval(pulse);
    const { createServer } = await import("vite");
    server = await createServer({ configFile: path.join(root, "vite.config.ts"), root, logLevel: "error",
      server: { host: "127.0.0.1", port: 0, strictPort: false, open: false, hmr: false, watch: null } });
    await server.listen();
    win = new BrowserWindow({ width: 1000, height: 720, show: false,
      webPreferences: { contextIsolation: true, nodeIntegration: false, backgroundThrottling: false } });
    win.webContents.on("console-message", event => { if (event.level === "error") errors.push(event.message); });
    await win.loadURL(`http://127.0.0.1:${server.httpServer.address().port}/test/file-viewer-alone.html`);
    await until(() => window.host !== undefined, "The host did not mount the viewer");

    await open("SKILL.md");
    await until(() => document.querySelector(".ah-fileview h1")?.textContent === "Notes", "The file was not drawn");
    assert.deepEqual(await check(() => {
      const dialog = document.querySelector('[role="dialog"]');
      return { room: document.querySelector(".ah-frame"), in: dialog.parentElement.id, focused: dialog === document.activeElement,
        position: getComputedStyle(dialog).position, folder: dialog.querySelector(".ah-fileview__path").textContent };
    }), { room: null, in: "layer", focused: true, position: "fixed", folder: "~/.claude/skills/notes" });
    // What a skill opens with stands as it is written, wrapped, and is no heading. Its lists have their marks.
    assert.deepEqual(await check(() => {
      const [page, front] = [".ah-markdown", ".ah-markdown pre"].map(at => document.querySelector(at));
      return { front: front?.textContent.split("\n").map(line => line.split(":")[0]), wraps: front?.scrollWidth <= front?.clientWidth,
        headings: [...page.querySelectorAll("h1, h2")].map(el => el.textContent), rules: page.querySelectorAll("hr").length,
        marks: [...page.querySelectorAll("ul, ol")].map(el => getComputedStyle(el).listStyleType) };
    }), { front: ["name", "description"], wraps: true, headings: ["Notes"], rules: 0, marks: ["disc", "circle", "decimal"] });
    await copyPath();
    await escape();
    await until(() => document.activeElement.dataset.file === "SKILL.md", "The focus did not go back to the row that opened the viewer");

    // A host gives its own layer, and its own door where its page may not write the clipboard. One that gives neither
    // has the page's.
    await check(() => window.host.givesNothing());
    await open("empty.md");
    assert.equal(await check(() => document.querySelector('[role="dialog"]').parentElement === document.body), true);
    await copyPath();
    await escape();
    const notes = "/Users/demo/.claude/skills/notes";
    assert.deepEqual(await check(() => window.host.copies), { host: [`${notes}/SKILL.md`], page: [`${notes}/empty.md`] });

    // Nobody named a size, and the words are still the file's own.
    assert.deepEqual(await says("empty.md"), ["This file is empty", "Zero bytes on disk. There is nothing to show, and nothing is wrong."]);
    assert.match((await says("long.md")).join(" "), /This file exceeds a 2\.00 MB limit for a Markdown file\./);
    assert.deepEqual(await says("gone.md"), ["Could not read this file", "This file isn't there any more."]);
    await open("slow.md");
    assert.equal(await check(() => document.querySelector(".ah-fileview__state[data-waiting]").textContent), "Reading");
    assert.deepEqual(errors, [], "Renderer errors");
    console.log(JSON.stringify({ result: "PASS" }));
  } catch (error) { failed = true; console.error(error); if (errors.length) console.error(errors); }
  finally { clearInterval(pulse); clearTimeout(deadline); win?.destroy(); await server?.close(); app.exit(failed ? 1 : 0); }
}
void run();
