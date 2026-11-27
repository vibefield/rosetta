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

/** Tool lines must already have been cut at these boundaries before coalescing. */
export function activityCuts(rows: readonly TimelineEntry[], watermark: number | null, displayedRows: readonly TimelineEntry[] = rows): {
  gaps: Map<string, number>; watermarkId: string | null; cutBefore: Set<string>; trailingGap: TrailingGap | null;
} {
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

export function activityPlan(plan: readonly PlannedSitting[], options: {
  readonly gaps: ReadonlyMap<string, number>;
  readonly watermarkId: string | null;
  readonly partial: boolean;
  /** Required: a caller that left it out would say nothing of a stretch missing at the end. */
  readonly trailingGap: TrailingGap | null;
}): ReadingSitting[] {
  const headed = new Set<string>();
  let firstContent = true;
  const bounded = new Set<string>();
  return plan.map(({ sitting, parts }, index) => {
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
          headed.add(part.turn.key);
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
    return { sitting, blocks };
  });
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
