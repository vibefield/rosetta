import type { TimelineEntry } from "@vibefield/rosetta-protocol";
import { drawsNoMarker } from "./turns";

/** Ordinals belong to sessions, not the merged team chronology. New sources
 * start with a baseline; history, patches and replay cannot inflate the count. */
export interface TailRow {
  readonly session_id: string;
  readonly timeline_id: string;
  readonly ordinal: number;
}

export class TailArrivals {
  private maxima = new Map<string, number>();
  /** The rows the last update read (2026-11-29, the reader's arrival cost).
   * Each of them set its session's maximum, so none of them is fresh again: rows
   * that begin with them, as the same objects in order, are read from where
   * they end, and one arriving row reads one row. */
  private seen: readonly TailRow[] = [];

  update<T extends TailRow>(rows: readonly T[]): T[] {
    const fresh: T[] = [];
    const next = new Map(this.maxima);
    let start = 0;
    if (this.seen.length <= rows.length) {
      start = this.seen.length;
      for (let index = 0; index < this.seen.length; index += 1) {
        if (this.seen[index] !== rows[index]) {
          start = 0;
          break;
        }
      }
    }
    for (let index = start; index < rows.length; index += 1) {
      const row = rows[index]!;
      const previous = this.maxima.get(row.session_id);
      if (previous !== undefined && row.ordinal > previous) fresh.push(row);
      next.set(row.session_id, Math.max(next.get(row.session_id) ?? -1, row.ordinal));
    }
    this.maxima = next;
    this.seen = rows.slice();
    return fresh;
  }

  /** Even an empty initial snapshot establishes this session's live tail. */
  prime(sessionId: string): void {
    if (!this.maxima.has(sessionId)) this.maxima.set(sessionId, -1);
  }

  reset(): void {
    this.maxima.clear();
    this.seen = [];
  }
}

/** The arrivals the reader is told of ("N new messages"): rows the document
 * shows, less a turn that finished, which it draws as nothing. */
export function countedArrivals<T extends TimelineEntry>(fresh: readonly T[], displayed: ReadonlySet<string>): T[] {
  return fresh.filter(row => displayed.has(row.timeline_id) && !drawsNoMarker(row));
}

/** Time-based easing stays equally smooth on 60 Hz and 120 Hz displays.
 * Retargeting never restarts a browser smooth-scroll on each streamed token. */
export function tailStep(current: number, target: number, elapsed: number): number {
  if (Math.abs(target - current) <= 0.5) return target;
  return current + (target - current) * (1 - Math.exp(-Math.min(elapsed, 64) / 70));
}
