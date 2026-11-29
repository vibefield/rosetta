// One derivation of the document, shared by the column and by every child run.
//
// The turns, the sittings, the day list and the plan that reconciles them are
// all pure functions of the loaded rows; this hook memoises them together so
// the column and the document can never be looking at two different documents.
//
// It also answers two questions the DOM asks:
//
//   · Which element DRAWS a given row? A fold collapses several rows into one
//     line, so a search hit's `timeline_id` may have no element of its own.
//     The representative map sends the landing to the element that contains it
//     instead of failing to find one.
//   · Where did the projection skip? Ordinals are contiguous in a loaded page,
//     so a jump is a real absence — D33's data gap, stated rather than
//     silently closed over.
import { useMemo } from "react";
import type { SessionRow, TimelineEntry } from "@vibefield/rosetta-protocol";
import type { DayEntry, DocumentOptions, Sitting, Turn } from "../../lib/transcript";
import { calendarDayKey, dayList, documentTurns, sittings } from "../../lib/transcript";
import { drawsNoMarker } from "../../lib/transcript/turns";
import type { PlannedSitting } from "./document-plan";
import { documentPlan } from "./document-plan";

export interface TranscriptModel {
  readonly turns: readonly Turn[];
  readonly sittings: readonly Sitting[];
  readonly days: readonly DayEntry[];
  readonly plan: readonly PlannedSitting[];
  /** `timeline_id` → the `timeline_id` whose element actually draws it. */
  readonly representatives: ReadonlyMap<string, string>;
  /** The row after a discontinuity → how many rows the page is missing. */
  readonly gaps: ReadonlyMap<string, number>;
}

function buildRepresentatives(turns: readonly Turn[]): Map<string, string> {
  const map = new Map<string, string>();
  const claim = (rows: readonly TimelineEntry[], by: string) => {
    for (const row of rows) map.set(row.timeline_id, by);
  };
  for (const turn of turns) {
    if (turn.prompt !== null) {
      claim(turn.prompt.rows, turn.prompt.row.timeline_id);
      if (turn.prompt.commandOutputRow !== null && turn.prompt.setting === null) {
        const id = turn.prompt.commandOutputRow.timeline_id;
        map.set(id, id);
      }
    }
    for (const segment of turn.segments) {
      if (segment.kind === "compaction") {
        claim(segment.rows, segment.row.timeline_id);
        continue;
      }
      if (segment.kind === "ledger") {
        for (const member of segment.members) {
          if (member.kind !== "line") {
            map.set(member.row.timeline_id, member.row.timeline_id);
            continue;
          }
          const key = member.line.rows[0]?.timeline_id;
          if (key !== undefined) claim(member.line.rows, key);
        }
        continue;
      }
      map.set(segment.row.timeline_id, segment.row.timeline_id);
    }
  }
  return map;
}

/** What the model reads off the rows in one pass, in order: the rows drawn, and the gaps. */
interface RowsRead {
  /** A copy: a caller may grow its own array after a call. */
  readonly rows: readonly TimelineEntry[];
  /** The rows drawn (a finished end is not), which the sittings are cut over. */
  readonly drawn: readonly TimelineEntry[];
  readonly gaps: ReadonlyMap<string, number>;
  /** Each session's last ordinal. */
  readonly previous: ReadonlyMap<string, number>;
}

/** The last read of each conversation's rows, by its first row (2026-11-29, the reader's arrival cost). */
const rowsRead = new WeakMap<TimelineEntry, RowsRead>();

/** The rows drawn and the gaps. Both are read in order and carry nothing back,
 * so rows that extend the rows read last read only the rows that arrived. */
function readRows(rows: readonly TimelineEntry[]): RowsRead {
  const head = rows[0];
  const held = head === undefined ? undefined : rowsRead.get(head);
  const resumes = held !== undefined && held.rows.length <= rows.length &&
    held.rows.every((row, index) => row === rows[index]);
  const drawn = resumes ? held.drawn.slice() : [];
  const gaps = new Map(resumes ? held.gaps : []);
  const previousBySession = new Map(resumes ? held.previous : []);
  for (let index = resumes ? held.rows.length : 0; index < rows.length; index += 1) {
    const row = rows[index]!;
    if (!drawsNoMarker(row)) drawn.push(row);
    const previous = previousBySession.get(row.session_id);
    const missing = previous === undefined ? 0 : row.ordinal - previous - 1;
    if (missing > 0) gaps.set(row.timeline_id, missing);
    previousBySession.set(row.session_id, row.ordinal);
  }
  const read: RowsRead = { rows: rows.slice(), drawn, gaps, previous: previousBySession };
  if (head !== undefined) rowsRead.set(head, read);
  return read;
}

export function transcriptModel(
  rows: readonly TimelineEntry[],
  session: SessionRow | null,
  homeDirectory: string | null,
  now: number,
  options: DocumentOptions = {},
): TranscriptModel {
  // Sittings first: a run never straddles a pill, so the turns are cut at
  // every sitting's first row (`cutBefore`) before they are folded. They are
  // cut over the rows the reader draws: a turn that finished draws nothing,
  // so it opens no sitting, is counted in none and is no day's target, and a
  // pause is measured from the last row drawn before it.
  const read = readRows(rows);
  const list = sittings(read.drawn, now);
  const gaps = new Map(read.gaps);
  const cutBefore = new Set(
    [...(options.cutBefore ?? gaps.keys()), ...list
      .slice(1)
      .map((sitting) => sitting.rows[0]?.timeline_id)
      .filter((id): id is string => id !== undefined)],
  );
  const turns = documentTurns(rows, {
    ...options,
    cutBefore,
    context: { cwd: session?.cwd ?? null, home: homeDirectory },
  });
  return {
    turns,
    sittings: list,
    days: dayList(list),
    plan: documentPlan(turns, list),
    representatives: new DrawnBy(() => buildRepresentatives(turns)),
    gaps,
  };
}

/** The representative map, built the first time it is read (2026-11-29, the
 * reader's arrival cost). Only a landing reads it (a search hit, a meta link, a
 * team message), so an arriving row derives no map over every row of the
 * document; the first landing pays for it once per document. */
class DrawnBy implements ReadonlyMap<string, string> {
  #built: Map<string, string> | null = null;
  readonly #build: () => Map<string, string>;
  constructor(build: () => Map<string, string>) {
    this.#build = build;
  }
  get #map(): Map<string, string> {
    return (this.#built ??= this.#build());
  }
  get size(): number { return this.#map.size; }
  get(key: string): string | undefined { return this.#map.get(key); }
  has(key: string): boolean { return this.#map.has(key); }
  forEach(each: (value: string, key: string, map: ReadonlyMap<string, string>) => void, self?: unknown): void {
    this.#map.forEach((value, key) => each.call(self, value, key, this));
  }
  entries(): MapIterator<[string, string]> { return this.#map.entries(); }
  keys(): MapIterator<string> { return this.#map.keys(); }
  values(): MapIterator<string> { return this.#map.values(); }
  [Symbol.iterator](): MapIterator<[string, string]> { return this.#map[Symbol.iterator](); }
}

export function useTranscriptModel(
  rows: readonly TimelineEntry[],
  session: SessionRow | null,
  homeDirectory: string | null,
  now: number,
  options: DocumentOptions = {},
): TranscriptModel {
  const cwd = session?.cwd ?? null;
  const sharedKey = [...(options.sharedCollaborationSessionIds ?? [])].sort().join("\u0000");
  const cutKey = [...(options.cutBefore ?? [])].sort().join("\u0000");
  const day = calendarDayKey(now);
  return useMemo(() => {
    const sharedCollaborationSessionIds = new Set(
      sharedKey === "" ? [] : sharedKey.split("\u0000"),
    );
    return transcriptModel(rows, session, homeDirectory, now, {
      ...options,
      sharedCollaborationSessionIds,
    });
    // `now` only names the day a stamp falls in, so the memo keys on that day:
    // the document is re-derived when the viewer's day turns (a pill's words
    // are the drawing's) and never on a clock tick.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [rows, cwd, homeDirectory, sharedKey, cutKey, day]);
}
