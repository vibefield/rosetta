// History's column over a synthetic conversation, one row arriving at a time:
// no daemon, no archive. The page's own commit hook (transcript-arrival.html)
// counts the reading blocks each arrival renders; `arrive` times the arrival's
// commit, which `flushSync` makes synchronous.
import { useMemo, useState } from "react";
import { flushSync } from "react-dom";
import { createRoot } from "react-dom/client";
import { RoomProvider } from "../../room/src/room-context";
import { TranscriptColumn } from "../../room/src/components/Transcript";
import { ports } from "./support/room-ports.mjs";
import { entry, inline, shell } from "./support/ledger-fixtures.mjs";
import "../renderer/src/styles/tokens.css";
import "../renderer/src/styles/app.css";
import "../../room/src/styles/room.css";
import "../../room/src/styles/transcript.css";

const nothing = () => {};
const MINUTE = 60_000;
const START = Date.now() - 3 * 24 * 60 * MINUTE;
const settle = () => new Promise(resolve => setTimeout(resolve, 60));

/** The node test's conversation (transcript-reading-identity.test.mjs): a turn
 * is a prompt, a reply, a run of five commands and a closing reply, one second
 * apart, with a twenty-minute pause before every fiftieth turn. */
function conversation(count) {
  const rows = [];
  let at = START;
  for (let turn = 0; rows.length < count; turn += 1) {
    if (turn > 0 && turn % 50 === 0) at += 20 * MINUTE;
    const group = { id: `g${turn}`, kind: "agent_cycle", derivation: "native" };
    const parts = [
      ordinal => entry({ type: "user", text: inline(`Step ${turn}: carry on.`), attachments: [] },
        { timeline_id: `r${ordinal}`, ordinal, at, group: { id: `u${turn}`, kind: "user_turn", derivation: "native" } }),
      ordinal => reply(ordinal, at, group, `Looking at step ${turn}.`),
      ...Array.from({ length: 5 }, (_, command) => ordinal => command_(ordinal, at, group, `make step-${turn}-${command}`)),
      ordinal => reply(ordinal, at, group, `Step ${turn} is done.`),
    ];
    for (const part of parts) {
      if (rows.length === count) break;
      const ordinal = rows.length + 1;
      rows.push(part(ordinal));
      at += 1000;
    }
  }
  return rows;
}
function reply(ordinal, at, group, text) {
  return entry({ type: "agent", text: inline(text), attachments: [], citations: [] },
    { timeline_id: `r${ordinal}`, ordinal, at, group, model: "model-a" });
}
function command_(ordinal, at, group, text) {
  return shell(text, { timeline_id: `r${ordinal}`, ordinal, at, group });
}
function arriving(rows) {
  const last = rows.at(-1);
  return [...rows, command_(last.ordinal + 1, last.at + 1000, last.group, `make arrival-${last.ordinal + 1}`)];
}

const session = { id: "s1", native_session_id: "arrival-fixture", runtime_id: "claude", project_id: "p1",
  cwd: "/demo", parent_session_id: null, delegation: null, root_session_id: "s1", role: "main",
  title: "One arriving row", summary: null, started_at: START, updated_at: START,
  stream_state: "indexed", activity: { first_at: START, last_at: START } };

function Fixture() {
  const [doc, setDoc] = useState({ key: 0, rows: conversation(200) });
  const feed = useMemo(() => ({ rows: doc.rows, snapshotReady: true, timelineMeta: null, status: "live", watermark: null,
    earlier: { kind: "none" }, earlierNotice: null, earlierAbove: 0, landed: null,
    holdEarlier: nothing, revealEarlier: nothing, retryEarlier: nothing, dismissEarlierNotice: nothing,
    canLoadEarlier: false, loadEarlier: nothing, loadAnchor: async () => false }), [doc.rows]);
  window.arrivalFixture = {
    /** A fresh column over `count` rows. */
    load(count) {
      flushSync(() => setDoc(old => ({ key: old.key + 1, rows: conversation(count) })));
      return count;
    },
    /** One more row: the arrival's commit time and the reading blocks it rendered, effects included. The commit
     * time leaves out the page's own commit hook, which walks every fiber (transcript-arrival.html). */
    async arrive() {
      await settle();
      window.readingRenders.reset();
      const started = performance.now();
      flushSync(() => setDoc(old => ({ ...old, rows: arriving(old.rows) })));
      const ms = performance.now() - started - window.readingRenders.read().hookMs;
      await settle();
      return { ms, ...window.readingRenders.read() };
    },
  };
  return <div className="ah-frame" style={{ display: "flex", flexDirection: "column" }}>
    <div className="ah-room" style={{ position: "relative", inset: "auto", flex: 1, minHeight: 0 }}>
      <div className="ah-cols" style={{ display: "grid", gridTemplateColumns: "minmax(0, 1fr)" }}>
        <TranscriptColumn key={doc.key} session={session} sessions={[session]} duringBackfill={false}
          project={null} focus={null} onFocusConsumed={nothing} feed={feed}
          onReceipt={nothing} stepper={null} onStepMatch={nothing} onDismissStepper={nothing}
          getRuntimeKind={() => "claude-code"} homeDirectory={null} />
      </div>
    </div>
  </div>;
}
createRoot(document.getElementById("root")).render(<RoomProvider ports={ports}><Fixture /></RoomProvider>);
