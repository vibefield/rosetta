// The conversation view, windowed, in a real window (conversation-window.fixture.jsx), over the room's synthetic
// conversation:
//
//   1. It opens at the end, mounts a bounded number of rows, and tells the host the newest turn. Its replies' lists
//      have their marks.
//   2. At the foot, a new turn keeps the foot in view. Away from it, a new turn moves nothing and the host hears it
//      is away with one unseen; back at the foot, it hears it is not.
//   2a. A scroll up in the moment the list settles, before the scroll's own event, is still the reader's: the view does
//      not go back to the foot, the host hears it is away, and a new turn moves nothing.
//   2b. At the foot of a chain of three sessions, only the newest is opened and read, whatever rows are in view: its
//      last turns above a short tail, or only a tail taller than the view (a reply still being written). Earlier
//      sessions are read as the reader reaches them.
//   3. Bodies read in place of placeholders above the first visible row, and an older session's rows prepended
//      above it, each move that row by at most 1 px. The older session is read only once the reader reaches the
//      top, and its own turns are what land above that row.
//   4. A jump to the chain's first turn, and one by an ordinal, place the turn's row at the top. A jump whose row is
//      mounted but cannot be placed (the scroller held where it stands) answers false.
//   5. A narrower column measures every row again: no row overlaps the next.
//   6. Every state draws its slot: reading, unavailable (unsupported, refused with the port's words), catching up
//      (the chain's last session is not held), empty. Every open the view made is closed when it unmounts.
//
// Hidden window (shown on Linux CI's virtual display); no input event is sent: the reader's scrolling is the
// scroller's own `scrollTop`.
import assert from "node:assert/strict";
import { mkdtempSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { app, BrowserWindow } from "electron";

const root = fileURLToPath(new URL("..", import.meta.url));
const temporary = mkdtempSync(path.join(os.tmpdir(), "rosetta-conversation-window-"));
// On Linux CI the window is shown on the virtual display, software-rendered, as the room host's check does: a
// hidden window there runs its animation frames about once a second, and this check steps by frames.
const headlessCi = process.platform === "linux" && Boolean(process.env.CI);
if (headlessCi) app.disableHardwareAcceleration();
app.setPath("userData", path.join(temporary, "user-data"));
app.on("window-all-closed", () => {});
const pulse = setInterval(() => {}, 50);
const deadline = setTimeout(() => { console.error("Conversation window check timed out"); app.exit(1); }, 180000);
let win, server, failed = false;
const errors = [];
const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const check = (fn, ...args) => win.webContents.executeJavaScript(`(${fn.toString()})(...${JSON.stringify(args)})`);
async function until(fn, message, ...args) {
  for (let i = 0; i < 800; i++) {
    if (await check(fn, ...args)) return;
    await pause(25);
  }
  const seen = await check(view).catch((error) => String(error));
  throw new Error(`${message}\n  the view: ${JSON.stringify(seen)}`);
}
const frames = (n) => check((count) => new Promise((resolve) => {
  let left = count;
  const step = () => (--left <= 0 ? resolve(true) : requestAnimationFrame(step));
  requestAnimationFrame(step);
}), n);

// In the page: the scroller, how far it is from its foot, and the first row in view with its top.
const view = () => {
  const scroller = document.querySelector(".tr-conv__scroll");
  const top = scroller.getBoundingClientRect().top;
  const rows = [...document.querySelectorAll("[data-conv-row]")]
    .map((element) => ({ key: element.dataset.key, kind: element.dataset.convRow, top: element.getBoundingClientRect().top - top,
      height: element.getBoundingClientRect().height, placeholder: element.querySelector(".tr-conv__placeholder") !== null }))
    .sort((a, b) => a.top - b.top);
  const first = rows.find((row) => row.top + row.height > 0) ?? null;
  const shape = rows.map((row) => `${row.key.slice(-6)}@${Math.round(row.top)}+${Math.round(row.height)}${row.placeholder ? "p" : ""}`).join(" ");
  return {
    state: document.querySelector(".tr-conv")?.dataset.convState ?? null,
    fromFoot: scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight,
    scrollTop: scroller.scrollTop,
    scrollHeight: scroller.scrollHeight,
    elements: document.querySelector(".tr-conv").querySelectorAll("*").length,
    rows: rows.length,
    first,
    keys: rows.map((row) => row.key),
    shape,
  };
};
const topOf = (key) => {
  const scroller = document.querySelector(".tr-conv__scroll");
  const element = [...document.querySelectorAll("[data-conv-row]")].find((each) => each.dataset.key === key);
  return element === undefined ? null : element.getBoundingClientRect().top - scroller.getBoundingClientRect().top;
};
const scrollBy = (px) => {
  const scroller = document.querySelector(".tr-conv__scroll");
  scroller.scrollTop = Math.max(0, scroller.scrollTop + px);
  return scroller.scrollTop;
};
// Every scroll event from here on, for the message of a check that fails.
const noteScrolls = () => {
  const scroller = document.querySelector(".tr-conv__scroll");
  const from = performance.now();
  window.convScrolls = [];
  scroller.addEventListener("scroll", () => window.convScrolls.push(
    `${Math.round(performance.now() - from)} ms ${Math.round(scroller.scrollTop)} of ${scroller.scrollHeight}`));
  return true;
};

async function run() {
  try {
    await app.whenReady();
    clearInterval(pulse);
    const { createServer } = await import("vite");
    server = await createServer({ configFile: path.join(root, "vite.config.ts"), root, logLevel: "error",
      server: { host: "127.0.0.1", port: 0, strictPort: false, open: false, hmr: false, watch: null } });
    await server.listen();
    win = new BrowserWindow({ width: 900, height: 900, show: headlessCi,
      webPreferences: { backgroundThrottling: false, contextIsolation: true, nodeIntegration: false } });
    win.webContents.on("console-message", (event) => { if (event.level === "error") errors.push(event.message); });
    await win.loadURL(`http://127.0.0.1:${server.httpServer.address().port}/test/conversation-window.html`);
    await until(() => window.convFixture?.ready === true, "the fixture should load");

    // 1. Open at the end.
    await check(() => { window.convFixture.mount({ turns: 300 }); return true; });
    await until(() => document.querySelector('.tr-conv[data-conv-state="ready"]') !== null, "the view should be ready");
    await until(() => {
      const scroller = document.querySelector(".tr-conv__scroll");
      const last = [...document.querySelectorAll('[data-conv-row="turn"]')].at(-1);
      return scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight <= 4 && last?.querySelector(".tr-conv__turn") !== null;
    }, "it should open at its foot, the newest turn drawn");
    await frames(10);
    const opened = await check(view);
    assert.ok(opened.fromFoot <= 4, `at the foot (${opened.fromFoot})`);
    assert.ok(opened.rows < 80, `windowed: ${opened.rows} rows mounted of 300 turns`);
    assert.ok(opened.elements < 2741, `${opened.elements} elements under the view`);
    const newest = await check(() => window.convFixture.log.latest.at(-1));
    assert.ok(typeof newest === "string" && opened.keys.at(-1) === `t:c1:${newest}`, `the host heard the newest turn (${newest})`);
    const marks = await check(() => [...document.querySelectorAll(".tr-prose :is(ul, ol)")].map((el) => getComputedStyle(el).listStyleType));
    assert.deepEqual([...new Set(marks)].sort(), ["decimal", "disc"], "a reply's lists have their marks on a page that resets them");
    console.log(`window: opened at the end, ${opened.rows} rows and ${opened.elements} elements mounted for 300 turns`);

    // 2. Follow at the foot; hold away.
    await check(() => { window.convFixture.demo.append("One more question."); return true; });
    await until(() => window.convFixture.log.latest.length > 0 &&
      [...document.querySelectorAll('[data-conv-row="turn"]')].length > 0 &&
      document.querySelector(".tr-conv__scroll").scrollHeight - document.querySelector(".tr-conv__scroll").scrollTop -
        document.querySelector(".tr-conv__scroll").clientHeight <= 4 &&
      [...document.querySelectorAll("[data-conv-row]")].some((row) => row.textContent.includes("One more question.")),
    "a new turn at the foot keeps the foot in view");
    // The new turn's row is measured in the frames after it is drawn: wait until it has settled, as step 1 does. A
    // scroll in the moment it settles is step 2a's.
    await frames(10);
    await check(noteScrolls);
    await check(scrollBy, -900);
    await frames(12);
    const away = await check(view);
    assert.ok(away.fromFoot > 600, `away from the foot (${away.fromFoot}); its scroll events: ${await check(() => window.convScrolls.join(", "))}`);
    await check(() => { window.convFixture.demo.append("And another."); return true; });
    await frames(12);
    const after = await check(topOf, away.first.key);
    assert.ok(Math.abs(after - away.first.top) <= 1, `away, nothing moves (${away.first.top} → ${after})`);
    await until(() => window.convFixture.log.away.some(([out, unseen]) => out === true && unseen === 1), "the host hears it is away with one unseen");
    await check(() => { window.convFixture.handle.current.scrollToLatest(); return true; });
    await until(() => window.convFixture.log.away.at(-1)?.[0] === false, "back at the foot, the host hears it");
    console.log("window: follows at the foot, holds away, and the host heard both");

    // 2a. The reader scrolls up in the moment the list settles. The virtualizer reads the scroll by a timer then (150 ms
    // after it last moved), draws the rows above and corrects the scroll for their heights, all before the event of the
    // reader's scroll. The timer is held here and let go right after the scroll, so that moment is met every time.
    await check(() => {
      const real = window.setTimeout;
      window.convTimers = { real, settle: null };
      window.setTimeout = (fn, ms, ...rest) => {
        if (ms !== 150) return real(fn, ms, ...rest);
        window.convTimers.settle = fn;
        return real(() => {}, 0);
      };
      window.convFixture.mount({ turns: 300 });
      return true;
    });
    await until(() => {
      const scroller = document.querySelector(".tr-conv__scroll");
      const last = [...document.querySelectorAll('[data-conv-row="turn"]')].at(-1);
      return document.querySelector('.tr-conv[data-conv-state="ready"]') !== null && last?.querySelector(".tr-conv__turn") != null &&
        scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight <= 4;
    }, "a fresh view at its foot");
    await frames(10);
    assert.ok(await check(() => {
      const { real, settle } = window.convTimers;
      window.setTimeout = real;
      if (settle === null) return false;
      document.querySelector(".tr-conv__scroll").scrollTop -= 900;
      settle();
      return true;
    }), "the list's settling timer was armed");
    await frames(12);
    const settling = await check(view);
    assert.ok(settling.fromFoot > 600, `a scroll up as the list settles is the reader's (${settling.fromFoot} from the foot)`);
    await until(() => window.convFixture.log.away.at(-1)?.join() === "true,0", "the host hears it is away");
    await check(() => { window.convFixture.demo.append("A third."); return true; });
    await frames(12);
    const kept = await check(topOf, settling.first.key);
    assert.ok(Math.abs(kept - settling.first.top) <= 1, `the place holds (${settling.first.top} → ${kept})`);
    await until(() => window.convFixture.log.away.at(-1)?.join() === "true,1", "the host hears of one unseen");
    console.log(`window: a scroll up as the list settles is the reader's (${Math.round(settling.fromFoot)} px from the foot)`);

    // 2b. At the foot of a chain, nothing earlier is opened or read. Both cases are read first, then held to it.
    const atFoot = async (config) => {
      await check((each) => { window.convFixture.mount(each); return true; }, config);
      await until(() => document.querySelector('.tr-conv[data-conv-state="ready"]') !== null, "ready");
      await until(() => {
        const scroller = document.querySelector(".tr-conv__scroll");
        return scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight <= 4;
      }, "at its foot");
      await frames(60);
      await pause(300);
      await frames(20);
      return check(() => {
        const scroller = document.querySelector(".tr-conv__scroll");
        const top = scroller.getBoundingClientRect().top;
        const bottom = top + scroller.clientHeight;
        const shown = [...document.querySelectorAll("[data-conv-row]")]
          .filter((row) => row.getBoundingClientRect().bottom > top + 0.5 && row.getBoundingClientRect().top < bottom - 0.5)
          .map((row) => row.dataset.convRow);
        const { opened, outlined } = window.convFixture.log;
        return { shown, opened: [...opened], outlined: [...outlined],
          fromFoot: Math.round(scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight) };
      });
    };
    const lastTurns = await atFoot({ turns: 300, sessions: 3, tail: 40 });
    const tallTail = await atFoot({ turns: 300, sessions: 3, tail: 1400 });
    console.log(`window: at the foot of three sessions ${JSON.stringify(lastTurns)}; behind a tall tail ${JSON.stringify(tallTail)}`);
    assert.ok(lastTurns.shown.includes("turn") && lastTurns.shown.at(-1) === "tail", `the newest turns are in view (${lastTurns.shown.join(",")})`);
    assert.deepEqual(tallTail.shown, ["tail"], "only the tail is in view");
    for (const [what, seen] of [["with its last turns in view", lastTurns], ["with only a tall tail in view", tallTail]]) {
      // A view opened at its foot reads only the newest session: its snapshot and the pages around its last turns.
      assert.deepEqual(seen.opened, ["c3"], `${what}, only the newest session is opened`);
      assert.deepEqual(seen.outlined, [], `${what}, no outline is read: the newest's came with its snapshot`);
    }
    console.log("window: at the foot of three sessions only the newest is opened and read, above a short tail and behind a tall one");

    // 3a. Bodies landing above the first visible row hold it.
    await check(() => { window.convFixture.mount({ turns: 400, gated: true }); window.convFixture.release(); return true; });
    await until(() => document.querySelector('.tr-conv[data-conv-state="ready"]') !== null, "ready");
    await frames(10);
    await check(() => { window.convFixture.hold(); return true; });
    await check(() => { document.querySelector(".tr-conv__scroll").scrollTop = document.querySelector(".tr-conv__scroll").scrollHeight * 0.4; return true; });
    await until(() => document.querySelectorAll(".tr-conv__placeholder").length > 3, "placeholders where no body is read yet");
    await frames(20);
    const before = await check(view);
    assert.ok(before.first !== null);
    await check(() => { window.convFixture.release(); return true; });
    await until(() => document.querySelectorAll(".tr-conv__placeholder").length === 0, "the bodies should land");
    await frames(20);
    const landed = await check(topOf, before.first.key);
    const settled = await check(view);
    assert.ok(landed !== null && Math.abs(landed - before.first.top) <= 1, `bodies landing above move the anchor ${before.first.top} → ${landed}` +
      `\n  before: ${JSON.stringify(before)}\n  after: ${JSON.stringify(settled)}`);
    console.log(`window: bodies read above the first visible row moved it ${(landed - before.first.top).toFixed(2)} px`);

    // 3b. An older session's rows prepended above hold it. Fifty turns a session: a reader at the foot of the newest
    // stands more than a page below its top, so nothing earlier is reached until the scroll to the top.
    await check(() => { window.convFixture.mount({ turns: 150, sessions: 3, gated: true }); window.convFixture.release(); return true; });
    await until(() => document.querySelector('.tr-conv[data-conv-state="ready"]') !== null, "ready");
    await until(() => {
      const scroller = document.querySelector(".tr-conv__scroll");
      return scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight <= 4;
    }, "at its foot");
    await frames(30);
    await pause(200);
    // At the foot, before the scroll to the top: only the newest is open, and no outline was read.
    const atStart = await check(() => ({ opened: [...window.convFixture.log.opened], outlined: [...window.convFixture.log.outlined] }));
    assert.deepEqual(atStart, { opened: ["c3"], outlined: [] }, "at the foot only the newest session is open, and no outline was read");
    await check(() => { window.convFixture.hold(); return true; });
    await check(() => { document.querySelector(".tr-conv__scroll").scrollTop = 0; return true; });
    await until(() => window.convFixture.log.outlined.includes("c2"), "reaching the top asks for the session before");
    await frames(20);
    const above = await check(view);
    assert.ok(!above.keys.some((key) => key.startsWith("t:c2:")), "the earlier session is not drawn yet");
    await check(() => { window.convFixture.release(); return true; });
    await until((height) => document.querySelector(".tr-conv__scroll").scrollHeight > height + 200, "the earlier session's rows should land above",
      above.scrollHeight);
    await frames(20);
    const prepended = await check(topOf, above.first.key);
    assert.ok(prepended !== null && Math.abs(prepended - above.first.top) <= 1, `an older session prepended moves the anchor ${above.first.top} → ${prepended}`);
    // What landed above the anchor is the session before's own rows, and nothing earlier was reached.
    const reached = await check((key) => {
      const rows = [...document.querySelectorAll("[data-conv-row]")];
      const anchorTop = rows.find((each) => each.dataset.key === key).getBoundingClientRect().top;
      return {
        above: rows.filter((each) => each.dataset.key.startsWith("t:c2:") && each.getBoundingClientRect().bottom <= anchorTop + 0.5).length,
        earliest: rows.filter((each) => each.dataset.key === "b:c1" || each.dataset.key.startsWith("t:c1:")).length,
        opened: [...new Set(window.convFixture.log.opened)].sort(),
        outlined: [...new Set(window.convFixture.log.outlined)],
      };
    }, above.first.key);
    assert.ok(reached.above > 0, `the session before's turns are mounted above the anchor (${JSON.stringify(reached)})`);
    assert.equal(reached.earliest, 0, "the chain's first session is not reached");
    assert.deepEqual([reached.opened, reached.outlined], [["c2", "c3"], ["c2"]], "only the newest and the session before were opened and read");
    console.log(`window: an older session's rows prepended above moved the first visible row ${(prepended - above.first.top).toFixed(2)} px; ` +
      `only the session before was read, from the top (${reached.above} of its turns mounted above)`);

    // 4. Jumps.
    await check(() => { window.convFixture.mount({ turns: 600, sessions: 2 }); return true; });
    await until(() => document.querySelector('.tr-conv[data-conv-state="ready"]') !== null, "ready");
    await frames(10);
    const first = await check(async () => {
      const client = window.convFixture.demo.sessionPort.open("c1");
      const outline = await client.turnOutline("c1");
      window.convFixture.demo.sessionPort.close("c1");
      return { key: outline.turns[0].key, ordinal: outline.turns[40].first_ordinal + 1, fortieth: outline.turns[40].key };
    });
    const jumped = await check((key) => window.convFixture.handle.current.jumpTo({ sessionId: "c1", turnKey: key }), first.key);
    assert.equal(jumped, true);
    const firstTop = await check(topOf, `t:c1:${first.key}`);
    assert.ok(firstTop !== null && Math.abs(firstTop) <= 1, `the first turn at the top (${firstTop})`);
    const byOrdinal = await check((ordinal) => window.convFixture.handle.current.jumpTo({ sessionId: "c1", ordinal }), first.ordinal);
    assert.equal(byOrdinal, true);
    const fortiethTop = await check(topOf, `t:c1:${first.fortieth}`);
    assert.ok(fortiethTop !== null && Math.abs(fortiethTop) <= 1, `the turn holding that ordinal at the top (${fortiethTop})`);
    assert.equal(await check(() => window.convFixture.handle.current.jumpTo({ sessionId: "elsewhere", ordinal: 1 })), false);
    // A jump whose row cannot be placed answers false, though the row is mounted: the scroller is held where it
    // stands (nothing it is told moves it), and the target is a turn in view below the top.
    const unplaced = await check(async () => {
      const scroller = document.querySelector(".tr-conv__scroll");
      const box = scroller.getBoundingClientRect();
      const target = [...document.querySelectorAll('[data-conv-row="turn"]')]
        .map((element) => ({ key: element.dataset.key, top: element.getBoundingClientRect().top - box.top }))
        .find((row) => row.top > 120 && row.top < scroller.clientHeight - 120);
      if (target === undefined) return { error: "no turn in view below the top" };
      const read = Object.getOwnPropertyDescriptor(Element.prototype, "scrollTop").get;
      scroller.scrollTo = () => {};
      Object.defineProperty(scroller, "scrollTop", { configurable: true, get() { return read.call(this); }, set() {} });
      let answer;
      try {
        answer = await window.convFixture.handle.current.jumpTo({ sessionId: "c1", turnKey: target.key.slice("t:c1:".length) });
      } finally {
        delete scroller.scrollTo;
        delete scroller.scrollTop;
      }
      const element = [...document.querySelectorAll('[data-conv-row="turn"]')].find((each) => each.dataset.key === target.key);
      return { answer, mounted: element !== undefined, top: element === undefined ? null : element.getBoundingClientRect().top - box.top };
    });
    assert.equal(unplaced.error, undefined, unplaced.error);
    assert.ok(unplaced.mounted && Math.abs(unplaced.top) > 1, `the row stayed mounted and away from the top (${JSON.stringify(unplaced)})`);
    assert.equal(unplaced.answer, false, "a row that was not placed answers false");
    console.log(`window: jumped to the chain's first turn and to a turn by its ordinal; a row held from the top answered false (${Math.round(unplaced.top)} px down)`);

    // 5. A narrower column re-measures every row.
    await check(() => { window.convFixture.setWidth(440); return true; });
    await frames(30);
    const packed = await check(() => {
      const rows = [...document.querySelectorAll("[data-conv-row]")].map((element) => element.getBoundingClientRect())
        .sort((a, b) => a.top - b.top);
      let overlaps = 0;
      for (let i = 1; i < rows.length; i += 1) if (rows[i].top < rows[i - 1].bottom - 0.5) overlaps += 1;
      return { rows: rows.length, overlaps };
    });
    assert.equal(packed.overlaps, 0, `${packed.overlaps} of ${packed.rows} rows overlap after the width changed`);
    console.log(`window: ${packed.rows} rows re-measured at a narrower width, none overlapping`);

    // 6. Every state and its slot; every open closed.
    const balances = await check(() => window.convFixture.unmount());
    assert.equal(balances.length, 7);
    for (const [at, { opens, closes }] of balances.entries()) {
      assert.ok(opens > 0 && opens === closes, `view ${at + 1}: opens ${opens}, closes ${closes}`);
    }
    await check(() => { window.convFixture.mount({ mode: "never" }); return true; });
    await until(() => document.querySelector('.tr-conv[data-conv-state="reading"] [data-slot="reading"]') !== null, "reading draws its slot");
    await check(() => { window.convFixture.mount({ mode: "unsupported" }); return true; });
    await until(() => document.querySelector('.tr-conv[data-conv-state="unavailable"] [data-slot="unavailable"][data-kind="unsupported"]') !== null,
      "unsupported draws its slot");
    await check(() => { window.convFixture.mount({ mode: "refused" }); return true; });
    await until(() => document.querySelector('.tr-conv[data-conv-state="unavailable"] [data-slot="unavailable"][data-kind="refused"]')
      ?.textContent === "No grant for this conversation", "refused draws its slot with the port's words");
    await check(() => { window.convFixture.mount({ mode: "missing", turns: 20 }); return true; });
    await until(() => document.querySelector('.tr-conv[data-conv-state="catching-up"] [data-slot="catching-up"]') !== null,
      "a chain's last session not held is catching up, and says so");
    await check(() => { window.convFixture.mount({ turns: 0 }); return true; });
    await until(() => document.querySelector('.tr-conv[data-conv-state="ready"] [data-slot="empty"]') !== null, "an empty chain draws its slot");
    const states = await check(() => window.convFixture.unmount());
    for (const { opens, closes } of states.slice(7)) assert.equal(opens, closes, `opens ${opens}, closes ${closes}`);
    console.log(`window: reading, unavailable (unsupported, refused), catching up and empty each drew their slot; ` +
      `every view closed what it opened (${states.map(({ opens }) => opens).join(", ")} opens)`);

    assert.deepEqual(errors, []);
    console.log("PASS: opens at the end, follows and holds, keeps its place within 1 px, jumps, re-measures, and says every state.");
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
