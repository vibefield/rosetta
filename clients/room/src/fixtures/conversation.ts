// A synthetic conversation for the conversation view: a chain of sessions of
// plain prompts and replies, read by turns through a port that answers as the
// daemon's turn reads do, so a harness, a bench or a host's catalog can draw
// the view with no daemon. Deterministic: the same options (seed and now
// included) give the same rows, turns, outlines and pages. Nothing here knows
// a host; every word is a plain sentence from the fixed lists below.
//
// What the port answers, as the daemon's reads do:
// - `turns` pages a session's turns oldest first, newest `limit` before a
//   point, `more_before` while older turns exist; a watermark that is not the
//   session's current one rejects with `CursorExpiredError`.
// - `turnOutline` lists every turn; `turnRows` reads a turn's rows inside a
//   range clamped to the turn's own, newest `limit` first, paged by a cursor.
// - `subscribeTurns` sends one snapshot of the newest `limit` turns (the
//   outline too when asked), then each turn an `append` changes or adds.
// - `readAsset` and `readTextAsset` answer the demo's own members: small PNG
//   pictures it draws itself, and a compaction's stored summary.
import { ApiRequestError, CursorExpiredError } from "@vibefield/rosetta-protocol";
import type {
  AssetRef,
  AttachmentRef,
  ConversationTurn,
  GroupKind,
  KindCount,
  McpCalls,
  TimelineBody,
  TimelineEntry,
  TimelinePage,
  ToolAction,
  ToolActionKind,
  ToolStatus,
  TurnMark,
  TurnMedia,
  TurnOutline,
  TurnPage,
  TurnPart,
  TurnRun,
  TurnState,
} from "@vibefield/rosetta-protocol";
import type { ConversationSessionClient, ConversationSessionPort, TurnsSubscriptionHandlers } from "../conversation/ports";
import type { AssetSource } from "../ports";

export interface ConversationDemoOptions {
  /** Turns in the whole chain, shared out over its sessions. Default 12. */
  readonly turns?: number;
  /** Sessions in the chain, oldest first. Default 1. */
  readonly sessions?: number;
  /** Pictures on some runs: one on some, several on others. Default false. */
  readonly media?: boolean;
  /** The chain's newest turn is still at work: open, with a tool running and
   * no reply yet, and each `append` leaves its new turn open. Default false. */
  readonly live?: boolean;
  /** The generator's seed. Default 1. */
  readonly seed?: number;
  /** When the chain's newest turn began, in ms. Default a fixed instant, so
   * nothing in the demo depends on the clock. */
  readonly now?: number;
}

export interface ConversationDemo {
  readonly sessionPort: ConversationSessionPort;
  readonly assets: AssetSource;
  /** The chain's session ids, oldest first. */
  readonly chain: readonly string[];
  /** A new turn of `text` and a reply in the chain's last session, told to
   * every open subscription of it with the turn before it. */
  append(text: string): void;
  /** The sessions are read again: each open subscription hears `onReset`,
   * then a fresh snapshot under a new watermark, which expires the old one. */
  reset(): void;
  /** Every LATER `open` answers a client with no turn reads at all, as a host
   * over a daemon that has none would. */
  unsupported(): void;
}

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const DEFAULT_NOW = Date.UTC(2025, 9, 1, 12, 0, 0);
/** As the daemon's turn read: at most 64 parts, 16 media per run, 160 bytes of preview. */
const PARTS_MAX = 64;
const RUN_MEDIA_MAX = 16;
const PREVIEW_MAX_BYTES = 160;

const PROMPTS = [
  "Read the notes in the folder and tell me what changed this week.",
  "Sort the list by date and keep the newest entries first.",
  "Rename the helper so its name says what it returns.",
  "Write a short summary of the three longest files.",
  "Check that every link in the guide still opens.",
  "Add a test for the empty case.",
  "Keep the table's header in view while it scrolls.",
  "Why does the second step take so long?",
  "Draw a small chart of the counts by day.",
  "Split the long function into two.",
  "Find where the old name is still used.",
  "Turn the paragraph into a list of steps.",
] as const;

const REPLIES = [
  "Done. The list is sorted by date, newest first.",
  "Three files changed this week: the index, the guide and the changelog.",
  "The helper is now `latestEntry`, and every caller uses the new name.",
  "The second step reads every file twice. Reading each file once halves its time.",
  "Here is the chart of the counts by day. Tuesday is the busiest.",
  "I added a test for the empty case. It fails before the change and passes after it.",
  "Every link opens. Two of them now redirect to a newer address.",
  "The function is two now: one reads the file, the other writes it.",
  "The old name is still used in two places:\n\n- `src/list.ts`, in the sort\n- `docs/guide.md`, in an example",
  "The steps:\n\n1. Read the file.\n2. Sort its lines.\n3. Write it back.",
] as const;

const THOUGHTS = ["Reading the files first.", "The order matters here.", "Two of these can wait."] as const;
const FILES = ["notes/week.md", "src/list.ts", "src/table.ts", "docs/guide.md", "test/list.test.ts"] as const;
const COMMANDS = ["npm test", "npm run build", "ls notes", "git status"] as const;
const FAILURE = "The service was busy. Try again in a moment.";

const PROVENANCE = { agent_version: null, src_cursor: null, src_offset: null } as const;
const NO_USAGE = {
  input: null, output: null, cache_read: null, cache_write: null, thinking: null, cache_write_1h: null,
  web_searches: null, service_tier: null, route: null, billed_pico_usd: null, scope: "request", requests: null,
} as const;

/* ── determinism ─────────────────────────────────────────────────────────── */

/** A small seeded generator (mulberry32): the same seed, the same numbers. */
function seeded(seed: number): () => number {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let t = state;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

function pick<T>(list: readonly T[], next: () => number): T {
  return list[Math.floor(next() * list.length)]!;
}

/** A 64-hex name for a member, the same for the same seed (FNV-1a, eight
 * rounds). Not a content hash. */
function digestOf(seed: string): string {
  let hex = "";
  for (let round = 0; hex.length < 64; round += 1) {
    let hash = (0x811c9dc5 ^ round) >>> 0;
    for (let i = 0; i < seed.length; i += 1) {
      hash ^= seed.charCodeAt(i);
      hash = Math.imul(hash, 0x01000193) >>> 0;
    }
    hex += hash.toString(16).padStart(8, "0");
  }
  return hex.slice(0, 64);
}

/* ── the members: pictures and a summary ─────────────────────────────────── */

let crcTable: Uint32Array | null = null;

function crc32(bytes: Uint8Array): number {
  if (crcTable === null) {
    crcTable = new Uint32Array(256);
    for (let n = 0; n < 256; n += 1) {
      let c = n;
      for (let k = 0; k < 8; k += 1) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
      crcTable[n] = c >>> 0;
    }
  }
  let crc = 0xffffffff;
  for (const byte of bytes) crc = crcTable[(crc ^ byte) & 0xff]! ^ (crc >>> 8);
  return (crc ^ 0xffffffff) >>> 0;
}

/** A real PNG of two flat colours (sky over ground), stored uncompressed: a
 * zlib stream of one stored block, so no compressor is needed. */
function pngOf(width: number, height: number, hue: number): Uint8Array {
  const sky = rgbOf(hue, 0.55, 0.62);
  const ground = rgbOf(hue, 0.45, 0.34);
  const raw = new Uint8Array(height * (1 + width * 3));
  for (let y = 0; y < height; y += 1) {
    const colour = y < height * 0.6 ? sky : ground;
    const at = y * (1 + width * 3);
    for (let x = 0; x < width; x += 1) raw.set(colour, at + 1 + x * 3);
  }
  let a = 1;
  let b = 0;
  for (const byte of raw) {
    a = (a + byte) % 65521;
    b = (b + a) % 65521;
  }
  const len = raw.length;
  const idat = new Uint8Array(2 + 5 + len + 4);
  idat.set([0x78, 0x01, 0x01, len & 0xff, len >>> 8, ~len & 0xff, (~len >>> 8) & 0xff]);
  idat.set(raw, 7);
  writeU32(idat, 7 + len, ((b << 16) | a) >>> 0);
  const ihdr = new Uint8Array(13);
  writeU32(ihdr, 0, width);
  writeU32(ihdr, 4, height);
  ihdr.set([8, 2, 0, 0, 0], 8);
  const chunks = [chunk("IHDR", ihdr), chunk("IDAT", idat), chunk("IEND", new Uint8Array(0))];
  const out = new Uint8Array(8 + chunks.reduce((sum, each) => sum + each.length, 0));
  out.set([137, 80, 78, 71, 13, 10, 26, 10]);
  let offset = 8;
  for (const each of chunks) {
    out.set(each, offset);
    offset += each.length;
  }
  return out;
}

function chunk(type: string, data: Uint8Array): Uint8Array {
  const out = new Uint8Array(12 + data.length);
  writeU32(out, 0, data.length);
  for (let i = 0; i < 4; i += 1) out[4 + i] = type.charCodeAt(i);
  out.set(data, 8);
  writeU32(out, 8 + data.length, crc32(out.subarray(4, 8 + data.length)));
  return out;
}

function writeU32(bytes: Uint8Array, at: number, value: number): void {
  bytes[at] = (value >>> 24) & 0xff;
  bytes[at + 1] = (value >>> 16) & 0xff;
  bytes[at + 2] = (value >>> 8) & 0xff;
  bytes[at + 3] = value & 0xff;
}

function rgbOf(hue: number, saturation: number, lightness: number): [number, number, number] {
  const k = (n: number) => (n + hue / 30) % 12;
  const amount = saturation * Math.min(lightness, 1 - lightness);
  const channel = (n: number) => Math.round(255 * (lightness - amount * Math.max(-1, Math.min(k(n) - 3, 9 - k(n), 1))));
  return [channel(0), channel(8), channel(4)];
}

/** A picture's address: a tile drawn from its digest, inline, as the room's
 * own demo draws its pictures. */
function placeholderSvg(digest: string): string {
  const hue = (Number.parseInt(digest.slice(0, 2), 16) * 1.4).toFixed(0);
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 10"><rect width="16" height="10" fill="hsl(${hue} 55% 55%)"/><circle cx="11" cy="3.5" r="1.6" fill="hsl(${hue} 60% 85%)"/><path d="M0 10 6 4l4 4 2-2 4 4z" fill="hsl(${hue} 45% 35%)"/></svg>`;
}

/* ── the rows ────────────────────────────────────────────────────────────── */

interface DemoTurn {
  readonly key: string;
  readonly first: number;
  last: number;
  body: ConversationTurn | null;
  mark: TurnMark | null;
}

interface DemoSession {
  readonly id: string;
  readonly index: number;
  readonly rows: TimelineEntry[];
  readonly turns: DemoTurn[];
  /** The index of the newest turn that holds a recorded end, or -1. */
  lastEnded: number;
}

interface Member {
  readonly bytes: Uint8Array;
  readonly text: string | null;
}

function rowOf(session: DemoSession, body: TimelineBody, kind: GroupKind, group: string, at: number): TimelineEntry {
  const ordinal = session.rows.length + 1;
  const timelineId = `${session.id}-r${ordinal}`;
  const row: TimelineEntry = {
    timeline_id: timelineId, session_id: session.id, ordinal,
    group: { id: kind === "human_turn" ? timelineId : group, kind, derivation: "native" },
    response: null, block_index: null, native_id: null, parent_native_id: null, at, model: null, effort: null, body,
    parent_tool_native_id: null, usage: NO_USAGE, provenance: PROVENANCE,
  };
  session.rows.push(row);
  return row;
}

function toolBody(
  session: DemoSession,
  name: string,
  action: ToolAction,
  status: ToolStatus,
  mcp: string | null,
  attachments: readonly AttachmentRef[],
): TimelineBody {
  return {
    type: "tool_use",
    tool: {
      correlation: { key: `${session.id}-k${session.rows.length + 1}`, derivation: "native_id" },
      native: { id: null, namespace: mcp === null ? null : "mcp", name, provider: mcp },
      status: { value: status, basis: "native_state" },
      action,
      ...(attachments.length === 0 ? {} : { attachments: [...attachments] }),
      failure: status === "failed" ? { kind: "exit_non_zero", summary: "Exited with 1", diagnostic: null } : null,
      timing: null,
    },
  };
}

const readOf = (path: string): ToolAction => ({
  type: "file_read", targets: [{ resource: { type: "file", path, resolved: true }, range: null, media_kind: null }],
  outcome: { truncated: false },
});
const shellOf = (command: string, finished: boolean): ToolAction => ({
  type: "shell", command: { type: "inline", text: command }, cwd: null, timeout_ms: null, background: false,
  outcome: finished ? { exit_code: 0, signal: null, process_id: null } : null,
});
const editOf = (path: string): ToolAction => ({
  type: "file_change",
  changes: [{ operation: "update", path: { type: "file", path, resolved: true }, destination: null, diff: null, lines_added: 4, lines_removed: 2 }],
});
const searchOf = (query: string): ToolAction => ({
  type: "file_search", query, mode: "content", roots: [], filters: [],
  outcome: { match_count: 2, file_count: 2, paths: [], total_paths: 2 },
});
const noteOf = (subject: string): ToolAction => ({
  type: "external", provider: "notes", operation: "add", subject, fields: [], resources: [],
});
const sendOf = (count: number): ToolAction => ({
  type: "artifact", operation: "send", artifact_kind: "image", name: null,
  description: { type: "inline", text: count === 1 ? "The picture" : "The pictures" }, resources: [], media: null,
});
const askOf = (prompt: string): ToolAction => ({
  type: "question",
  questions: [{ id: "q1", prompt: { type: "inline", text: prompt }, header: null, allow_multiple: false, options: [
    { id: "a", label: "Yes", description: null }, { id: "b", label: "No", description: null },
  ] }],
  answers: [{ question_id: "q1", values: [{ type: "inline", text: "Yes" }] }],
});

/* ── a turn, read from its rows as the daemon reads it ───────────────────── */

function isOpener(row: TimelineEntry): boolean {
  return row.body.type === "user" || row.group.kind === "human_turn" || row.group.kind === "parent_invocation";
}

function attachmentsOf(row: TimelineEntry): readonly AttachmentRef[] {
  return row.body.type === "tool_use" ? row.body.tool.attachments ?? [] : [];
}

interface Digest {
  tools: number; mcp: Map<string, number>; kinds: Map<ToolActionKind, number>; thoughts: number; failed: number;
  running: number; firstAt: number | null; lastAt: number | null;
}

function emptyDigest(): Digest {
  return { tools: 0, mcp: new Map(), kinds: new Map(), thoughts: 0, failed: 0, running: 0, firstAt: null, lastAt: null };
}

function count(digest: Digest, row: TimelineEntry): void {
  if (row.at !== null) {
    digest.firstAt = digest.firstAt === null ? row.at : Math.min(digest.firstAt, row.at);
    digest.lastAt = digest.lastAt === null ? row.at : Math.max(digest.lastAt, row.at);
  }
  const body = row.body;
  if (body.type === "thinking") digest.thoughts += 1;
  if (body.type === "notice" && body.notice.type === "runtime_error") digest.failed += 1;
  if (body.type !== "tool_use") return;
  const tool = body.tool;
  digest.tools += 1;
  digest.kinds.set(tool.action.type, (digest.kinds.get(tool.action.type) ?? 0) + 1);
  if (tool.native.namespace === "mcp" && tool.native.provider !== null) {
    digest.mcp.set(tool.native.provider, (digest.mcp.get(tool.native.provider) ?? 0) + 1);
  }
  const status = tool.status.value;
  if (status === "failed" || status === "denied" || status === "timed_out") digest.failed += 1;
  if (status === "pending" || status === "running") digest.running += 1;
}

const mcpOf = (digest: Digest): McpCalls[] =>
  [...digest.mcp].sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)).map(([server, calls]) => ({ server, calls }));
const kindsOf = (digest: Digest): KindCount[] => [...digest.kinds].map(([kind, n]) => ({ kind, count: n }));

function runOf(rows: readonly TimelineEntry[]): TurnRun {
  const digest = emptyDigest();
  const media: TurnMedia[] = [];
  for (const row of rows) {
    count(digest, row);
    for (const attachment of attachmentsOf(row)) media.push({ timeline_id: row.timeline_id, attachment });
  }
  return {
    first_ordinal: rows[0]!.ordinal, last_ordinal: rows[rows.length - 1]!.ordinal,
    first_at: digest.firstAt, last_at: digest.lastAt, tools: digest.tools, mcp: mcpOf(digest), kinds: kindsOf(digest),
    thoughts: digest.thoughts, failed: digest.failed, running: digest.running,
    media: media.slice(-RUN_MEDIA_MAX), media_omitted: Math.max(0, media.length - RUN_MEDIA_MAX),
  };
}

function stateOf(session: DemoSession, index: number, end: TimelineEntry | null): ConversationTurn["outcome"] {
  if (end !== null && end.body.type === "notice" && end.body.notice.type === "turn_ended") {
    return { state: end.body.notice.outcome, reason: end.body.notice.reason, at: end.at };
  }
  const state: TurnState = index === session.turns.length - 1 ? "open" : session.lastEnded > index ? "cut_off" : "unknown";
  return { state, reason: null, at: null };
}

function bodyOf(session: DemoSession, index: number): ConversationTurn {
  const turn = session.turns[index]!;
  if (turn.body !== null) return turn.body;
  const rows = session.rows.slice(turn.first - 1, turn.last);
  const opener = rows[0]!;
  const prompt = isOpener(opener) ? opener : null;
  const parts: TurnPart[] = [];
  const digest = emptyDigest();
  let run: TimelineEntry[] = [];
  let end: TimelineEntry | null = null;
  const closeRun = () => {
    if (run.length > 0) parts.push({ kind: "run", run: runOf(run) });
    run = [];
  };
  for (const row of rows) {
    count(digest, row);
    if (row === prompt) continue;
    const body = row.body;
    if (body.type === "notice" && body.notice.type === "turn_ended") {
      end = row;
      continue;
    }
    const whole = body.type === "agent" ? "reply"
      : (body.type === "tool_use" && body.tool.action.type === "question")
        || (body.type === "notice" && body.notice.type === "permission_requested") ? "request"
      : body.type === "summary" && body.purpose === "compaction" ? "compaction"
      : null;
    if (whole === null) {
      run.push(row);
      continue;
    }
    closeRun();
    parts.push({ kind: whole, row });
  }
  closeRun();
  turn.body = {
    key: turn.key, session_id: session.id, first_ordinal: turn.first, last_ordinal: turn.last, prompt,
    parts: parts.slice(-PARTS_MAX), parts_omitted: Math.max(0, parts.length - PARTS_MAX),
    tools: digest.tools, mcp: mcpOf(digest), kinds: kindsOf(digest), thoughts: digest.thoughts, failed: digest.failed,
    running: digest.running, first_at: digest.firstAt, last_at: digest.lastAt, outcome: stateOf(session, index, end),
  };
  return turn.body;
}

/** At most 160 bytes of the prompt, cut on a character boundary. */
function previewOf(prompt: TimelineEntry | null): string | null {
  if (prompt === null || prompt.body.type !== "user" || prompt.body.text === null) return null;
  const text = prompt.body.text.type === "inline" ? prompt.body.text.text : prompt.body.text.preview;
  const encoder = new TextEncoder();
  let bytes = 0;
  let out = "";
  for (const char of text) {
    bytes += encoder.encode(char).length;
    if (bytes > PREVIEW_MAX_BYTES) break;
    out += char;
  }
  return out === "" ? null : out;
}

function markOf(session: DemoSession, index: number): TurnMark {
  const turn = session.turns[index]!;
  if (turn.mark !== null) return turn.mark;
  const body = bodyOf(session, index);
  let media = 0;
  for (const row of session.rows.slice(turn.first - 1, turn.last)) media += attachmentsOf(row).length;
  turn.mark = {
    key: turn.key, first_ordinal: turn.first, last_ordinal: turn.last, first_at: body.first_at, last_at: body.last_at,
    preview: previewOf(body.prompt), state: body.outcome.state, media,
  };
  return turn.mark;
}

/* ── the demo ────────────────────────────────────────────────────────────── */

function notFound(message: string): ApiRequestError {
  return new ApiRequestError(404, "not_found", message);
}

function badLimit(limit: number, most: number): ApiRequestError | null {
  return Number.isInteger(limit) && limit >= 1 && limit <= most
    ? null
    : new ApiRequestError(400, "bad_request", `limit must be between 1 and ${most}`);
}

interface Subscription {
  readonly sessionId: string;
  readonly handlers: TurnsSubscriptionHandlers;
  readonly limit: number;
  readonly outline: boolean;
  open: boolean;
}

export function createConversationDemo(o: ConversationDemoOptions = {}): ConversationDemo {
  const turnCount = Math.max(0, Math.floor(o.turns ?? 12));
  const sessionCount = Math.max(1, Math.floor(o.sessions ?? 1));
  const media = o.media ?? false;
  const live = o.live ?? false;
  const seed = o.seed ?? 1;
  const now = o.now ?? DEFAULT_NOW;
  const next = seeded(seed);
  const members = new Map<string, Member>();
  const sessions: DemoSession[] = Array.from({ length: sessionCount }, (_, index) => ({
    id: `c${index + 1}`, index, rows: [], turns: [], lastEnded: -1,
  }));
  const byId = new Map(sessions.map((session) => [session.id, session]));
  let generation = 1;
  let pictures = 0;
  let runs = 0;
  let appended = 0;

  const picture = (): AttachmentRef => {
    pictures += 1;
    const digest = digestOf(`conversation:${seed}:picture:${pictures}`);
    const [width, height] = pictures % 3 === 0 ? [20, 32] : [32, 20];
    const bytes = pngOf(width, height, Number.parseInt(digest.slice(0, 2), 16) * 1.4);
    members.set(digest, { bytes, text: null });
    const asset: AssetRef = { url: `/api/assets/${digest}.png`, digest, media_type: "image/png", byte_len: bytes.length };
    return {
      id: String(pictures), kind: "image", label: null, name: `picture-${pictures}.png`, media_type: "image/png",
      byte_len: bytes.length, source: { type: "asset", asset }, dimensions: { width, height }, message_ranges: [],
    };
  };

  const summary = (turn: number): TimelineBody => {
    const text = `The conversation so far, in short: ${pick(PROMPTS, next).toLowerCase()} It was done, and checked.`;
    const bytes = new TextEncoder().encode(text);
    const digest = digestOf(`conversation:${seed}:summary:${turn}`);
    members.set(digest, { bytes, text });
    const asset: AssetRef = { url: `/api/assets/${digest}.txt`, digest, media_type: "text/plain", byte_len: bytes.length };
    return { type: "summary", purpose: "compaction", text: { type: "member", asset, preview: text.slice(0, 48), byte_len: bytes.length } };
  };

  /**
   * One turn's rows from `at`; answers its span in ms. A turn is a prompt and
   * one of four shapes: a reply; a run, then a reply; a reply, a run and a
   * second reply; a run, a question, then a reply. Now and then a compaction
   * opens it. Most turns finish; some fail (no reply, the end says why), some
   * are stopped (no reply), and a few record no end (cut off). The chain's
   * newest turn always records an end, unless it is left at work (`open`).
   */
  const writeTurn = (session: DemoSession, turn: number, at: number, prompt: string, open: boolean, newest: boolean): number => {
    const first = session.rows.length + 1;
    const group = `${session.id}-g${session.turns.length + 1}`;
    let clock = at;
    const tick = () => (clock += 15_000 + Math.floor(next() * 45_000));
    rowOf(session, { type: "user", text: { type: "inline", text: prompt }, attachments: [] }, "human_turn", group, at);
    if (turn % 11 === 7) rowOf(session, summary(turn), "system_cycle", group, tick());
    const tool = (name: string, action: ToolAction, status: ToolStatus = "succeeded", mcp: string | null = null, attachments: readonly AttachmentRef[] = []) =>
      rowOf(session, toolBody(session, name, action, status, mcp, attachments), "agent_cycle", group, tick());
    const runRows = (failing: boolean) => {
      for (let i = Math.floor(next() * 3); i > 0; i -= 1) {
        rowOf(session, { type: "thinking", text: { type: "inline", text: pick(THOUGHTS, next) } }, "agent_cycle", group, tick());
      }
      for (let i = 1 + Math.floor(next() * 6); i > 0; i -= 1) {
        const roll = next();
        if (roll < 0.3) tool("Read", readOf(pick(FILES, next)));
        else if (roll < 0.55) tool("Bash", shellOf(pick(COMMANDS, next), true), failing && i === 1 ? "failed" : "succeeded");
        else if (roll < 0.75) tool("Edit", editOf(pick(FILES, next)));
        else if (roll < 0.9) tool("Grep", searchOf("oldName"));
        else tool("mcp__notes__add", noteOf("a note"), "succeeded", "notes");
      }
      // Pictures by a fixed rhythm, so both draws appear early whatever the
      // seed: one picture on every third run, several on every fifth.
      runs += 1;
      const shown = !media ? 0 : runs % 5 === 2 ? 2 + (runs % 3) : runs % 3 === 1 ? 1 : 0;
      if (shown > 0) tool("SendFile", sendOf(shown), "succeeded", null, Array.from({ length: shown }, picture));
    };
    if (open) {
      runRows(false);
      tool("Bash", shellOf(pick(COMMANDS, next), false), "running");
    } else {
      const shape = next();
      const ending = next();
      const outcome = ending < 0.86 || newest ? "finished" : ending < 0.92 ? "failed" : ending < 0.96 ? "stopped" : null;
      const reply = (last: boolean) => {
        if (last && (outcome === "failed" || outcome === "stopped")) return;
        rowOf(session, { type: "agent", text: { type: "inline", text: pick(REPLIES, next) }, attachments: [], citations: [] }, "agent_cycle", group, tick());
      };
      if (shape < 0.25) reply(true);
      else if (shape < 0.65) { runRows(next() < 0.15); reply(true); }
      else if (shape < 0.85) { reply(false); runRows(false); reply(true); }
      else { runRows(false); tool("AskUserQuestion", askOf("Should the old file stay?")); reply(true); }
      if (outcome !== null) {
        const reason = outcome === "failed" ? FAILURE : null;
        rowOf(session, { type: "notice", notice: { type: "turn_ended", outcome, reason } }, "system_cycle", group, tick());
        session.lastEnded = session.turns.length;
      }
    }
    session.turns.push({ key: `${session.id}-r${first}`, first, last: session.rows.length, body: null, mark: null });
    return clock - at;
  };

  // The chain: turns shared out over the sessions, written forward from 0,
  // then moved so the newest turn begins at `now`.
  const starts: number[] = [];
  let clock = 0;
  let written = 0;
  for (const session of sessions) {
    const share = Math.floor(((session.index + 1) * turnCount) / sessionCount) - Math.floor((session.index * turnCount) / sessionCount);
    if (session.index > 0) clock += HOUR + Math.floor(next() * 2 * HOUR);
    for (let i = 0; i < share; i += 1) {
      written += 1;
      const isNewest = written === turnCount;
      starts.push(clock);
      clock += writeTurn(session, written, clock, pick(PROMPTS, next), live && isNewest, isNewest);
      clock += next() < 0.08 ? 14 * HOUR + Math.floor(next() * 26 * HOUR) : 2 * MINUTE + Math.floor(next() * 38 * MINUTE);
    }
  }
  const shift = now - (starts[starts.length - 1] ?? 0);
  for (const session of sessions) {
    for (const [index, row] of session.rows.entries()) session.rows[index] = { ...row, at: row.at === null ? null : row.at + shift };
  }

  const subscriptions = new Set<Subscription>();
  const watermarkOf = (session: DemoSession) => `${generation}.${session.index + 1}`;
  const sessionOf = (sessionId: string): DemoSession => {
    const session = byId.get(sessionId);
    if (session === undefined) throw notFound(`No session ${sessionId} in this conversation`);
    return session;
  };
  const outlineOf = (session: DemoSession): TurnOutline => ({
    session_id: session.id, watermark: watermarkOf(session), withheld: false,
    turns: session.turns.map((_, index) => markOf(session, index)),
  });
  const newest = (session: DemoSession, limit: number): ConversationTurn[] => {
    const from = Math.max(0, session.turns.length - limit);
    return session.turns.slice(from).map((_, i) => bodyOf(session, from + i));
  };
  const snapshot = (subscription: Subscription): void => {
    const session = byId.get(subscription.sessionId);
    if (session === undefined || !subscription.open) return;
    subscription.handlers.onSnapshot?.({
      turns: newest(session, subscription.limit), outline: subscription.outline ? outlineOf(session) : null,
      watermark: watermarkOf(session), moreBefore: session.turns.length > subscription.limit, withheld: false,
    });
  };

  const client: ConversationSessionClient = {
    subscribeTurns(sessionId, handlers, options) {
      const subscription: Subscription = {
        sessionId, handlers, limit: Math.max(1, Math.min(100, Math.floor(options?.limit ?? 20))),
        outline: options?.outline ?? false, open: true,
      };
      queueMicrotask(() => {
        if (!subscription.open) return;
        if (!byId.has(sessionId)) {
          handlers.onError?.({ code: "not_found", message: `No session ${sessionId} in this conversation` });
          return;
        }
        subscriptions.add(subscription);
        handlers.onStatus?.("live");
        snapshot(subscription);
      });
      return {
        close() {
          subscription.open = false;
          subscriptions.delete(subscription);
        },
      };
    },
    async turnOutline(sessionId, signal) {
      signal?.throwIfAborted();
      return outlineOf(sessionOf(sessionId));
    },
    async turns(sessionId, options, signal) {
      signal?.throwIfAborted();
      const session = sessionOf(sessionId);
      const limit = options?.limit ?? 20;
      const refused = badLimit(limit, 100);
      if (refused !== null) throw refused;
      if (options?.watermark !== undefined && options.watermark !== watermarkOf(session)) {
        throw new CursorExpiredError("The session was read again since that page: read it from the newest");
      }
      const before = options?.before ?? Number.POSITIVE_INFINITY;
      const since = options?.since ?? Number.NEGATIVE_INFINITY;
      const within: number[] = [];
      for (const [index, turn] of session.turns.entries()) if (turn.first < before && turn.first >= since) within.push(index);
      const shown = within.slice(-limit);
      return {
        session_id: session.id, watermark: watermarkOf(session), withheld: false,
        turns: shown.map((index) => bodyOf(session, index)), more_before: within.length > shown.length,
      } satisfies TurnPage;
    },
    async turnRows(sessionId, key, options, signal) {
      signal?.throwIfAborted();
      const session = sessionOf(sessionId);
      const turn = session.turns.find((each) => each.key === key);
      if (turn === undefined) throw notFound(`No turn ${key} in session ${sessionId}`);
      const limit = options?.limit ?? 200;
      const refused = badLimit(limit, 1000);
      if (refused !== null) throw refused;
      const low = Math.max(turn.first, options?.first ?? turn.first);
      let high = Math.min(turn.last, options?.last ?? turn.last);
      if (options?.cursor !== undefined) {
        const [mark, before] = options.cursor.split("|");
        const below = Number(before);
        if (before === undefined || !Number.isInteger(below)) throw new ApiRequestError(400, "bad_request", "That cursor is not one this conversation gave");
        if (mark !== watermarkOf(session)) throw new CursorExpiredError("The session was read again since that page: read it from the newest");
        high = Math.min(high, below - 1);
      }
      const rows = low > high ? [] : session.rows.slice(low - 1, high);
      const entries = rows.slice(-limit);
      const more = entries.length < rows.length;
      return {
        entries, watermark: watermarkOf(session), cursor: more ? `${watermarkOf(session)}|${entries[0]!.ordinal}` : null,
      } satisfies TimelinePage;
    },
    async readAsset(asset, signal) {
      signal?.throwIfAborted();
      const member = members.get(asset.digest);
      if (member === undefined) throw notFound("This conversation holds no such member");
      return member.bytes.slice();
    },
    async readTextAsset(asset, signal) {
      signal?.throwIfAborted();
      const member = members.get(asset.digest);
      if (member === undefined) throw notFound("This conversation holds no such member");
      return member.text ?? new TextDecoder().decode(member.bytes);
    },
  };
  // A client over a daemon with no turn reads: the parts' two reads, nothing else.
  const withoutTurns = { readAsset: client.readAsset, readTextAsset: client.readTextAsset } as unknown as ConversationSessionClient;

  let unsupported = false;
  const leases = new Map<string, number>();
  const sessionPort: ConversationSessionPort = {
    open(sessionId) {
      leases.set(sessionId, (leases.get(sessionId) ?? 0) + 1);
      return unsupported ? withoutTurns : client;
    },
    close(sessionId) {
      const held = leases.get(sessionId) ?? 0;
      if (held === 0) throw new Error(`The demo's port closed ${sessionId}, which it had not opened`);
      if (held === 1) leases.delete(sessionId);
      else leases.set(sessionId, held - 1);
    },
  };

  const assets: AssetSource = {
    imageAssetUrl: (asset) => `data:image/svg+xml,${encodeURIComponent(placeholderSvg(asset.digest))}`,
    attachmentAssetUrl: (asset) => asset.url,
  };

  return {
    sessionPort,
    assets,
    chain: sessions.map((session) => session.id),
    append(text) {
      const session = sessions[sessions.length - 1]!;
      appended += 1;
      const before = session.turns.length - 1;
      // The turns whose state an end may change: every one after the last
      // recorded end (unknown, or open), and the turn before the new one.
      const from = Math.max(0, Math.min(before, session.lastEnded + 1));
      const last = session.rows[session.rows.length - 1];
      let at = (last?.at ?? now) + MINUTE;
      // The newest turn ends, if it was still at work: its running tool
      // finishes, it answers if it had not, and its end is recorded.
      if (before >= 0 && session.lastEnded < before) {
        const turn = session.turns[before]!;
        const group = session.rows[turn.last - 1]!.group.id;
        for (let ordinal = turn.first; ordinal <= turn.last; ordinal += 1) {
          const row = session.rows[ordinal - 1]!;
          if (row.body.type === "tool_use" && row.body.tool.status.value === "running") {
            session.rows[ordinal - 1] = { ...row, body: { ...row.body, tool: { ...row.body.tool, status: { value: "succeeded", basis: "native_state" } } } };
          }
        }
        const rows = session.rows.slice(turn.first - 1, turn.last);
        if (!rows.some((row) => row.body.type === "agent")) {
          rowOf(session, { type: "agent", text: { type: "inline", text: REPLIES[(seed + appended) % REPLIES.length]! }, attachments: [], citations: [] }, "agent_cycle", group, at);
          at += 20_000;
        }
        rowOf(session, { type: "notice", notice: { type: "turn_ended", outcome: "finished", reason: null } }, "system_cycle", group, at);
        at += MINUTE;
        turn.last = session.rows.length;
        session.lastEnded = before;
      }
      // The new turn: the person's words and a reply, left open while live.
      const first = session.rows.length + 1;
      const group = `${session.id}-g${session.turns.length + 1}`;
      rowOf(session, { type: "user", text: { type: "inline", text }, attachments: [] }, "human_turn", group, at);
      rowOf(session, { type: "agent", text: { type: "inline", text: REPLIES[(seed + appended + 3) % REPLIES.length]! }, attachments: [], citations: [] }, "agent_cycle", group, at + 20_000);
      if (!live) rowOf(session, { type: "notice", notice: { type: "turn_ended", outcome: "finished", reason: null } }, "system_cycle", group, at + 25_000);
      session.turns.push({ key: `${session.id}-r${first}`, first, last: session.rows.length, body: null, mark: null });
      if (!live) session.lastEnded = session.turns.length - 1;
      // An arriving opener changes the turn before it and the new one, oldest
      // first, one frame each.
      const told: ConversationTurn[] = [];
      for (let index = from; index < session.turns.length; index += 1) {
        session.turns[index]!.body = null;
        session.turns[index]!.mark = null;
        told.push(bodyOf(session, index));
      }
      for (const subscription of [...subscriptions]) {
        if (subscription.sessionId !== session.id || !subscription.open) continue;
        for (const turn of told) subscription.handlers.onTurn?.(turn);
      }
    },
    reset() {
      generation += 1;
      for (const subscription of [...subscriptions]) {
        if (!subscription.open) continue;
        subscription.handlers.onReset?.();
        subscription.handlers.onStatus?.("resyncing");
        snapshot(subscription);
        subscription.handlers.onStatus?.("live");
      }
    },
    unsupported() {
      unsupported = true;
    },
  };
}
