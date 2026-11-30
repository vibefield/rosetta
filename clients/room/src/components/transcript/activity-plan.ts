// §04B — group the rendered chronology, after native ownership/deduplication.
// Machine turn boundaries and response metadata are not conversation boundaries.
import type { TimelineEntry } from "@vibefield/rosetta-protocol";
import type { LedgerLine } from "../../lib/transcript/ledger";
import { runSummary } from "../../lib/transcript/ledger";
import type { Prompt, ResponseHead, Segment } from "../../lib/transcript/turns";
import { drawsNoMarker } from "../../lib/transcript/turns";
import { collaborationStamp } from "../../lib/transcript/collaboration";
import { noticeText } from "../../lib/transcript/vocabulary";
import type { PlannedSitting } from "./document-plan";

export type ActivityItem =
  | { readonly kind: "tool"; readonly key: string; readonly line: LedgerLine }
  | { readonly kind: "prompt"; readonly key: string; readonly prompt: Prompt }
  | Exclude<Segment, { kind: "ledger" | "prose" }>;

export type ReadingBlock =
  | { readonly kind: "prompt"; readonly key: string; readonly prompts: readonly Prompt[]; readonly at: number | null }
  | { readonly kind: "reply"; readonly key: string; readonly segment: Extract<Segment, { kind: "prose" }>; readonly head: ResponseHead | null; readonly at: number | null }
  | { readonly kind: "activity"; readonly key: string; readonly items: readonly ActivityItem[]; readonly rows: readonly TimelineEntry[]; readonly partial: boolean; readonly at: number | null }
  | { readonly kind: "request"; readonly key: string; readonly item: ActivityItem; readonly at: number | null }
  | { readonly kind: "gap"; readonly key: string; readonly count: number; readonly at: number | null }
  | { readonly kind: "watermark"; readonly key: string; readonly at: number | null };

export interface ReadingSitting {
  /** React identity is separate from the canonical day-navigation anchor. */
  readonly renderKey?: string;
  readonly sitting: PlannedSitting["sitting"];
  readonly blocks: readonly ReadingBlock[];
}

export function activityRows(item: ActivityItem): readonly TimelineEntry[] {
  if (item.kind === "tool") return item.line.rows;
  if (item.kind === "prompt") return item.prompt.rows;
  return item.kind === "compaction" ? item.rows : [item.row];
}

export function activityRowKey(row: TimelineEntry): string {
  return `${row.session_id}:${row.timeline_id}`;
}

function eventAt(row: TimelineEntry): number | null {
  return row.body.type === "collaboration" ? collaborationStamp(row).at : row.at;
}

/** A missing stretch with no drawn row after it: its rows' count, and the first
 * row past the stretch (the block's key and time). */
export interface TrailingGap {
  readonly count: number;
  readonly row: TimelineEntry;
}

export interface ActivityCuts {
  readonly gaps: ReadonlyMap<string, number>;
  readonly watermarkId: string | null;
  readonly cutBefore: ReadonlySet<string>;
  readonly trailingGap: TrailingGap | null;
}

/** The last cuts made over each rows array (2026-11-29, the reader's arrival
 * cost): the column and its document both cut the same rows at the same
 * watermark, and the second is handed the first's. */
const madeCuts = new WeakMap<readonly TimelineEntry[], {
  readonly watermark: number | null;
  /** What the arrays held then: a caller may grow its own array after a call. */
  readonly rows: readonly TimelineEntry[];
  readonly displayedRows: readonly TimelineEntry[] | null;
  readonly cuts: ActivityCuts;
}>();

const sameEntries = (a: readonly TimelineEntry[], b: readonly TimelineEntry[]) =>
  a.length === b.length && a.every((row, index) => row === b[index]);

/** Tool lines must already have been cut at these boundaries before coalescing. */
export function activityCuts(rows: readonly TimelineEntry[], watermark: number | null, displayedRows: readonly TimelineEntry[] = rows): ActivityCuts {
  const held = madeCuts.get(rows);
  const displayed = displayedRows === rows ? null : displayedRows;
  if (held !== undefined && held.watermark === watermark && sameEntries(held.rows, rows) &&
    (held.displayedRows === null ? displayed === null : displayed !== null && sameEntries(held.displayedRows, displayed))) {
    return held.cuts;
  }
  const cuts = displayed === null ? foldedCuts(rows, watermark) : cutsOf(rows, watermark, displayedRows);
  madeCuts.set(rows, { watermark, rows: rows.slice(), displayedRows: displayed === null ? null : displayed.slice(), cuts });
  return cuts;
}

function cutsOf(rows: readonly TimelineEntry[], watermark: number | null, displayedRows: readonly TimelineEntry[]): ActivityCuts {
  const gaps = new Map<string, number>();
  const previous = new Map<string, number>();
  let watermarkId: string | null = null;
  for (const row of rows) {
    const ordinal = previous.get(row.session_id);
    if (ordinal !== undefined && row.ordinal > ordinal + 1) gaps.set(row.timeline_id, row.ordinal - ordinal - 1);
    previous.set(row.session_id, row.ordinal);
    if (watermarkId === null && watermark !== null && row.ordinal > watermark) watermarkId = row.timeline_id;
  }
  // A delivery copy may be removed by ownership reconciliation, and a turn that
  // finished is drawn as nothing (`drawsNoMarker`). Keep the paging boundary and
  // the live line of either before the next drawn source event, never discard them.
  // A gap with no drawn row after it trails the document (`activityPlan` draws it
  // after the last turn); the live line waits for the next drawn row to arrive.
  const displayed = displayedRows === rows ? null : new Set(displayedRows.map(row => row.timeline_id));
  let next: string | null = null;
  let trailingCount = 0;
  let trailingRow: TimelineEntry | null = null;
  // i walks rows from its last index down to 0.
  const rowAt = (index: number): TimelineEntry => rows[index]!;
  for (let i = rows.length - 1; i >= 0; i -= 1) {
    const row = rowAt(i);
    const id = row.timeline_id;
    if ((displayed === null || displayed.has(id)) && !drawsNoMarker(row)) { next = id; continue; }
    const gap = gaps.get(id);
    if (gap !== undefined) {
      gaps.delete(id);
      if (next !== null) gaps.set(next, (gaps.get(next) ?? 0) + gap);
      else { trailingCount += gap; trailingRow = row; }
    }
    if (watermarkId === id) watermarkId = next;
  }
  return {
    gaps, watermarkId, trailingGap: trailingRow === null ? null : { count: trailingCount, row: trailingRow },
    cutBefore: new Set([...gaps.keys(), ...(watermarkId === null ? [] : [watermarkId])]),
  };
}

/** One reading of a conversation's cuts with every row drawn but a finished end, and the state it ended in. */
interface CutsFold {
  /** A copy: a caller may grow its own array after a call. */
  readonly rows: readonly TimelineEntry[];
  readonly watermark: number | null;
  /** Each session's last ordinal, and every stretch missing before a row, as the rows were read in order. */
  readonly previous: ReadonlyMap<string, number>;
  readonly missing: ReadonlyMap<string, number>;
  /** The first row past the watermark, as read in order, and its index. */
  readonly watermarkRow: { readonly id: string; readonly index: number } | null;
  /** The last row drawn (-1 for none), and the cuts on the rows up to it. */
  readonly lastDrawn: number;
  readonly gaps: ReadonlyMap<string, number>;
  /** The live line, when the first row past the watermark is at or before the last row drawn. */
  readonly watermarkId: string | null;
}

/** The last reading of each conversation's cuts, by its first row (2026-11-29, the reader's arrival cost). */
const cutFolds = new WeakMap<TimelineEntry, CutsFold>();

/**
 * `cutsOf` with every row drawn but a finished end, resumed. A gap and the
 * live line are carried only forward, to the next drawn row, so the cuts on
 * the rows up to the last one drawn are the same when rows arrive after them.
 * Rows that extend the rows read before, under the same watermark, resume the
 * forward pass where it ended and run the backward pass down to that last
 * drawn row: one arriving row reads itself and the finished ends just before
 * it, not the document (2026-11-29, the reader's arrival cost).
 */
function foldedCuts(rows: readonly TimelineEntry[], watermark: number | null): ActivityCuts {
  const head = rows[0];
  const held = head === undefined ? undefined : cutFolds.get(head);
  const resumes = held !== undefined && held.watermark === watermark && held.rows.length <= rows.length &&
    held.rows.every((row, index) => row === rows[index]);
  const previous = new Map(resumes ? held.previous : []);
  const missing = new Map(resumes ? held.missing : []);
  let watermarkRow = resumes ? held.watermarkRow : null;
  for (let index = resumes ? held.rows.length : 0; index < rows.length; index += 1) {
    const row = rows[index]!;
    const ordinal = previous.get(row.session_id);
    if (ordinal !== undefined && row.ordinal > ordinal + 1) missing.set(row.timeline_id, row.ordinal - ordinal - 1);
    previous.set(row.session_id, row.ordinal);
    if (watermarkRow === null && watermark !== null && row.ordinal > watermark) watermarkRow = { id: row.timeline_id, index };
  }
  // The rows whose cuts are not yet known: those after the last row drawn before.
  const from = resumes ? held.lastDrawn + 1 : 0;
  const gaps = new Map(resumes ? held.gaps : []);
  let watermarkId = resumes ? held.watermarkId : null;
  const watermarkAhead = watermarkRow !== null && watermarkRow.index >= from ? watermarkRow.id : null;
  const carried = new Map<string, number>();
  let next: string | null = null;
  let trailingCount = 0;
  let trailingRow: TimelineEntry | null = null;
  let lastDrawn = from - 1;
  // index walks rows from its last index down to `from`.
  for (let index = rows.length - 1; index >= from; index -= 1) {
    const row = rows[index]!;
    const id = row.timeline_id;
    const gap = missing.get(id);
    if (!drawsNoMarker(row)) {
      if (next === null) lastDrawn = index;
      if (gap !== undefined) carried.set(id, (carried.get(id) ?? 0) + gap);
      next = id;
      if (watermarkAhead === id) watermarkId = id;
      continue;
    }
    if (gap !== undefined) {
      if (next !== null) carried.set(next, (carried.get(next) ?? 0) + gap);
      else { trailingCount += gap; trailingRow = row; }
    }
    if (watermarkAhead === id) watermarkId = next;
  }
  for (const [id, gap] of [...carried].reverse()) gaps.set(id, gap);
  if (head !== undefined) {
    cutFolds.set(head, {
      rows: rows.slice(), watermark, previous, missing, watermarkRow, lastDrawn, gaps,
      watermarkId: watermarkRow !== null && watermarkRow.index <= lastDrawn ? watermarkId : null,
    });
  }
  return {
    gaps: new Map(gaps), watermarkId,
    trailingGap: trailingRow === null ? null : { count: trailingCount, row: trailingRow },
    cutBefore: new Set([...gaps.keys(), ...(watermarkId === null ? [] : [watermarkId])]),
  };
}

export interface ActivityPlanOptions {
  readonly gaps: ReadonlyMap<string, number>;
  readonly watermarkId: string | null;
  readonly partial: boolean;
  /** Required: a caller that left it out would say nothing of a stretch missing at the end. */
  readonly trailingGap: TrailingGap | null;
}

/**
 * What the last plan was made from and what it made, sitting by sitting (2026-11-29, the reader's arrival cost). The
 * plan carries three things from one sitting to the next: the turns whose head is drawn, the rows whose gap or live
 * line is drawn, and whether the document's first content is still ahead. Each sitting records what it added and what
 * it found, so a plan whose first sittings are the same objects, under the same options, hands their blocks back and
 * makes only the sittings after them: one arriving row makes the last sitting, not the document.
 */
export interface ActivityPlanMemo {
  plan: readonly PlannedSitting[];
  options: ActivityPlanOptions | null;
  made: ReadingSitting[];
  headed: Set<string>;
  bounded: Set<string>;
  /** Per sitting: the turn keys and the row ids it added, and the first-content flag it began with. */
  headedBy: string[][];
  boundedBy: string[][];
  firstBefore: boolean[];
  firstAfter: boolean;
}

export function activityPlanMemo(): ActivityPlanMemo {
  return { plan: [], options: null, made: [], headed: new Set(), bounded: new Set(), headedBy: [], boundedBy: [],
    firstBefore: [], firstAfter: true };
}

function sameGaps(a: ReadonlyMap<string, number>, b: ReadonlyMap<string, number>): boolean {
  if (a === b) return true;
  if (a.size !== b.size) return false;
  for (const [key, value] of a) if (b.get(key) !== value) return false;
  return true;
}

function sameTrailing(a: TrailingGap | null, b: TrailingGap | null): boolean {
  return a === b || (a !== null && b !== null && a.count === b.count && a.row === b.row);
}

export function activityPlan(plan: readonly PlannedSitting[], options: ActivityPlanOptions,
  memo: ActivityPlanMemo = activityPlanMemo()): ReadingSitting[] {
  // The sittings handed back: the same planned sitting at the same place, under the same options, and not the last
  // sitting of either plan while a stretch is missing at the end (it is drawn after the last one).
  const before = memo.options;
  const comparable = before !== null && before.watermarkId === options.watermarkId &&
    before.partial === options.partial && sameGaps(before.gaps, options.gaps);
  const trailingBefore = before?.trailingGap ?? null;
  // A stretch missing at the end, now or last time, is drawn in the last sitting: that sitting is made again
  // unless the stretch and the number of sittings are both as they were.
  const trailingMoves = (trailingBefore !== null || options.trailingGap !== null) &&
    (!sameTrailing(trailingBefore, options.trailingGap) || plan.length !== memo.plan.length);
  const drawsTrailing = (index: number) => index === plan.length - 1 || index === memo.plan.length - 1;
  let kept = 0;
  if (comparable) {
    while (kept < plan.length && kept < memo.plan.length && plan[kept] === memo.plan[kept] &&
      !(trailingMoves && drawsTrailing(kept))) kept += 1;
  }
  // What the sittings past the kept ones added is taken back, so the carried sets hold the kept sittings' alone.
  const headed = kept === 0 ? new Set<string>() : memo.headed;
  const bounded = kept === 0 ? new Set<string>() : memo.bounded;
  if (kept > 0) {
    for (let index = kept; index < memo.headedBy.length; index += 1) {
      for (const key of memo.headedBy[index]!) headed.delete(key);
      for (const key of memo.boundedBy[index]!) bounded.delete(key);
    }
  }
  let firstContent = kept === 0 ? true : (memo.firstBefore[kept] ?? memo.firstAfter);
  const made = memo.made.slice(0, kept);
  const headedBy = memo.headedBy.slice(0, kept);
  const boundedBy = memo.boundedBy.slice(0, kept);
  const firstBefore = memo.firstBefore.slice(0, kept);
  for (let index = kept; index < plan.length; index += 1) {
    const { sitting, parts } = plan[index]!;
    const headedHere: string[] = [];
    const boundedHere: string[] = [];
    firstBefore.push(firstContent);
    const blocks: ReadingBlock[] = [];
    let items: ActivityItem[] = [];
    let partial = false;
    const flush = () => {
      if (items.length === 0) return;
      const rows = items.flatMap(activityRows);
      blocks.push({ kind: "activity", key: `activity:${activityRowKey(rows[0]!)}`, items, rows, partial, at: eventAt(rows[0]!) });
      items = [];
      partial = false;
    };
    const boundary = (rows: readonly TimelineEntry[]) => {
      for (const row of rows) {
        if (bounded.has(row.timeline_id)) continue;
        bounded.add(row.timeline_id);
        boundedHere.push(row.timeline_id);
        const gap = options.gaps.get(row.timeline_id);
        if (gap !== undefined) {
          flush();
          blocks.push({ kind: "gap", key: `gap:${activityRowKey(row)}`, count: gap, at: eventAt(row) });
        }
        if (row.timeline_id === options.watermarkId) {
          flush();
          blocks.push({ kind: "watermark", key: `watermark:${activityRowKey(row)}`, at: eventAt(row) });
        }
      }
    };
    const secondary = (item: ActivityItem) => {
      const rows = activityRows(item);
      boundary(rows);
      const request = (item.kind === "tool" && item.line.family === "question") ||
        (item.kind === "marker" && item.notice.type === "permission_requested");
      if (request) {
        flush();
        blocks.push({ kind: "request", key: item.key, item, at: eventAt(rows[0]!) });
      } else {
        if ((firstContent || rows.some(row => options.gaps.has(row.timeline_id))) && options.partial) partial = true;
        items.push(item);
      }
      firstContent = false;
    };
    for (const part of parts) {
      const human: Prompt[] = [];
      const flushPrompts = () => {
        if (human.length === 0) return;
        flush();
        blocks.push({ kind: "prompt", key: human[0]!.key, prompts: human.splice(0), at: part.at });
        firstContent = false;
      };
      for (const prompt of part.prompts) {
        if (prompt.machine !== null || prompt.fromParent || prompt.row.body.type !== "user") {
          flushPrompts();
          secondary({ kind: "prompt", key: prompt.key, prompt });
        } else {
          // A settings cluster can straddle a loaded gap or live watermark.
          // Finish its earlier prompts before drawing the boundary marker.
          if (prompt.rows.some(row => options.gaps.has(row.timeline_id) || row.timeline_id === options.watermarkId)) flushPrompts();
          boundary([prompt.row]);
          human.push(prompt);
          // A setting's normalized value belongs to the user's command pill.
          // Other machine output receives its own context disclosure.
          if (prompt.commandOutputRow !== null && prompt.setting === null) {
            human[human.length - 1] = { ...prompt, commandOutput: null };
            flushPrompts();
            const row = prompt.commandOutputRow;
            if (row.body.type === "notice") secondary({ kind: "marker", key: row.timeline_id,
              row, at: row.at, notice: row.body.notice, text: noticeText(row.body.notice), tone: "plain" });
          }
        }
      }
      flushPrompts();
      for (const segment of [...part.before, ...part.after]) {
        if (segment.kind === "prose") {
          boundary([segment.row]);
          flush();
          blocks.push({ kind: "reply", key: segment.key, segment,
            head: headed.has(part.turn.key) ? null : part.turn.head, at: segment.at });
          if (!headed.has(part.turn.key)) {
            headed.add(part.turn.key);
            headedHere.push(part.turn.key);
          }
          firstContent = false;
        } else if (segment.kind === "ledger") {
          for (const member of segment.members) secondary(member.kind === "line"
            ? { kind: "tool", key: member.key, line: member.line } : member);
        } else secondary(segment);
      }
    }
    flush();
    // A stretch missing after the last drawn row is still said, once, at the end.
    const trailing = options.trailingGap;
    if (trailing !== null && index === plan.length - 1) {
      blocks.push({ kind: "gap", key: `gap:${activityRowKey(trailing.row)}`, count: trailing.count, at: eventAt(trailing.row) });
    }
    made.push({ sitting, blocks });
    headedBy.push(headedHere);
    boundedBy.push(boundedHere);
  }
  Object.assign(memo, { plan, options, made, headed, bounded, headedBy, boundedBy, firstBefore, firstAfter: firstContent });
  return made.slice();
}

export interface ActivitySummary {
  readonly nouns: readonly { readonly key: string; readonly text: string; readonly names: readonly string[]; readonly more: number }[];
  readonly failed: number;
  readonly interrupted: number;
  readonly cancelled: number;
  readonly runningRows: readonly TimelineEntry[];
  readonly firstAt: number | null;
  readonly lastAt: number | null;
}

export function summarizeActivity(items: readonly ActivityItem[]): ActivitySummary {
  const lines = items.flatMap(item => item.kind === "tool" ? [item.line] : []);
  const toolSummary = runSummary(lines);
  const counts = new Map<string, number>();
  let failed = toolSummary.failed;
  let interrupted = 0;
  let cancelled = 0;
  const runningRows: TimelineEntry[] = [];
  const count = (name: string) => counts.set(name, (counts.get(name) ?? 0) + 1);
  for (const item of items) {
    const row = activityRows(item)[0]!;
    if (item.kind === "tool") {
      if (item.line.state === "running") runningRows.push(...item.line.rows);
      interrupted += item.line.rows.filter(row => row.body.type === "tool_use" && row.body.tool.status.value === "interrupted").length;
      cancelled += item.line.rows.filter(row => row.body.type === "tool_use" && row.body.tool.status.value === "cancelled").length;
      continue;
    }
    if (row.body.type === "collaboration") {
      const event = row.body.event;
      count(event.kind === "report" ? "report" : event.kind === "assignment" ? "assignment" :
        event.kind !== "message" ? "team update" : event.channel === "peer" ? "peer message" :
        event.channel === "coordinator" ? "coordinator follow-up" : "team message");
      if (event.status === "failed") failed += 1;
    } else if (item.kind === "thinking") count("thought");
    else if (item.kind === "prompt" && item.prompt.fromParent) count("assignment");
    else count("context event");
    if (item.kind === "marker") {
      if (item.tone === "failed") failed += 1;
      if (item.notice.type === "async_task") {
        if (["running", "pending"].includes(item.notice.status)) runningRows.push(item.row);
        if (item.notice.status === "interrupted") interrupted += 1;
        if (item.notice.status === "cancelled") cancelled += 1;
      }
    }
  }
  const nouns: ActivitySummary["nouns"][number][] = toolSummary.nouns.map(noun => ({ ...noun, key: noun.family }));
  for (const [name, total] of counts) nouns.push({ key: name, text: `${total} ${name}${total === 1 ? "" : "s"}`, names: [], more: 0 });
  const stamps = items.flatMap(activityRows).map(eventAt).filter((at): at is number => at !== null);
  return { nouns, failed, interrupted, cancelled, runningRows, firstAt: stamps[0] ?? null, lastAt: stamps.at(-1) ?? null };
}
