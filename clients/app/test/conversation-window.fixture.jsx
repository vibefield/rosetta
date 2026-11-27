// The conversation view over the room's synthetic conversation, in a real
// window: no daemon. `window.convFixture.mount(config)` draws it afresh:
//
//   turns, sessions, seed   the demo's options
//   mode                    "demo" (the default) · "never" (no open ever answers) · "refused" (every open is refused)
//                           · "unsupported" (the client has no turn reads) · "missing" (the chain's last session is
//                           one the daemon does not hold)
//   gated                   the client's page and outline reads wait until the test calls `release()`
//   tail                    the host draws a tail of this height in px (a reply still being written)
//
// Every call the host's slots get is logged, and `setWidth` changes the
// column's box, so the test reads the view as a host would.
import { createRef, useState } from "react";
import { flushSync } from "react-dom";
import { createRoot } from "react-dom/client";
import { ConversationView } from "../../room/src/conversation/index";
import { createConversationDemo } from "../../room/src/fixtures/conversation";
import "../renderer/src/styles/tokens.css";
import "../../room/src/styles/conversation.css";

const root = createRoot(document.getElementById("root"));
const log = { latest: [], away: [], opens: 0, closes: 0, reads: 0, outlines: 0, opened: [], outlined: [] };
let gate = null;
let open = () => {};
const arm = () => {
  gate = new Promise((resolve) => {
    open = resolve;
  });
};

function gatedPort(port) {
  return {
    open(id) {
      log.opens += 1;
      log.opened.push(id);
      const client = port.open(id);
      if (typeof client.turns !== "function") return client;
      return {
        ...client,
        async turns(...args) {
          log.reads += 1;
          if (gate !== null) await gate;
          return client.turns(...args);
        },
        async turnOutline(...args) {
          log.outlines += 1;
          log.outlined.push(args[0]);
          if (gate !== null) await gate;
          return client.turnOutline(...args);
        },
      };
    },
    close(id) {
      log.closes += 1;
      port.close(id);
    },
  };
}

function Frame({ port, assets, chain, width, tail }) {
  const [box, setBox] = useState(width);
  window.convFixture.setWidth = (px) => flushSync(() => setBox(px));
  return (
    <div style={{ width: box, height: 800, display: "flex", flexDirection: "column" }}>
      <ConversationView ref={window.convFixture.handle} sessionPort={port} assets={assets} chain={chain}
        reading={<p data-slot="reading">Reading the conversation</p>}
        catchingUp={<p data-slot="catching-up">Catching up</p>}
        empty={<p data-slot="empty">No turns yet</p>}
        tail={tail === undefined ? undefined : <div data-slot="tail" style={{ height: tail }}>A reply still being written</div>}
        unavailable={(reason) => <p data-slot="unavailable" data-kind={reason.kind}>{reason.kind === "unsupported" ? "An older index" : reason.message}</p>}
        onLatest={(latest) => log.latest.push(latest === null ? null : latest.turnKey)}
        onAway={(away, unseen) => log.away.push([away, unseen])} />
    </div>
  );
}

let mounts = 0;
// Each view's opens and closes, taken once it has unmounted.
const balances = [];
const unmountNow = () => {
  flushSync(() => root.render(null));
  if (mounts > 0) balances.push({ opens: log.opens, closes: log.closes });
};
window.convFixture = {
  log,
  balances,
  handle: createRef(),
  demo: null,
  release() {
    gate = null;
    open();
  },
  hold() {
    arm();
  },
  mount(config = {}) {
    // The view before is unmounted first, so its closes are its own.
    unmountNow();
    Object.assign(log, { latest: [], away: [], opens: 0, closes: 0, reads: 0, outlines: 0, opened: [], outlined: [] });
    const demo = createConversationDemo({ turns: config.turns ?? 300, sessions: config.sessions ?? 1, seed: config.seed ?? 4 });
    if (config.mode === "unsupported") demo.unsupported();
    gate = null;
    if (config.gated) arm();
    let port = gatedPort(demo.sessionPort);
    if (config.mode === "never") port = { open: () => new Promise(() => {}), close() {} };
    if (config.mode === "refused") port = { open: () => Promise.reject(new Error("No grant for this conversation")), close() {} };
    const chain = config.mode === "missing" ? [...demo.chain, "gone"] : demo.chain;
    window.convFixture.demo = demo;
    window.convFixture.handle = createRef();
    mounts += 1;
    flushSync(() => root.render(<Frame key={mounts} port={port} assets={demo.assets} chain={chain} width={config.width ?? 760}
      tail={config.tail} />));
    return chain;
  },
  unmount() {
    unmountNow();
    return balances;
  },
};
window.convFixture.ready = true;
