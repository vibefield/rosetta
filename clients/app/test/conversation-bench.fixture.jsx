// The conversation view over the room's synthetic conversation, in a real window, as the bench measures it: no
// daemon. `window.bench.mount({ turns })` draws it afresh (one session; the chain's length is the figure the
// budgets are read at), and the rest of `window.bench` is what the test asks of it:
//
//   arrive(text)      one more turn, told to the view as the daemon would; the turn components it rendered
//                     (conversation-bench.html's commit hook), its wall time and React's own render time
//   hold / release    the client's page and outline reads wait until `release`
//   probe()           a feed of the SAME code over the same demo, told what the window shows, so `held()` can be read
//                     (the view's own feed is private to it)
//   scrollThrough()   the reader goes from the foot to the first turn, one window at a time, or says it stalled
//   jumpToFirst()     a jump to the chain's first turn, in frames
//
// Every open the view makes is counted as it happens, so the most the view held open at once is read, not guessed.
import { createRef, Profiler } from "react";
import { flushSync } from "react-dom";
import { createRoot } from "react-dom/client";
import { ConversationView } from "../../room/src/conversation/index";
import { createConversationFeed } from "../../room/src/conversation/feed";
import { createSessionLeases } from "../../room/src/lib/session-leases";
import { createConversationDemo } from "../../room/src/fixtures/conversation";
import "../renderer/src/styles/tokens.css";
import "../../room/src/styles/conversation.css";

const root = createRoot(document.getElementById("root"));
const frame = () => new Promise((resolve) => requestAnimationFrame(resolve));
const frames = async (n) => { for (let i = 0; i < n; i += 1) await frame(); };
const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

const leases = { now: 0, most: 0, opens: 0, closes: 0 };
const profile = { commits: 0, actual: 0 };
let gate = null;
let release = () => {};
let demo = null;
const handle = createRef();
let probeFeed = null;
let mounts = 0;

function countedPort(port) {
  return {
    open(id) {
      leases.opens += 1;
      leases.now += 1;
      leases.most = Math.max(leases.most, leases.now);
      const client = port.open(id);
      return {
        ...client,
        async turns(...args) {
          if (gate !== null) await gate;
          return client.turns(...args);
        },
        async turnOutline(...args) {
          if (gate !== null) await gate;
          return client.turnOutline(...args);
        },
      };
    },
    close(id) {
      leases.closes += 1;
      leases.now -= 1;
      port.close(id);
    },
  };
}

const scroller = () => document.querySelector(".tr-conv__scroll");
const elements = () => document.querySelector(".tr-conv").querySelectorAll("*").length;
const keyParts = (key) => {
  const [, sessionId, ...rest] = key.split(":");
  return { sessionId, turnKey: rest.join(":") };
};
/** The first and last turn rows the window shows, as the feed names them. */
function shown() {
  const box = scroller().getBoundingClientRect();
  const rows = [...document.querySelectorAll('[data-conv-row="turn"]')]
    .map((element) => ({ key: element.dataset.key, rect: element.getBoundingClientRect() }))
    .filter(({ rect }) => rect.bottom > box.top + 0.5 && rect.top < box.bottom - 0.5)
    .sort((a, b) => a.rect.top - b.rect.top);
  if (rows.length === 0) return null;
  return { first: keyParts(rows[0].key), last: keyParts(rows.at(-1).key) };
}
const topOf = (key) => {
  const element = [...document.querySelectorAll("[data-conv-row]")].find((each) => each.dataset.key === key);
  return element === undefined ? null : element.getBoundingClientRect().top - scroller().getBoundingClientRect().top;
};
const firstRow = () => {
  const box = scroller().getBoundingClientRect();
  return [...document.querySelectorAll("[data-conv-row]")]
    .map((element) => ({ key: element.dataset.key, top: element.getBoundingClientRect().top - box.top, height: element.getBoundingClientRect().height }))
    .sort((a, b) => a.top - b.top)
    .find((row) => row.top + row.height > 0) ?? null;
};

window.bench = {
  ready: true,
  leases,
  handle,
  elements,
  topOf,
  firstRow,
  shown,
  get demo() { return demo; },
  mount({ turns, seed = 4 }) {
    // The view before is unmounted first: a new view is a new mount, never the old one given other props.
    flushSync(() => root.render(null));
    mounts += 1;
    probeFeed?.dispose();
    probeFeed = null;
    Object.assign(leases, { now: 0, most: 0, opens: 0, closes: 0 });
    Object.assign(profile, { commits: 0, actual: 0 });
    gate = null;
    demo = createConversationDemo({ turns, sessions: 1, seed });
    const port = countedPort(demo.sessionPort);
    flushSync(() => root.render(
      <div key={mounts} style={{ width: 960, height: "100vh", display: "flex", flexDirection: "column" }}>
        <Profiler id="conversation" onRender={(_id, _phase, actual) => { profile.commits += 1; profile.actual += actual; }}>
          <ConversationView ref={handle} sessionPort={port} assets={demo.assets} chain={demo.chain}
            reading={<p>Reading the conversation</p>} catchingUp={<p>Catching up</p>} empty={<p>No turns yet</p>} />
        </Profiler>
      </div>,
    ));
    return demo.chain;
  },
  hold() {
    gate = new Promise((resolve) => { release = resolve; });
  },
  release() {
    gate = null;
    release();
  },
  /** One more turn. `flushSync` makes the commit synchronous, so the time is the arrival's own. */
  async arrive(text) {
    await pause(60);
    window.convRenders.reset();
    profile.commits = 0;
    profile.actual = 0;
    const started = performance.now();
    flushSync(() => demo.append(text));
    const ms = performance.now() - started;
    const sync = { ...window.convRenders.read(), commits: profile.commits, actual: profile.actual };
    await pause(60);
    return { ms, turns: sync.turns, commits: sync.commits, react: sync.actual, later: window.convRenders.read().turns - sync.turns };
  },
  /** The turn components rendered while nothing arrives. */
  async idle(ms) {
    await pause(60);
    window.convRenders.reset();
    await pause(ms);
    return window.convRenders.read().turns;
  },
  /** A feed of the view's own code, over the same demo, that is told what the window shows. */
  probe() {
    probeFeed?.dispose();
    probeFeed = createConversationFeed({ sessions: createSessionLeases(demo.sessionPort) });
    probeFeed.setChain(demo.chain);
    return true;
  },
  /** The reader goes from the foot to the first turn, a window at a time; every turn passes through the window. The
   * scroll has stalled when `stallSteps` steps in a row bring it no nearer the top than it has been: a bound counted
   * in the reader's own steps, so a machine that draws its frames slowly takes no fewer of them. */
  async scrollThrough({ stallSteps }) {
    const el = scroller();
    const started = performance.now();
    const most = { elements: 0, bodies: 0, replyBytes: 0, rows: 0, open: 0 };
    let steps = 0;
    let last = null;
    let nearest = el.scrollTop;
    let still = 0;
    let longest = 0;
    while (el.scrollTop > 0) {
      if (still >= stallSteps) return { stalled: true, steps, still: longest, most, scrollTop: el.scrollTop, scrollHeight: el.scrollHeight };
      el.scrollTop = Math.max(0, el.scrollTop - (el.clientHeight - 40));
      await frames(2);
      steps += 1;
      if (el.scrollTop < nearest) {
        nearest = el.scrollTop;
        still = 0;
      } else {
        still += 1;
        longest = Math.max(longest, still);
      }
      const view = shown();
      if (view !== null) {
        probeFeed?.setViewport(view);
        last = view;
      }
      const held = probeFeed?.held() ?? { bodies: 0, replyBytes: 0, open: [] };
      most.elements = Math.max(most.elements, elements());
      most.bodies = Math.max(most.bodies, held.bodies);
      most.replyBytes = Math.max(most.replyBytes, held.replyBytes);
      most.open = Math.max(most.open, held.open.length);
      most.rows = Math.max(most.rows, document.querySelectorAll("[data-conv-row]").length);
      if (steps % 40 === 0) await pause(0);
    }
    await frames(10);
    return { stalled: false, steps, still: longest, most, last, ms: performance.now() - started, scrollHeight: el.scrollHeight };
  },
  /** A jump to the chain's first turn: the frames until it answers, and where its row stands. */
  async jumpToFirst() {
    const client = demo.sessionPort.open("c1");
    const outline = await client.turnOutline("c1");
    demo.sessionPort.close("c1");
    const key = `t:c1:${outline.turns[0].key}`;
    let answered = false;
    let n = 0;
    const answer = handle.current.jumpTo({ sessionId: "c1", ordinal: outline.turns[0].first_ordinal }).then((value) => { answered = value; return value; });
    let done = false;
    answer.then(() => { done = true; });
    while (!done && n < 200) { await frame(); n += 1; }
    const placed = await answer;
    return { placed, frames: n, top: topOf(key), key };
  },
};
