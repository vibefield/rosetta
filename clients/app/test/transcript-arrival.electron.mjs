// What one arriving row costs History's column, in a real window: the reading
// blocks it renders (React's commit hook, in transcript-arrival.html) and the
// time of its commit, at 200 rows and at 5,188. Hidden window; no input is sent.
//
// Gates: with every run closed, no element inside a closed run's list; each
// arrival renders at most 3 reading blocks; the median commit time of 20
// arrivals at 5,188 rows is at most twice the same at 200 rows. The absolute
// medians are printed, not gated: they belong to the machine. The 20 are taken
// in four rounds that alternate the two lengths, each on a fresh column: a
// machine whose speed moves during the run (a laptop that moves a low-priority
// process between its fast and its slow cores) then moves both medians alike,
// and the ratio stays the reader's.
import assert from "node:assert/strict";
import { mkdtempSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { app, BrowserWindow } from "electron";

const root = fileURLToPath(new URL("..", import.meta.url));
const temporary = mkdtempSync(path.join(os.tmpdir(), "rosetta-arrival-"));
app.setPath("userData", path.join(temporary, "profile"));
app.on("window-all-closed", () => {});
const pulse = setInterval(() => {}, 50);
const deadline = setTimeout(() => { console.error("Arrival check timed out"); process.exit(1); }, 240000);
const WARMUP = 3;
const ARRIVALS = 20;
const ROUNDS = 4;
const SIZES = [200, 5188];
let win, server, failed = false;
const errors = [];
const pause = ms => new Promise(resolve => setTimeout(resolve, ms));
const check = (fn, ...args) => win.webContents.executeJavaScript(`(${fn.toString()})(...${JSON.stringify(args)})`);
async function until(fn, message, ...args) {
  for (let i = 0; i < 1200; i++) { if (await check(fn, ...args)) return; await pause(25); }
  throw new Error(message);
}
const median = values => {
  const sorted = [...values].sort((a, b) => a - b);
  const middle = Math.floor(sorted.length / 2);
  return sorted.length % 2 === 1 ? sorted[middle] : (sorted[middle - 1] + sorted[middle]) / 2;
};
// Runs in the page: the document's runs, and what their closed lists hold.
const runs = () => {
  const lists = [...document.querySelectorAll(".tr-activity__list")];
  return {
    heads: document.querySelectorAll(".tr-activity__head").length,
    closed: lists.filter(list => list.hidden).length,
    inside: lists.filter(list => list.hidden).reduce((sum, list) => sum + list.querySelectorAll("*").length, 0),
    elements: document.querySelector(".tr-scroll")?.querySelectorAll("*").length ?? null,
  };
};

/** One round at one length: a fresh column, its shape held, then its arrivals timed. */
async function round(count, result) {
  await check(n => window.arrivalFixture.load(n), count);
  const turns = Math.ceil(count / 8);
  await until(n => document.querySelectorAll(".tr-activity__head").length >= n, `${count} rows should draw their runs`, turns);
  const shape = await check(runs);
  assert.equal(shape.closed, shape.heads, `${count} rows: every run opens closed`);
  assert.equal(shape.inside, 0, `${count} rows: no element inside a closed run's list`);
  result.runs = shape.heads;
  result.elements = shape.elements;
  for (let i = 0; i < WARMUP + ARRIVALS / ROUNDS; i++) {
    const arrival = await check(() => window.arrivalFixture.arrive());
    assert.ok(arrival.blocks <= 3, `${count} rows: one arriving row rendered ${arrival.blocks} reading blocks`);
    assert.ok(arrival.blocks > 0, `${count} rows: an arrival renders its own block`);
    result.most = Math.max(result.most, arrival.blocks);
    if (i >= WARMUP) result.times.push(arrival.ms);
  }
}

async function measure() {
  const results = SIZES.map(count => ({ count, runs: 0, elements: 0, most: 0, times: [] }));
  for (let at = 0; at < ROUNDS; at++) for (const result of results) await round(result.count, result);
  for (const result of results) {
    result.median = median(result.times);
    console.log(`arrival: rows=${result.count} runs=${result.runs} elements under the scroller=${result.elements} ` +
      `· reading blocks per arrival at most ${result.most} · commit time median of ${result.times.length}=${result.median.toFixed(2)} ms`);
  }
  return results;
}

async function run() {
  try {
    await app.whenReady(); clearInterval(pulse);
    const { createServer } = await import("vite");
    server = await createServer({ configFile: path.join(root, "vite.config.ts"), root, logLevel: "error",
      server: { host: "127.0.0.1", port: 0, strictPort: false, open: false, hmr: false, watch: null } });
    await server.listen();
    win = new BrowserWindow({ width: 960, height: 940, show: false,
      webPreferences: { backgroundThrottling: false, contextIsolation: true, nodeIntegration: false } });
    win.webContents.on("console-message", event => { if (event.level === "error") errors.push(event.message); });
    await win.loadURL(`http://127.0.0.1:${server.httpServer.address().port}/test/transcript-arrival.html`);
    await until(() => typeof window.arrivalFixture === "object" && typeof window.readingRenders === "object",
      "the fixture should mount");
    const results = await measure();
    const ratio = results[1].median / results[0].median;
    console.log(`arrival: commit time ratio ${SIZES[1]} ÷ ${SIZES[0]} rows = ${ratio.toFixed(2)} (gate: at most 2)`);
    assert.ok(ratio <= 2, `one arrival at ${SIZES[1]} rows costs ${ratio.toFixed(2)} times one at ${SIZES[0]}`);
    assert.deepEqual(errors, []);
    console.log("PASS: closed runs mount nothing, an arrival renders at most 3 reading blocks, and its commit time is flat in the length.");
  } catch (error) {
    failed = true; console.error(error);
    if (errors.length > 0) console.error(errors.join("\n"));
    console.error(`Artifacts: ${temporary}`);
  } finally {
    clearInterval(pulse); clearTimeout(deadline); win?.destroy();
    await Promise.race([server?.close(), pause(1000)]);
    app.exit(failed ? 1 : 0);
  }
}
void run();
