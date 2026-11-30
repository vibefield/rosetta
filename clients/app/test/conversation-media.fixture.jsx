// Four turns of the conversation view, drawn alone with no daemon: one whose
// reply sent a video and whose run can be opened, one whose reply sent one
// picture, one whose prompt is stored as a member, and one whose run's first
// read fails and whose second answers. The video is recorded in this page from
// a painted canvas, and the host's address for it (`mediaAssetUrl`) is an
// object URL, which honours byte ranges, offered before play
// (`mediaFirstFrame`). Every read the turns make of their runs' rows is
// counted. The member's whole text is answered once the test calls
// `releaseText()`; every prompt the host is given is logged. The fourth turn
// says the failed read in the host's own line (`words.runFailed`), and every
// reason that line is handed is logged.
import { useMemo } from "react";
import { createRoot } from "react-dom/client";
import { ConversationGalleryHost } from "../../room/src/conversation/ConversationMedia";
import { ConversationTurnView, turnSlotsOf } from "../../room/src/conversation/ConversationTurnView";
import { createRoomStorage } from "../../room/src/lib/room-storage";
import { createSessionLeases } from "../../room/src/lib/session-leases";
import { PartsContext } from "../../room/src/parts-context";
import "../renderer/src/styles/tokens.css";
import "../../room/src/styles/conversation-turn.css";

const T0 = Date.UTC(2026, 0, 5, 10);
const VIDEO = "a1".repeat(32);
const PICTURE = "b2".repeat(32);
const PASTE = "c3".repeat(32);
const log = { rowReads: 0, media: 0, images: [], ready: false, error: null, textReads: 0, prompts: [],
  preview: "The first lines of a long paste", whole: "The first lines of a long paste, and every line after them.",
  retryReads: 0, retryReasons: [], retryFailed: "These steps could not be read." };
let releaseText = () => {};
const textGate = new Promise((resolve) => {
  releaseText = resolve;
});
log.releaseText = () => releaseText();
window.mediaFixture = log;

const row = (ordinal, body) => ({
  timeline_id: `m-r${ordinal}`, session_id: "m", ordinal, group: { id: "g", kind: "agent_cycle", derivation: "native" },
  response: null, block_index: null, native_id: null, parent_native_id: null, at: T0 + ordinal * 1000, model: null,
  effort: null, body, parent_tool_native_id: null,
  usage: { input: null, output: null, cache_read: null, cache_write: null, thinking: null, cache_write_1h: null,
    web_searches: null, service_tier: null, route: null, billed_pico_usd: null, scope: "request", requests: null },
  provenance: { agent_version: null, src_cursor: null, src_offset: null },
});
const shell = (ordinal, text) => row(ordinal, { type: "tool_use", tool: {
  correlation: { key: `k${ordinal}`, derivation: "native_id" }, native: { id: null, namespace: null, name: "Bash", provider: null },
  status: { value: "succeeded", basis: "native_state" },
  action: { type: "shell", command: { type: "inline", text }, cwd: null, timeout_ms: null, background: false,
    outcome: { exit_code: 0, signal: null, process_id: null } },
  failure: null, timing: null,
} });
const attachment = (id, kind, digest, mediaType, extension, bytes, width, height) => ({
  id, kind, label: null, name: `${id}.${extension}`, media_type: mediaType, byte_len: bytes,
  source: { type: "asset", asset: { url: `/api/assets/${digest}.${extension}`, digest, media_type: mediaType, byte_len: bytes } },
  dimensions: { width, height }, message_ranges: [],
});
const prompt = (ordinal, text) => row(ordinal, { type: "user", text: { type: "inline", text }, attachments: [] });
const reply = (ordinal, text, attachments) => row(ordinal, { type: "agent", text: { type: "inline", text }, attachments, citations: [] });
const RUN_ROWS = [shell(2, "npm test"), shell(3, "npm run build")];
const run = {
  first_ordinal: 2, last_ordinal: 3, first_at: T0 + 2000, last_at: T0 + 3000, tools: 2, mcp: [],
  kinds: [{ kind: "shell", count: 2 }], thoughts: 0, failed: 0, running: 0, media: [], media_omitted: 0,
};
const RETRY_ROWS = [shell(10, "npm run lint")];
const retryRun = { ...run, first_ordinal: 10, last_ordinal: 10, first_at: T0 + 10000, last_at: T0 + 10000, tools: 1,
  kinds: [{ kind: "shell", count: 1 }] };
const turnOf = (key, first, last, parts) => ({
  key, session_id: "m", first_ordinal: first, last_ordinal: last, prompt: prompt(first, "Show me what you made."),
  parts, parts_omitted: 0, tools: 2, mcp: [], kinds: [{ kind: "shell", count: 2 }], thoughts: 0, failed: 0, running: 0,
  first_at: T0 + first * 1000, last_at: T0 + last * 1000, outcome: { state: "finished", reason: null, at: T0 + last * 1000 },
});

async function recordClip() {
  const types = ["video/mp4;codecs=avc1.42E01E", "video/webm;codecs=vp9", "video/webm;codecs=vp8"];
  const type = types.find((each) => typeof MediaRecorder === "function" && MediaRecorder.isTypeSupported(each));
  if (type === undefined) throw new Error("this build records no video type the page tried");
  const canvas = document.createElement("canvas");
  canvas.width = 320;
  canvas.height = 180;
  const context = canvas.getContext("2d");
  let frame = 0;
  const paint = () => {
    context.fillStyle = `hsl(${(frame += 7) % 360} 60% 50%)`;
    context.fillRect(0, 0, 320, 180);
    context.fillStyle = "white";
    context.fillRect(frame % 300, 80, 20, 20);
  };
  paint();
  const painting = setInterval(paint, 33);
  const recorder = new MediaRecorder(canvas.captureStream(30), { mimeType: type, videoBitsPerSecond: 200000 });
  const chunks = [];
  recorder.ondataavailable = (event) => chunks.push(event.data);
  const stopped = new Promise((resolve) => { recorder.onstop = resolve; });
  recorder.start();
  await new Promise((resolve) => setTimeout(resolve, 1500));
  recorder.stop();
  await stopped;
  clearInterval(painting);
  return { blob: new Blob(chunks, { type: type.split(";")[0] }), type };
}

function pictureUrl() {
  const canvas = document.createElement("canvas");
  canvas.width = 160;
  canvas.height = 100;
  const context = canvas.getContext("2d");
  context.fillStyle = "steelblue";
  context.fillRect(0, 0, 160, 100);
  return canvas.toDataURL("image/png");
}

function Fixture({ clipUrl, picture }) {
  const value = useMemo(() => ({
    assets: {
      imageAssetUrl: (asset, variant) => {
        log.images.push(variant);
        return asset.digest === PICTURE ? picture : null;
      },
      attachmentAssetUrl: (asset) => asset.url,
      mediaAssetUrl: () => {
        log.media += 1;
        return clipUrl;
      },
      mediaFirstFrame: true,
    },
    sessions: createSessionLeases({
      open: () => ({
        readAsset: () => new Promise(() => {}),
        async readTextAsset(asset) {
          log.textReads += 1;
          await textGate;
          if (asset.digest !== PASTE) throw new Error("not a member of this page");
          return log.whole;
        },
      }),
      close() {},
    }),
    host: null,
    storage: createRoomStorage("media.", null),
  }), [clipUrl, picture]);
  const slots = useMemo(() => turnSlotsOf({}, {
    readRows: async () => {
      log.rowReads += 1;
      return { entries: RUN_ROWS, watermark: "w", cursor: null };
    },
  }), []);
  const videoTurn = turnOf("m-r1", 1, 4, [
    { kind: "run", run },
    { kind: "reply", row: reply(4, "Here is the clip.", [attachment("clip", "video", VIDEO, "video/mp4", "mp4", 120000, 320, 180)]) },
  ]);
  const pictureTurn = turnOf("m-r5", 5, 6, [
    { kind: "reply", row: reply(6, "And the picture.", [attachment("shot", "image", PICTURE, "image/png", "png", 4000, 160, 100)]) },
  ]);
  const pasted = { type: "member", preview: log.preview, byte_len: 48 * 1024,
    asset: { url: `/api/assets/${PASTE}.txt`, digest: PASTE, media_type: "text/plain", byte_len: 48 * 1024 } };
  const pasteTurn = { ...turnOf("m-r7", 7, 8, [{ kind: "reply", row: reply(8, "Read it.", []) }]),
    prompt: row(7, { type: "user", text: pasted, attachments: [] }) };
  const pasteSlots = useMemo(() => turnSlotsOf({ renderPrompt: (prompt, drawn) => {
    log.prompts.push(prompt.text);
    return drawn;
  } }, { readRows: () => Promise.reject(new Error("no run in this turn")) }), []);
  const retryTurn = turnOf("m-r9", 9, 11, [
    { kind: "run", run: retryRun },
    { kind: "reply", row: reply(11, "Linted.", []) },
  ]);
  const retrySlots = useMemo(() => turnSlotsOf({ words: { runFailed: (reason) => {
    log.retryReasons.push(reason);
    return log.retryFailed;
  } } }, {
    readRows: async () => {
      log.retryReads += 1;
      if (log.retryReads === 1) throw new Error("The daemon is gone");
      return { entries: RETRY_ROWS, watermark: "w", cursor: null };
    },
  }), []);
  return (
    <PartsContext.Provider value={value}>
      <ConversationGalleryHost homeDir={null} onReceipt={() => {}}>
        <div className="tr-conv" style={{ width: 640, padding: 24 }}>
          <ConversationTurnView sessionId="m" turn={videoTurn} index={0} lead={false} slots={slots} />
          <ConversationTurnView sessionId="m" turn={pictureTurn} index={1} lead={false} slots={slots} />
          <ConversationTurnView sessionId="m" turn={pasteTurn} index={2} lead={false} slots={pasteSlots} />
          <ConversationTurnView sessionId="m" turn={retryTurn} index={3} lead={false} slots={retrySlots} />
        </div>
      </ConversationGalleryHost>
    </PartsContext.Provider>
  );
}

recordClip().then(
  ({ blob, type }) => {
    log.type = type;
    createRoot(document.getElementById("root")).render(<Fixture clipUrl={URL.createObjectURL(blob)} picture={pictureUrl()} />);
    log.ready = true;
  },
  (error) => {
    log.error = String(error?.message ?? error);
  },
);
