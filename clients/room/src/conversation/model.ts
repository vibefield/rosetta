// Where every row of a conversation stands, and the reader rules its turns are
// read by. Pure: no React, no IO, no clock. The view draws exactly the order
// `conversationRowsOf` gives, and another client that draws the same
// conversation follows the same rules, so the two never disagree about where a
// day begins, where a host's item stands or which row the agent's lead sits on.
import type { TurnPart, TurnState } from "@vibefield/rosetta-protocol";
import type { ConversationHostItem } from "./ports";

/* ── the rows ────────────────────────────────────────────────────────────── */

/**
 * One row of the view, by key: a session's boundary (`b:<sid>`), a day
 * (`d:<sid>:<turnKey>`, before the turn it opens), a turn (`t:<sid>:<turnKey>`),
 * a host's item (`i:<item.key>`) or the tail (`tail`). A day row's time is its
 * turn's own `first_at`, which is never null for a turn that opens a day.
 */
export interface ConversationRowRef { kind: "boundary" | "day" | "turn" | "item" | "tail"; key: string;
  sessionId?: string; turnKey?: string; itemKey?: string }

/** What the rows are made from: the chain's outlines (or any list of each
 * session's turn keys and first times), never a turn's body, so the list's
 * length is known before a body is read. */
export interface ConversationRowsInput {
  sessions: readonly { sessionId: string; turns: readonly { key: string; first_at: number | null }[] }[];   // oldest first
  items: readonly ConversationHostItem[];
  dayOf(at: number): string;                          // a calendar-day key in the reader's zone
  tail: boolean;
}

/**
 * The view's rows, in the order it draws them.
 *
 * - Each session of the chain opens with its boundary row.
 * - Each turn is its turn row, after a day row when the calendar day of its
 *   time differs from the turn's before it in the chain. The chain's first
 *   turn has a day row, since no turn before it shares its day.
 * - A turn whose `first_at` is null takes the time of the turn before it; a
 *   turn with no time and none before it has no day row.
 * - A host's item stands after the last turn of the chain whose time is at or
 *   before the item's `at`. An item earlier than every turn (or when no turn
 *   has a time) stands after the first boundary; with no session at all, at
 *   the top. Items that stand after the same row are in time order, and items
 *   of the same time keep the host's order.
 * - The tail, when asked, is last.
 */
export function conversationRowsOf(input: ConversationRowsInput): readonly ConversationRowRef[] {
  const turns: { sessionId: string; key: string; at: number | null }[] = [];
  let before: number | null = null;
  for (const session of input.sessions) {
    for (const turn of session.turns) {
      const at: number | null = turn.first_at ?? before;
      turns.push({ sessionId: session.sessionId, key: turn.key, at });
      before = at;
    }
  }
  const placed = itemsByTurn(turns, input.items);
  const rows: ConversationRowRef[] = [];
  const item = (each: ConversationHostItem): ConversationRowRef => ({ kind: "item", key: `i:${each.key}`, itemKey: each.key });
  let index = 0;
  let day: string | null = null;
  for (const [s, session] of input.sessions.entries()) {
    const sessionId = session.sessionId;
    rows.push({ kind: "boundary", key: `b:${sessionId}`, sessionId });
    if (s === 0) for (const each of placed[0]!) rows.push(item(each));
    for (const turn of session.turns) {
      const at = turns[index]!.at;
      if (at !== null) {
        const here = input.dayOf(at);
        if (here !== day) rows.push({ kind: "day", key: `d:${sessionId}:${turn.key}`, sessionId, turnKey: turn.key });
        day = here;
      }
      rows.push({ kind: "turn", key: `t:${sessionId}:${turn.key}`, sessionId, turnKey: turn.key });
      index += 1;
      for (const each of placed[index]!) rows.push(item(each));
    }
  }
  if (input.sessions.length === 0) for (const each of placed[0]!) rows.push(item(each));
  if (input.tail) rows.push({ kind: "tail", key: "tail" });
  return rows;
}

/** Rows `conversationRowsAfter` made, and the time the next ones grow from. */
export interface ConversationRowsMade {
  readonly input: ConversationRowsInput;
  readonly rows: readonly ConversationRowRef[];
  /** The time the chain's last turn stands at (its own, or the one it took
   * from a turn before it); null when no turn has a time. */
  readonly lastAt: number | null;
}

/**
 * `conversationRowsOf(input)`: the same rows in the same order, made from the
 * rows of the input before it when the new one only adds turns at the end of
 * the chain's last session (a turn heard live). The rows before stay as they
 * were and only the new turns' rows are made, so an arriving turn costs at
 * 5,000 turns what it costs at 200. Anything else (a session reached or
 * dropped, a turn's key or time changed, other items, the tail asked or not)
 * makes them whole.
 *
 * The kept rows stay right because of the host's items alone could anything
 * before the new turns move: an item stands after the last turn at or before
 * it, so new turns at or after the last turn's time move only the items that
 * stood after that last turn, and those are placed again among the new turns.
 * A new turn earlier than it makes the rows whole.
 */
export function conversationRowsAfter(previous: ConversationRowsMade | null, input: ConversationRowsInput): ConversationRowsMade {
  const grown = previous === null ? null : grownTurns(previous, input);
  if (previous === null || grown === null) {
    let lastAt: number | null = null;
    for (const session of input.sessions) for (const turn of session.turns) lastAt = turn.first_at ?? lastAt;
    return { input, rows: conversationRowsOf(input), lastAt };
  }
  const session = input.sessions[input.sessions.length - 1]!;
  const added = session.turns.slice(session.turns.length - grown);
  const ats: (number | null)[] = [];
  let before = previous.lastAt;
  for (const turn of added) {
    before = turn.first_at ?? before;
    ats.push(before);
  }
  const lastAt = previous.lastAt;
  if (input.items.length > 0 && (lastAt === null || ats.some((at) => at === null || at < lastAt))) {
    return conversationRowsAfter(null, input);
  }
  // The rows after the last turn row before: the items that stood after it,
  // then the tail.
  const rows = previous.rows.slice();
  if (input.tail) rows.pop();
  let cut = rows.length;
  while (cut > 0 && rows[cut - 1]!.kind === "item") cut -= 1;
  const moved = cut === rows.length ? [] : rows.splice(cut).map((row) => row.itemKey!);
  const itemOf = moved.length === 0 ? null : new Map(input.items.map((each) => [each.key, each]));
  const placed = itemsByTurn(ats.map((at) => ({ at })), moved.map((key) => itemOf!.get(key)!));
  const item = (each: ConversationHostItem): ConversationRowRef => ({ kind: "item", key: `i:${each.key}`, itemKey: each.key });
  for (const each of placed[0]!) rows.push(item(each));
  const sessionId = session.sessionId;
  let day = lastAt === null ? null : input.dayOf(lastAt);
  for (const [i, turn] of added.entries()) {
    const at = ats[i]!;
    if (at !== null) {
      const here = input.dayOf(at);
      if (here !== day) rows.push({ kind: "day", key: `d:${sessionId}:${turn.key}`, sessionId, turnKey: turn.key });
      day = here;
    }
    rows.push({ kind: "turn", key: `t:${sessionId}:${turn.key}`, sessionId, turnKey: turn.key });
    for (const each of placed[i + 1]!) rows.push(item(each));
  }
  if (input.tail) rows.push({ kind: "tail", key: "tail" });
  return { input, rows, lastAt: ats[ats.length - 1] ?? null };
}

type TurnTimes = readonly { key: string; first_at: number | null }[];

/** How many turns `input` adds at the end of the chain's last session to the
 * input `previous` was made from, all else as it was; null when anything else
 * changed, or the last session had no turn. */
function grownTurns(previous: ConversationRowsMade, input: ConversationRowsInput): number | null {
  const was = previous.input;
  if (input.items !== was.items || input.dayOf !== was.dayOf || input.tail !== was.tail) return null;
  const count = input.sessions.length;
  if (count === 0 || count !== was.sessions.length) return null;
  for (let s = 0; s < count; s += 1) {
    const now = input.sessions[s]!;
    const then = was.sessions[s]!;
    if (now === then) {
      if (s === count - 1) return null;
      continue;
    }
    if (now.sessionId !== then.sessionId) return null;
    if (s < count - 1 && (now.turns.length !== then.turns.length || !samePrefix(now.turns, then.turns))) return null;
  }
  const now = input.sessions[count - 1]!.turns;
  const then = was.sessions[count - 1]!.turns;
  if (then.length === 0 || now.length <= then.length || !samePrefix(now, then)) return null;
  return now.length - then.length;
}

/** `now` begins with `then`'s turns: the same keys and times. */
function samePrefix(now: TurnTimes, then: TurnTimes): boolean {
  if (now === then) return true;
  for (let i = 0; i < then.length; i += 1) {
    const a = now[i]!;
    const b = then[i]!;
    if (a !== b && (a.key !== b.key || a.first_at !== b.first_at)) return false;
  }
  return true;
}

/**
 * The host's items grouped by the row they stand after: slot 0 is before
 * every turn, slot i + 1 after the chain's i-th turn. The last turn at or
 * before an item is found by halving over the turns' suffix minimum, which is
 * never decreasing, so the answer holds whether or not the times are in order.
 * The items are taken in time order (a stable sort: the same time keeps the
 * host's order), so each slot is in time order too.
 */
function itemsByTurn(
  turns: readonly { at: number | null }[],
  items: readonly ConversationHostItem[],
): ConversationHostItem[][] {
  const slots: ConversationHostItem[][] = Array.from({ length: turns.length + 1 }, () => []);
  if (items.length === 0) return slots;
  const suffixMin = new Array<number>(turns.length);
  let least = Number.POSITIVE_INFINITY;
  for (let i = turns.length - 1; i >= 0; i -= 1) {
    const at = turns[i]!.at;
    if (at !== null && at < least) least = at;
    suffixMin[i] = least;
  }
  for (const item of [...items].sort((a, b) => a.at - b.at)) {
    // The largest i whose suffix minimum is at or before the item: that turn's
    // own time is, and no later turn's is.
    let low = 0;
    let high = turns.length;
    while (low < high) {
      const mid = (low + high) >>> 1;
      if (suffixMin[mid]! <= item.at) low = mid + 1;
      else high = mid;
    }
    slots[low]!.push(item);
  }
  return slots;
}

/* ── the agent's lead ────────────────────────────────────────────────────── */

/** Whose a part of a row is: the agent's, the person's, or no one's. */
export type ConversationSide = "agent" | "person" | "none";

/** The side a row opens on and the side it ends on. A turn opens on its
 * prompt's side (the person's; the agent's when it has no prompt) and ends on
 * its parts'; an item is its own `side` at both ends; a day, a boundary or a
 * row with nothing in it is `none`. */
export interface ConversationRowSides { readonly first: ConversationSide; readonly last: ConversationSide }

/**
 * The keys of the rows on which the agent's lead draws: once per run of the
 * agent's rows. A row that opens on the agent's side draws it when the row
 * before it did not end there (a day row, a boundary, a person's item or a
 * prompt breaks the run). A row that opens on another side and ends on the
 * agent's (a turn with a prompt and an answer) draws it inside, on its first
 * part after the prompt.
 */
export function conversationLeads(
  rows: readonly ConversationRowRef[],
  sideOf: (row: ConversationRowRef) => ConversationRowSides,
): ReadonlySet<string> {
  const leads = new Set<string>();
  let before: ConversationSide = "none";
  for (const row of rows) {
    const { first, last } = sideOf(row);
    if (first === "agent" ? before !== "agent" : last === "agent") leads.add(row.key);
    before = last;
  }
  return leads;
}

/* ── a row's height before it is measured ────────────────────────────────── */

/** The estimate's figures, in px: a turn grows with its prompt's preview. */
export const ROW_ESTIMATE = Object.freeze({ turn: 48, perPreviewByte: 0.35, day: 28, boundary: 28, item: 48, tail: 48 });

/** A row's height before it was measured: 48 + 0.35 × the preview's length
 * for a turn, 28 for a day or a boundary, 48 for a host's item or the tail. A
 * height the view has measured wins over this. */
export function estimateRowHeight(row: ConversationRowRef, previewBytes: number): number {
  switch (row.kind) {
    case "turn":
      return Math.round(ROW_ESTIMATE.turn + ROW_ESTIMATE.perPreviewByte * Math.max(0, previewBytes));
    case "day":
      return ROW_ESTIMATE.day;
    case "boundary":
      return ROW_ESTIMATE.boundary;
    case "item":
      return ROW_ESTIMATE.item;
    case "tail":
      return ROW_ESTIMATE.tail;
  }
}

/* ── the reader's rules ──────────────────────────────────────────────────── */

const TURN_STATES = { finished: true, failed: true, stopped: true, cut_off: true, open: true, unknown: true } satisfies
  Record<TurnState, true>;

/** A turn's state as this build reads it: a state it does not know is `unknown`. */
export function turnStateOf(state: string): TurnState {
  return Object.hasOwn(TURN_STATES, state) ? (state as TurnState) : "unknown";
}

const PART_KINDS = { reply: true, request: true, compaction: true, run: true } satisfies Record<TurnPart["kind"], true>;

function isKnownPart(part: TurnPart): boolean {
  return typeof part === "object" && part !== null && Object.hasOwn(PART_KINDS, (part as { kind?: unknown }).kind as string);
}

/** A turn's parts less those whose `kind` this build does not know. The same
 * array when every part is known, so a drawing memoised on it stays put. */
export function knownParts(parts: readonly TurnPart[]): readonly TurnPart[] {
  return parts.every(isKnownPart) ? parts : parts.filter(isKnownPart);
}
