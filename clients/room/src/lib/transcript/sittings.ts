// §07 — days and sittings. Every mature chat client cuts a long thread the same
// two ways: a day divider when the calendar turns, and a pause mark when the
// silence means the people left. Here ONE pill carries both cuts, because two
// marks for one moment would be the same fact told twice.
//
// Fifteen minutes is the threshold, measured (§07): across six real sessions
// the longest silence INSIDE agent activity was five minutes in five of them,
// so fifteen is three times the quietest working pause. WeChat's five would cut
// a session mid-reply; iMessage's hour would miss every lunch.
//
// Pure over the ordered entries' `at`. `now` is a parameter, never a clock read.
import type { TimelineEntry } from "@vibefield/rosetta-protocol";
import { clockShort, dayLabel } from "../format";
import { drawsNoMarker } from "./turns";

/** A silence this long or longer means the reader left and came back. */
export const SITTING_PAUSE_MS = 15 * 60_000;

/** Adjacent successful setting commands inside this window may share one
 * compact configuration group. Conversational prompts never use this rule. */
export const PROMPT_CLUSTER_MS = 5 * 60_000;

const MINUTES_TO_MS = 60_000;

/**
 * The viewer's offset AT `timestamp`, minutes east of UTC. A stamp on the other
 * side of a daylight-saving change from today has its own offset, not today's.
 */
function viewerUtcOffsetMinutes(timestamp: number): number {
  return -new Date(timestamp).getTimezoneOffset();
}

/**
 * The viewer-local day a timestamp falls in, as `YYYY-MM-DD`, by the offset the
 * viewer's zone had at that moment. `lib/model.ts`'s `getCalendarDayKey` is a
 * different key on purpose: it uses today's offset for every day, because the
 * daemon buckets the heatmap by the one `offset_minutes` it is sent. A
 * transcript is cut on the client alone, so its days are the stamps' own.
 * Kept here rather than imported, because that module pulls in JSX through the
 * agent marks, and this one must stay importable by a plain node test.
 */
export function calendarDayKey(timestamp: number): string {
  const date = new Date(timestamp + viewerUtcOffsetMinutes(timestamp) * MINUTES_TO_MS);
  const month = String(date.getUTCMonth() + 1).padStart(2, "0");
  const day = String(date.getUTCDate()).padStart(2, "0");
  return `${date.getUTCFullYear()}-${month}-${day}`;
}

/**
 * Precision follows distance, in the words the session list already uses:
 * `Today`, `Yesterday`, `Mon 24 Aug` — and the year only when it is not this
 * one. `lib/format.ts`'s `dayLabel` is canonical for the first three; this adds
 * §07's year rule on top of it so the pill and the session list never disagree.
 */
export function sittingDayLabel(timestamp: number, now: number): string {
  const then = new Date(timestamp);
  if (then.getFullYear() !== new Date(now).getFullYear()) {
    return then.toLocaleDateString("en-GB", {
      day: "numeric",
      month: "short",
      year: "numeric",
    });
  }
  return dayLabel(timestamp, now);
}

const DAY_MS = 86_400_000;

/** A viewer-local day key as the UTC midnight of that date: two of them differ by whole days, never by an hour. */
function dayOrdinal(timestamp: number): number {
  const [year, month, day] = calendarDayKey(timestamp).split("-").map(Number) as [number, number, number];
  return Date.UTC(year, month - 1, day);
}

/**
 * How many of the viewer's calendar days `timestamp` lies before `now`'s: 0 for today, 1 for the day before. Counted
 * between the two days' keys, so a 23- or 25-hour day never moves it. Negative for a stamp ahead of `now` (a clock
 * skew between devices).
 */
export function viewerDaysBack(timestamp: number, now: number): number {
  return Math.round((dayOrdinal(now) - dayOrdinal(timestamp)) / DAY_MS);
}

/**
 * §07 — a pill that carries a clock says how far back it is. By the viewer's own calendar days, counted from
 * today:
 * - today: the clock alone, `20:21`;
 * - one of the six days before today: the weekday and the clock, `Fri · 20:21`;
 * - earlier: the day and the clock, `Fri 6 Nov · 20:21`, and with its year when it is not this one,
 *   `6 Nov 2025 · 20:21`.
 * This holds for every pill with a clock, where the day turned and inside a day alike. A stamp ahead of `now`
 * (a clock skew between devices) takes today's form, never a negative distance's. Six days, not seven: a weekday
 * then never names today's own.
 */
export function clockPillLead(at: number, now: number): string {
  const clock = clockShort(at);
  const back = viewerDaysBack(at, now);
  if (back <= 0) return clock;
  const then = new Date(at);
  if (back <= 6) return `${then.toLocaleDateString("en-GB", { weekday: "short" })} · ${clock}`;
  return `${sittingDayLabel(at, now)} · ${clock}`;
}

/**
 * How long until the viewer's next calendar day begins, by the wall clock: the room re-reads its clock then, so a
 * pill's words are tomorrow's tomorrow. 23 or 25 hours across a daylight-saving change, as the wall clock has them.
 */
export function msToNextViewerDay(now: number): number {
  const next = new Date(now);
  next.setHours(24, 0, 0, 0);
  return next.getTime() - now;
}

export interface Sitting {
  /** Stable across renders: the first row's `timeline_id`. */
  readonly key: string;
  /** `YYYY-MM-DD`, viewer-local. Null when no row in the sitting is stamped. */
  readonly dayKey: string | null;
  /** `Today` · `Yesterday` · `Mon 31 Aug` · `24 Aug 2025`. */
  readonly dayLabel: string | null;
  /** The pill's time, drawn only when the reader actually came back: null for
   * the first sitting and for a day that turned without a pause. */
  readonly resumedAt: number | null;
  /** That time's words, by how far back its day is (`clockPillLead`): `20:21`, `Fri · 20:21`,
   * `Fri 6 Nov · 20:21`. Null exactly when `resumedAt` is. */
  readonly clockLabel: string | null;
  /** The silence before this sitting. Null when the cut was a day change with
   * no pause of fifteen minutes or more. */
  readonly pauseMs: number | null;
  /** The cut crossed a calendar day, so the pill names it. True for the first
   * sitting, whose pill is the day alone. */
  readonly dayChanged: boolean;
  readonly isFirst: boolean;
  readonly startedAt: number | null;
  readonly endedAt: number | null;
  readonly rows: readonly TimelineEntry[];
}

interface OpenSitting {
  rows: TimelineEntry[];
  resumedAt: number | null;
  pauseMs: number | null;
  dayChanged: boolean;
}

/**
 * Fold ordered entries into sittings: open a new one before any entry whose
 * calendar day differs from the previous stamped entry's, or whose gap from it
 * is SITTING_PAUSE_MS or more.
 *
 * A row with `at: null` NEVER cuts — a missing stamp is not evidence that the
 * reader left. Nor does a stamp that runs backwards: real transcripts carry
 * out-of-order stamps (a compaction summary lands before the command that
 * caused it), and a negative gap is a record artefact, not a silence.
 */
export function sittings(rows: readonly TimelineEntry[], now = Date.now()): Sitting[] {
  let open: OpenSitting[] = [];
  let previousAt: number | null = null;
  // The previous stamp's day, read once per stamp rather than twice.
  let previousDay: string | null = null;
  // The fold reads the rows in order and nothing else, so rows that extend the
  // last ones it read resume it where it ended: an arriving row is folded
  // alone. The last sitting is copied before it can grow.
  let start = 0;
  const head = rows[0];
  const last = head === undefined ? undefined : lastFolds.get(head);
  if (last !== undefined && extendsRows(last.rows, rows)) {
    open = last.open.map((sitting, index) =>
      index === last.open.length - 1 ? { ...sitting, rows: [...sitting.rows] } : sitting);
    start = last.rows.length;
    previousAt = last.previousAt;
    previousDay = last.previousDay;
  }

  for (let index = start; index < rows.length; index += 1) {
    const row = rows[index]!;
    const at = row.at;
    const current = open.at(-1);
    if (current === undefined) {
      open.push({ rows: [row], resumedAt: null, pauseMs: null, dayChanged: true });
      if (at !== null) previousAt = at;
      continue;
    }
    if (at === null || previousAt === null) {
      current.rows.push(row);
      continue;
    }
    const gap = at - previousAt;
    const pauseMs = gap >= SITTING_PAUSE_MS ? gap : null;
    previousDay ??= calendarDayKey(previousAt);
    const day: string = at === previousAt ? previousDay : calendarDayKey(at);
    const dayChanged = day !== previousDay;
    previousDay = day;
    if (pauseMs === null && !dayChanged) {
      current.rows.push(row);
      previousAt = at;
      continue;
    }
    open.push({
      rows: [row],
      // The time is what the reader resumed at, so it is drawn only when there
      // was something to resume from.
      resumedAt: pauseMs === null ? null : at,
      pauseMs,
      dayChanged,
    });
    previousAt = at;
  }
  // A copy: a caller may grow its own array after this call.
  if (head !== undefined) lastFolds.set(head, { rows: rows.slice(), open, previousAt, previousDay });

  return open.map((sitting, index) => {
    const first = sitting.rows[0]!;
    const held = madeSittings.get(first);
    if (
      held !== undefined && held.now === now && held.sitting.isFirst === (index === 0) &&
      held.sitting.resumedAt === sitting.resumedAt && held.sitting.pauseMs === sitting.pauseMs &&
      held.sitting.dayChanged === sitting.dayChanged && sameRows(held.sitting.rows, sitting.rows)
    ) {
      return held.sitting;
    }
    const stamps = sitting.rows
      .map((row) => row.at)
      .filter((value): value is number => value !== null);
    const startedAt = stamps.length === 0 ? null : Math.min(...stamps);
    const endedAt = stamps.length === 0 ? null : Math.max(...stamps);
    // A sitting made again for a row it gained keeps its pill's words when the
    // times they are read from are the same (2026-11-29, the reader's arrival cost).
    const words = held !== undefined && held.now === now ? held.sitting : null;
    const made: Sitting = {
      key: first.timeline_id,
      dayKey: startedAt === null ? null
        : words !== null && words.startedAt === startedAt ? words.dayKey : calendarDayKey(startedAt),
      dayLabel: startedAt === null ? null
        : words !== null && words.startedAt === startedAt ? words.dayLabel : sittingDayLabel(startedAt, now),
      resumedAt: sitting.resumedAt,
      clockLabel: sitting.resumedAt === null ? null
        : words !== null && words.resumedAt === sitting.resumedAt ? words.clockLabel : clockPillLead(sitting.resumedAt, now),
      pauseMs: sitting.pauseMs,
      dayChanged: sitting.dayChanged,
      isFirst: index === 0,
      startedAt,
      endedAt,
      rows: sitting.rows,
    };
    madeSittings.set(first, { now, sitting: made });
    return made;
  });
}

/** Sittings kept by their first row (2026-11-29, the reader's arrival cost): a
 * sitting of the same rows, cut the same way, read at the same `now`, is handed
 * back as the same object, so one arriving row makes the last sitting again
 * and not every pill's words. Rows are replaced, never changed in place. */
const madeSittings = new WeakMap<TimelineEntry, { readonly now: number; readonly sitting: Sitting }>();

/** The last fold of each conversation, by its first row: the rows it read and the state it ended in. */
const lastFolds = new WeakMap<TimelineEntry, {
  readonly rows: readonly TimelineEntry[];
  readonly open: OpenSitting[];
  readonly previousAt: number | null;
  readonly previousDay: string | null;
}>();

/** `next` begins with every row of `last`, as the same objects in the same order. */
function extendsRows(last: readonly TimelineEntry[], next: readonly TimelineEntry[]): boolean {
  if (last.length > next.length) return false;
  for (let index = 0; index < last.length; index += 1) if (last[index] !== next[index]) return false;
  return true;
}

function sameRows(a: readonly TimelineEntry[], b: readonly TimelineEntry[]): boolean {
  if (a.length !== b.length) return false;
  for (let index = 0; index < a.length; index += 1) if (a[index] !== b[index]) return false;
  return true;
}

/** One row of the pill's menu: `Mon 31 Aug · 1 sitting`. */
export interface DayEntry {
  readonly dayKey: string;
  readonly dayLabel: string;
  readonly sittingCount: number;
  /** Pressing the row lands the transcript on this sitting's first row. */
  readonly firstSittingKey: string;
  readonly startedAt: number | null;
}

/**
 * The day list the pill opens into, in document order. A sitting that could
 * not name its day is left out rather than filed under a guess.
 */
export function dayList(list: readonly Sitting[]): DayEntry[] {
  const days: DayEntry[] = [];
  const byKey = new Map<string, number>();
  for (const sitting of list) {
    if (sitting.dayKey === null || sitting.dayLabel === null) continue;
    const seen = byKey.get(sitting.dayKey);
    if (seen === undefined) {
      byKey.set(sitting.dayKey, days.length);
      days.push({
        dayKey: sitting.dayKey,
        dayLabel: sitting.dayLabel,
        sittingCount: 1,
        firstSittingKey: sitting.key,
        startedAt: sitting.startedAt,
      });
      continue;
    }
    const existing = days[seen]!;
    days[seen] = { ...existing, sittingCount: existing.sittingCount + 1 };
  }
  return days;
}

/** `3 sittings` on the session row — the same count, from the same threshold,
 * over the same rows the document cuts: those the reader draws. */
export function sittingCount(rows: readonly TimelineEntry[], now = Date.now()): number {
  return sittings(rows.filter((row) => !drawsNoMarker(row)), now).length;
}

/**
 * The time half of the setting-group rule. Whether both rows are successful
 * human setting commands, or a response stood between them, is the document's
 * business; `turns.ts` owns those checks and sets
 * `Turn.clusteredWithPrevious`.
 */
export function withinPromptCluster(
  previousAt: number | null,
  currentAt: number | null,
): boolean {
  if (previousAt === null || currentAt === null) return false;
  const gap = currentAt - previousAt;
  return gap >= 0 && gap <= PROMPT_CLUSTER_MS;
}
