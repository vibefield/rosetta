// The conversation view's own words: what it says when a host leaves a words
// slot empty. Plain and neutral, taken from the room's own phrasing wherever
// the room already says the thing (its loading line, its empty transcript, its
// compaction marker, its run nouns). A host that wants other words passes its
// own through the slots; nothing here knows any host.
//
// Imports the room's vocabulary and the protocol's types alone, so the view's
// entry can load it without the room around it.
import type { TimelineEntry, TurnOutcome, TurnRun } from "@vibefield/rosetta-protocol";
import { canonicalText, FAMILY_CLASS, familyNoun, firstLine, type LedgerClass, type ToolFamily } from "../lib/transcript/vocabulary";

/** Every default the view's words slots fall back to, by slot. */
export interface ConversationWords {
  /** `label`: the view's accessible name. */
  readonly label: string;
  /** `reading`: nothing is held yet and the first read is out. */
  readonly reading: string;
  /** `empty`: the chain holds no turn. */
  readonly empty: string;
  /** `catchingUp`: the view keeps what it holds while it reads the session again. */
  readonly catchingUp: string;
  /** `unavailable`, by reason. A refused or closed session's own message is
   * drawn beside these words. */
  readonly unavailable: { readonly unsupported: string; readonly refused: string; readonly closed: string };
  /** `outcomeWords`, by state: the line after a turn that did not finish. A
   * finished, open or unknown turn draws no line. */
  readonly outcome: { readonly failed: string; readonly stopped: string; readonly cut_off: string };
  /** `compactionWords`: the line a compaction draws, opening to its summary. */
  readonly compaction: string;
  /** `requestWords`, by what the agent asked: a question with no words of its
   * own, or a permission. */
  readonly request: { readonly question: string; readonly permission: string };
}

export const CONVERSATION_WORDS: ConversationWords = Object.freeze({
  label: "Conversation",
  reading: "Loading messages…",
  empty: "Nothing readable yet",
  catchingUp: "Catching up…",
  unavailable: Object.freeze({
    unsupported: "Conversations need a newer index",
    refused: "Could not open this conversation",
    closed: "This conversation was closed",
  }),
  outcome: Object.freeze({ failed: "The turn failed", stopped: "Stopped", cut_off: "Cut off" }),
  compaction: "Context compacted",
  request: Object.freeze({ question: "Asked a question", permission: "Permission requested" }),
});

/** A kind this build does not know reads as `unknown`, whose noun is `call`. */
function familyOf(kind: string): ToolFamily {
  return Object.hasOwn(FAMILY_CLASS, kind) ? (kind as ToolFamily) : "unknown";
}

/**
 * A run's line as the room says a run: its tool rows by the room's nouns,
 * acts before looks, a larger count first within a class and ties in the
 * run's own order, joined with ` · ` — `2 edits · 5 commands · 3 reads`. Then
 * ` · 1 failed` when something in it failed. A run with no tool says its
 * thoughts (`2 thoughts`); a run with nothing to say is null, and its line
 * hides. Every tool counts: which calls a host leaves out of its own words is
 * the host's, through `runWords`.
 */
export function defaultRunWords(run: TurnRun): string | null {
  const order: ToolFamily[] = [];
  const counts = new Map<ToolFamily, number>();
  for (const { kind, count } of run.kinds) {
    if (!(count > 0)) continue;
    const family = familyOf(kind);
    if (!counts.has(family)) order.push(family);
    counts.set(family, (counts.get(family) ?? 0) + count);
  }
  const byClass = (cls: LedgerClass): ToolFamily[] =>
    order
      .filter((family) => FAMILY_CLASS[family] === cls)
      .sort((a, b) => (counts.get(b) ?? 0) - (counts.get(a) ?? 0) || order.indexOf(a) - order.indexOf(b));
  const words = [...byClass("act"), ...byClass("look")].map((family) => familyNoun(family, counts.get(family) ?? 0));
  if (words.length === 0 && run.thoughts > 0) words.push(`${run.thoughts} ${run.thoughts === 1 ? "thought" : "thoughts"}`);
  if (run.failed > 0) words.push(`${run.failed} failed`);
  return words.length === 0 ? null : words.join(" · ");
}

/** The line after a turn: a failed turn with its reason when it gave one, a
 * stopped or a cut-off turn plainly; any other state draws none. */
export function defaultOutcomeWords(outcome: TurnOutcome): string | null {
  switch (outcome.state) {
    case "failed": {
      const reason = outcome.reason?.trim() ?? "";
      return reason === "" ? CONVERSATION_WORDS.outcome.failed : `${CONVERSATION_WORDS.outcome.failed} · ${firstLine(reason)}`;
    }
    case "stopped":
      return CONVERSATION_WORDS.outcome.stopped;
    case "cut_off":
      return CONVERSATION_WORDS.outcome.cut_off;
    default:
      return null;
  }
}

/** A request's line: a question by its own first line, a permission with what
 * it was asked for. A row that is neither draws none. */
export function defaultRequestWords(row: TimelineEntry): string | null {
  const body = row.body;
  if (body.type === "notice" && body.notice.type === "permission_requested") {
    const scope = body.notice.scope?.trim() ?? "";
    return scope === "" ? CONVERSATION_WORDS.request.permission : `${CONVERSATION_WORDS.request.permission} · ${scope}`;
  }
  if (body.type === "tool_use" && body.tool.action.type === "question") {
    const asked = body.tool.action.questions.map((question) => firstLine(canonicalText(question.prompt))).find((line) => line !== "");
    return asked ?? CONVERSATION_WORDS.request.question;
  }
  return null;
}
