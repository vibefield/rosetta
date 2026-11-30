// A run's rows, read when the reader opens its line: one quiet line each, in
// the order the agent wrote them. Nothing is read until the line opens, and
// what was read stays with the run while its turn is drawn, so closing and
// opening it again reads nothing. A first read that failed and left nothing is
// read again when the line is opened again.
import { useEffect } from "react";
import type { TimelineEntry, TimelinePage, TurnRun } from "@vibefield/rosetta-protocol";
import { ledgerLine } from "../lib/transcript/ledger";
import { canonicalText, firstLine, noticeText, objectText } from "../lib/transcript/vocabulary";
import type { ConversationViewWords } from "./ports";

/** A row's line: its words, and a detail drawn quieter beside them. */
export interface RunRowWords { readonly words: string; readonly detail?: string }

/** What a run's rows say while they are read, when they cannot be, and the
 * ask for the earlier ones a single read left out. */
export const RUN_ROWS_WORDS = Object.freeze({
  reading: "Loading…",
  failed: "Could not read this run",
  earlier: "Earlier steps",
});

/** The lines a run's rows draw, each whole, as the view's `words` name them. */
export type RunRowsLines = Pick<ConversationViewWords, "runReading" | "runFailed" | "runEarlier">;

/** Rosetta's own lines: the failed one says the read's reason after its words. */
export const RUN_ROWS_LINES: RunRowsLines = Object.freeze({
  runReading: RUN_ROWS_WORDS.reading,
  runFailed: (reason: string) => `${RUN_ROWS_WORDS.failed}. ${reason}`,
  runEarlier: RUN_ROWS_WORDS.earlier,
});

/** Rows per read: the newest first, then the earlier ones on asking. */
export const RUN_ROWS_PAGE = 200;

/**
 * A row as the room's ledger says it: a tool's verb and object (its result
 * beside them), a thought's first line, a notice's sentence. Any other row
 * draws no line.
 */
export function defaultRunRowWords(row: TimelineEntry, home: string | null = null): RunRowWords | null {
  const body = row.body;
  switch (body.type) {
    case "tool_use": {
      const line = ledgerLine(row, { home });
      const words = `${line.verb} ${objectText(line.object)}`.trim();
      return line.result === null || line.result === "" ? { words } : { words, detail: line.result };
    }
    case "thinking": {
      const thought = firstLine(canonicalText(body.text));
      return thought === "" ? null : { words: thought };
    }
    case "notice":
      return { words: noticeText(body.notice) };
    default:
      return null;
  }
}

/** A run's rows as far as they were read. `cursor` names the earlier rows
 * still unread; `failed` the read's own words when it could not be made. */
export interface RunRowsRead {
  readonly rows: readonly TimelineEntry[];
  readonly cursor: string | null;
  readonly reading: boolean;
  readonly failed: string | null;
}

export const UNREAD_RUN_ROWS: RunRowsRead = Object.freeze({ rows: Object.freeze([]), cursor: null, reading: true, failed: null });

/** What a run holds when the reader opens it again: a first read that failed
 * and left nothing is let go, so the rows are read again; anything read stays
 * (an earlier page that failed is asked again by its own press). */
export function rowsOnOpening(held: RunRowsRead | null): RunRowsRead | null {
  return held !== null && held.failed !== null && held.rows.length === 0 && !held.reading ? null : held;
}

export interface ConversationRunRowsProps {
  readonly run: TurnRun;
  /** The rows of the run's range, newest first in pages, oldest first within one. */
  readonly read: (o: { first: number; last: number; limit: number; cursor?: string }, signal: AbortSignal) => Promise<TimelinePage>;
  readonly rowWords: (row: TimelineEntry) => RunRowWords | null;
  /** Held by the run, so a run opened again draws what it read. */
  readonly state: RunRowsRead | null;
  readonly onState: (next: RunRowsRead) => void;
  /** Its lines, each drawn whole; rosetta's own when absent. */
  readonly words?: RunRowsLines;
}

/** The run's rows; reads the newest page when nothing is held yet. */
export function ConversationRunRows({ run, read, rowWords, state, onState, words = RUN_ROWS_LINES }: ConversationRunRowsProps) {
  const unread = state === null;
  useEffect(() => {
    if (!unread) return;
    const controller = new AbortController();
    read({ first: run.first_ordinal, last: run.last_ordinal, limit: RUN_ROWS_PAGE }, controller.signal).then(
      (page) => {
        if (!controller.signal.aborted) onState({ rows: page.entries, cursor: page.cursor, reading: false, failed: null });
      },
      (error: unknown) => {
        if (!controller.signal.aborted) {
          onState({ rows: [], cursor: null, reading: false, failed: error instanceof Error ? error.message : String(error) });
        }
      },
    );
    return () => controller.abort();
  }, [unread]);
  const held = state ?? UNREAD_RUN_ROWS;
  const earlier = () => {
    if (held.cursor === null || held.reading) return;
    const cursor = held.cursor;
    onState({ ...held, reading: true });
    read({ first: run.first_ordinal, last: run.last_ordinal, limit: RUN_ROWS_PAGE, cursor }, new AbortController().signal).then(
      (page) => onState({ rows: [...page.entries, ...held.rows], cursor: page.cursor, reading: false, failed: null }),
      (error: unknown) => onState({ ...held, reading: false, failed: error instanceof Error ? error.message : String(error) }),
    );
  };
  return (
    <div className="tr-conv__rows" aria-busy={held.reading}>
      {held.cursor !== null && (
        <button type="button" className="tr-conv__rows-earlier" onClick={earlier} disabled={held.reading}>
          {words.runEarlier}
        </button>
      )}
      {held.rows.length > 0 && (
        <ul>
          {held.rows.map((row) => {
            const said = rowWords(row);
            return said === null ? null : (
              <li key={row.timeline_id} data-timeline-id={row.timeline_id}>
                <span className="tr-conv__row-words">{said.words}</span>
                {said.detail !== undefined && <span className="tr-conv__row-detail">{said.detail}</span>}
              </li>
            );
          })}
        </ul>
      )}
      {held.reading && held.rows.length === 0 && <p className="tr-conv__rows-status" role="status">{words.runReading}</p>}
      {held.failed !== null && <p className="tr-conv__rows-status" role="status">{words.runFailed(held.failed)}</p>}
    </div>
  );
}
