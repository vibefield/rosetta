// The conversation view's bench, in a real window (conversation-bench.fixture.jsx), over the room's synthetic
// conversation: one session of 5,000 turns, as a reader's chain can be. Hidden window (shown on Linux CI's virtual
// display), 960 × 940; no input event is sent (the reader's scrolling is the scroller's own `scrollTop`). It prints
// every figure and holds the view to these budgets:
//
//   elements        the view mounts no more than 1,500 elements under `.tr-conv`, at the foot and at every step of a
//                   scroll through the whole chain (and never the 2,741 a 200-row transcript mounted)
//   one arrival     a new turn renders at most 2 turn components (the new one, and the one before it that its end
//                   changed), at 5,000 turns and at 200
//   its cost        the median of 20 arrivals' commit time at 5,000 turns is at most 1.5 times the same at 200 turns
//                   (budget 6: an arriving row costs what it costs at 200). The absolute figures are printed, not
//                   gated: they belong to the machine
//   a page above    older bodies landing above the first row in view move it by at most 1 px
//   a scroll        through every turn, the feed's held bodies never pass 400 (nor its reply text 8 MiB) and the view
//                   never has more than 3 sessions open
//   a jump          to turn 1 places its row at the top, within 30 frames
//
// The view's own feed is private to it, so the held bodies are read on a feed of the same code over the same demo,
// told what the window shows at every step (`probe`). Everything else is the view's own.
import assert from "node:assert/strict";
import { mkdtempSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { app, BrowserWindow } from "electron";

const root = fileURLToPath(new URL("..", import.meta.url));
const temporary = mkdtempSync(path.join(os.tmpdir(), "rosetta-conversation-bench-"));
// On Linux CI the window is shown on the virtual display, software-rendered, as the room host's check does: a
// hidden window there runs its animation frames about once a second, and this check steps by frames.
const headlessCi = process.platform === "linux" && Boolean(process.env.CI);
if (headlessCi) app.disableHardwareAcceleration();
app.setPath("userData", path.join(temporary, "user-data"));
app.on("window-all-closed", () => {});
const pulse = setInterval(() => {}, 50);
const deadline = setTimeout(() => { console.error("Conversation bench timed out"); app.exit(1); }, 600000);
const LONG = 5000;
const SHORT = 200;
const WARMUP = 3;
const ARRIVALS = 20;
const ELEMENTS = 1500;
const HELD_BODIES = 400;
const HELD_REPLY_BYTES = 8 * 1024 * 1024;
// The scroll through every turn fails when this many steps in a row bring it no nearer the top.
const STALL_STEPS = 60;
let win, server, failed = false;
const errors = [];
const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const check = (fn, ...args) => win.webContents.executeJavaScript(`(${fn.toString()})(...${JSON.stringify(args)})`);
async function until(fn, message, ...args) {
  for (let i = 0; i < 1600; i += 1) {
    if (await check(fn, ...args)) return;
    await pause(25);
  }
  throw new Error(message);
}
const frames = (n) => check((count) => new Promise((resolve) => {
  let left = count;
  const step = () => (--left <= 0 ? resolve(true) : requestAnimationFrame(step));
  requestAnimationFrame(step);
}), n);
// A budget that is missed is said at the end, after every figure is printed: one run shows every breach.
const breaches = [];
const budget = (ok, message) => { if (!ok) { breaches.push(message); console.log(`bench: OVER BUDGET: ${message}`); } };
const median = (values) => {
  const sorted = [...values].sort((a, b) => a - b);
  const middle = Math.floor(sorted.length / 2);
  return sorted.length % 2 === 1 ? sorted[middle] : (sorted[middle - 1] + sorted[middle]) / 2;
};

/** A fresh view over `turns` turns, ready, at its foot, its newest turns drawn. */
async function mount(turns) {
  await check((count) => { window.bench.mount({ turns: count }); return true; }, turns);
  await until(() => document.querySelector('.tr-conv[data-conv-state="ready"]') !== null, `${turns} turns: the view should be ready`);
  await until(() => {
    const scroller = document.querySelector(".tr-conv__scroll");
    const last = [...document.querySelectorAll('[data-conv-row="turn"]')].at(-1);
    return scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight <= 4 && last?.querySelector(".tr-conv__turn") !== null;
  }, `${turns} turns: it should open at its foot, the newest turn drawn`);
  await frames(15);
}

async function arrivals(turns) {
  await mount(turns);
  const opened = await check(() => ({ elements: window.bench.elements(), rows: document.querySelectorAll("[data-conv-row]").length }));
  budget(opened.elements <= ELEMENTS, `${turns} turns: ${opened.elements} elements under the view at the foot (at most ${ELEMENTS})`);
  const times = [];
  const react = [];
  const counts = [];
  for (let i = 0; i < WARMUP + ARRIVALS; i += 1) {
    const arrival = await check((n) => window.bench.arrive(`Arriving turn ${n}.`), i);
    counts.push([arrival.turns, arrival.later]);
    if (i >= WARMUP) { times.push(arrival.ms); react.push(arrival.react); }
  }
  // The budget is the arrival's own commit: the new turn, and the one before it that its end changed. A render some
  // time after it (counted apart, and shown) is not the arrival's: see the idle count below.
  const most = Math.max(...counts.map(([sync]) => sync));
  assert.ok(counts.every(([sync]) => sync > 0), `${turns} turns: an arrival renders its own turn (${JSON.stringify(counts)})`);
  budget(most <= 2, `${turns} turns: one arriving turn rendered ${most} turn components in its commit, [in its commit, after it] ${JSON.stringify(counts)}`);
  const later = counts.reduce((sum, [, after]) => sum + after, 0);
  const idle = await check(() => window.bench.idle(3000));
  const after = await check(() => window.bench.elements());
  budget(after <= ELEMENTS, `${turns} turns: ${after} elements after ${WARMUP + ARRIVALS} arrivals`);
  const result = { turns, elements: opened.elements, rows: opened.rows, most, median: median(times), react: median(react) };
  console.log(`bench: turns=${turns} elements=${opened.elements} rows=${opened.rows} · turn components per arrival at most ${most} in its commit · ` +
    `commit time median of ${ARRIVALS}=${result.median.toFixed(2)} ms (React's render ${result.react.toFixed(2)} ms)`);
  console.log(`bench: turns=${turns} · ${later} turn components rendered after an arrival's commit over ${WARMUP + ARRIVALS} arrivals; ` +
    `${idle} rendered in 3 s with no arrival at all`);
  return result;
}

async function run() {
  try {
    await app.whenReady();
    clearInterval(pulse);
    const { createServer } = await import("vite");
    server = await createServer({ configFile: path.join(root, "vite.config.ts"), root, logLevel: "error",
      server: { host: "127.0.0.1", port: 0, strictPort: false, open: false, hmr: false, watch: null } });
    await server.listen();
    win = new BrowserWindow({ width: 960, height: 940, show: headlessCi,
      webPreferences: { backgroundThrottling: false, contextIsolation: true, nodeIntegration: false } });
    win.webContents.on("console-message", (event) => { if (event.level === "error") errors.push(event.message); });
    await win.loadURL(`http://127.0.0.1:${server.httpServer.address().port}/test/conversation-bench.html`);
    await until(() => window.bench?.ready === true && typeof window.convRenders === "object", "the fixture should load");

    // 1. What an arriving turn costs at 200 turns, and at 5,000.
    const short = await arrivals(SHORT);
    const long = await arrivals(LONG);
    const ratio = long.median / short.median;
    console.log(`bench: commit time ratio ${LONG} ÷ ${SHORT} turns = ${ratio.toFixed(2)} (gate: at most 1.5)`);
    budget(ratio <= 1.5, `one arrival at ${LONG} turns costs ${ratio.toFixed(2)} times one at ${SHORT} (at most 1.5)`);

    // 2. Older bodies landing above the first row in view hold it.
    await mount(LONG);
    await check(() => { window.bench.hold(); return true; });
    await check(() => { const scroller = document.querySelector(".tr-conv__scroll"); scroller.scrollTop = scroller.scrollHeight * 0.4; return true; });
    await until(() => document.querySelectorAll(".tr-conv__placeholder").length > 3, "placeholders where no body is read yet");
    await frames(20);
    const before = await check(() => window.bench.firstRow());
    assert.ok(before !== null, "a row is in view");
    await check(() => { window.bench.release(); return true; });
    await until(() => document.querySelectorAll(".tr-conv__placeholder").length === 0, "the bodies should land");
    await frames(20);
    const landed = await check((key) => window.bench.topOf(key), before.key);
    budget(landed !== null && Math.abs(landed - before.top) <= 1, `bodies landing above move the anchor ${before.top} → ${landed}`);
    console.log(`bench: bodies read above the first visible row (${LONG} turns) moved it ${(landed - before.top).toFixed(2)} px`);

    // 3. A scroll through every turn: what is held, and what is open.
    await mount(LONG);
    await check(() => window.bench.probe());
    const scroll = await check((stallSteps) => window.bench.scrollThrough({ stallSteps }), STALL_STEPS);
    assert.equal(scroll.stalled, false, `the scroll through ${LONG} turns stalled after ${scroll.steps} steps ` +
      `(${STALL_STEPS} in a row came no nearer the top): ${JSON.stringify(scroll)}`);
    const leases = await check(() => ({ ...window.bench.leases }));
    console.log(`bench: scrolled through ${LONG} turns in ${scroll.steps} windows (${Math.round(scroll.ms / 1000)} s, ${scroll.scrollHeight} px): ` +
      `at most ${scroll.most.elements} elements, ${scroll.most.rows} rows, ${scroll.most.bodies} held bodies ` +
      `(${(scroll.most.replyBytes / 1024).toFixed(0)} KiB of reply text), ${leases.most} sessions open by the view; ` +
      `at most ${scroll.still} steps in a row no nearer the top`);
    budget(scroll.most.elements <= ELEMENTS, `${scroll.most.elements} elements at a step of the scroll (at most ${ELEMENTS})`);
    budget(scroll.most.bodies <= HELD_BODIES, `${scroll.most.bodies} held bodies (at most ${HELD_BODIES})`);
    budget(scroll.most.replyBytes <= HELD_REPLY_BYTES, `${scroll.most.replyBytes} bytes of reply text held`);
    assert.ok(scroll.most.bodies > 0, "the probe feed held bodies: it was told what the window shows");
    assert.ok(leases.most >= 1, "the view opened its session");
    budget(leases.most <= 3, `the view had ${leases.most} sessions open at once (at most 3)`);

    // 4. A jump to the chain's first turn.
    await mount(LONG);
    const jump = await check(() => window.bench.jumpToFirst());
    assert.equal(jump.placed, true, "the jump answers true");
    budget(jump.frames <= 30, `the jump took ${jump.frames} frames (at most 30)`);
    budget(jump.top !== null && Math.abs(jump.top) <= 1, `the first turn's row at the top (${jump.top})`);
    console.log(`bench: a jump to turn 1 of ${LONG} placed its row at the top in ${jump.frames} frames`);

    // Every open the last views made was closed.
    await check(() => { window.bench.mount({ turns: 3 }); return true; });
    await pause(200);
    assert.deepEqual(errors, []);
    assert.deepEqual(breaches, [], `${breaches.length} budget(s) missed`);
    console.log(`PASS: at ${LONG} turns the view mounts at most ${ELEMENTS} elements (${long.elements} at the foot), an arriving turn renders ` +
      `${long.most} turn components at most and costs ${ratio.toFixed(2)} times what it costs at ${SHORT}, a page landing above moves nothing, ` +
      `a scroll through every turn holds at most ${HELD_BODIES} bodies and 3 sessions, and a jump to turn 1 lands in ${jump.frames} frames.`);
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
