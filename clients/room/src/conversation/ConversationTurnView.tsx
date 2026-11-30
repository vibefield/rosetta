// One turn of the conversation view: the person's prompt, then the turn's
// parts in order (each reply whole, each run between them as one line that
// opens in place, a question or a permission as a quiet line, a compaction as
// a line that opens to its summary), then how it ended when it did not finish,
// then whatever the host draws after it.
//
// Every word and drawing a host may want its own comes through the slots,
// resolved once by the view (`turnSlotsOf`) so their identity holds. The
// component is `memo` over its turn's record and those slots: a turn whose
// record did not change is not drawn again when another turn's does.
import { memo, useEffect, useState } from "react";
import type { ReactNode } from "react";
import type {
  CanonicalText,
  ConversationTurn,
  TimelineEntry,
  TimelinePage,
  TurnOutcome,
  TurnPart,
  TurnRun,
} from "@vibefield/rosetta-protocol";
import { ReadingSessionProvider, useParts, useReadingSession } from "../parts-context";
import { SummaryBody } from "../components/transcript/Compaction";
import { LineChevron } from "../components/transcript/glyphs";
import { ConversationMediaList, ConversationMediaRail, MEDIA_LINES } from "./ConversationMedia";
import { ConversationProse } from "./ConversationProse";
import type { ConversationMediaItem } from "./ConversationMedia";
import { ConversationRunRows, defaultRunRowWords, RUN_ROWS_LINES, rowsOnOpening } from "./ConversationRunRows";
import type { RunRowsRead, RunRowWords } from "./ConversationRunRows";
import { knownParts } from "./model";
import type {
  ConversationMedia,
  ConversationPrompt,
  ConversationTurnFacts,
  ConversationViewProps,
  ConversationViewWords,
} from "./ports";
import { CONVERSATION_WORDS, defaultOutcomeWords, defaultRequestWords, defaultRunWords } from "./words";

/** A turn's oldest parts that its read left out, said above the rest. */
export function omittedPartsWords(count: number): string {
  return `${count} earlier ${count === 1 ? "step" : "steps"} not shown`;
}

/** The view's lines: each the host's where it gave one, else rosetta's own. */
export function viewWordsOf(words: Partial<ConversationViewWords> | undefined): ConversationViewWords {
  return {
    runReading: words?.runReading ?? RUN_ROWS_LINES.runReading,
    runFailed: words?.runFailed ?? RUN_ROWS_LINES.runFailed,
    runEarlier: words?.runEarlier ?? RUN_ROWS_LINES.runEarlier,
    omittedParts: words?.omittedParts ?? omittedPartsWords,
    mediaFailed: words?.mediaFailed ?? MEDIA_LINES.mediaFailed,
    mediaRetry: words?.mediaRetry ?? MEDIA_LINES.mediaRetry,
    mediaPlay: words?.mediaPlay ?? MEDIA_LINES.mediaPlay,
  };
}

/** Every slot a turn reads, with rosetta's own defaults in place. */
export interface ConversationTurnSlots {
  readonly renderPrompt: ((prompt: ConversationPrompt, drawn: ReactNode) => ReactNode) | undefined;
  readonly renderAfterTurn: ((turn: ConversationTurnFacts) => ReactNode) | undefined;
  readonly agentLead: ReactNode | undefined;
  readonly runWords: (run: TurnRun) => string | null;
  readonly runLead: ((run: TurnRun) => ReactNode) | undefined;
  readonly runRowWords: (row: TimelineEntry) => RunRowWords | null;
  readonly requestWords: (row: TimelineEntry) => string | null;
  readonly outcomeWords: (outcome: TurnOutcome) => string | null;
  readonly compactionWords: string;
  /** The lines of runs, parts left out and media, each whole. */
  readonly words: ConversationViewWords;
  readonly links: "open" | "inert";
  readonly onOpenMedia: ((media: ConversationMedia) => void) | undefined;
  /** One read of a run's rows, through the session the turn belongs to. */
  readonly readRows: (sessionId: string, turnKey: string,
    o: { first: number; last: number; limit: number; cursor?: string }, signal: AbortSignal) => Promise<TimelinePage>;
  /** The view keeps the turn's body while a run is open in it. */
  readonly keep: ((sessionId: string, turnKey: string) => () => void) | undefined;
  readonly onReceipt: (message: string) => void;
}

type SlotProps = Pick<ConversationViewProps, "renderPrompt" | "renderAfterTurn" | "agentLead" | "runWords" | "runLead" |
  "runRowWords" | "requestWords" | "outcomeWords" | "compactionWords" | "words" | "links" | "onOpenMedia">;

/** The slots a turn reads, from the view's props and its own doors. */
export function turnSlotsOf(props: SlotProps, doors: {
  readonly readRows: ConversationTurnSlots["readRows"];
  readonly keep?: ConversationTurnSlots["keep"];
  readonly onReceipt?: (message: string) => void;
  readonly homeDir?: string | null;
}): ConversationTurnSlots {
  const home = doors.homeDir ?? null;
  return {
    renderPrompt: props.renderPrompt,
    renderAfterTurn: props.renderAfterTurn,
    agentLead: props.agentLead,
    runWords: props.runWords ?? defaultRunWords,
    runLead: props.runLead,
    runRowWords: props.runRowWords ?? ((row) => defaultRunRowWords(row, home)),
    requestWords: props.requestWords ?? defaultRequestWords,
    outcomeWords: props.outcomeWords ?? defaultOutcomeWords,
    compactionWords: props.compactionWords ?? CONVERSATION_WORDS.compaction,
    words: viewWordsOf(props.words),
    links: props.links ?? "open",
    onOpenMedia: props.onOpenMedia,
    readRows: doors.readRows,
    keep: doors.keep,
    onReceipt: doors.onReceipt ?? (() => {}),
  };
}

/* ── words of a row ──────────────────────────────────────────────────────── */

function textOf(text: CanonicalText | null): string {
  if (text === null) return "";
  return text.type === "inline" ? text.text : text.preview;
}

/** A prompt as the host may draw it: the row, its plain words, its time. A
 * prompt stored as a member has its preview for words until its `whole` text
 * is read. */
export function promptOf(sessionId: string, turnKey: string, row: TimelineEntry, whole?: string): ConversationPrompt {
  const text = whole ?? (row.body.type === "user" ? textOf(row.body.text) : "");
  return { sessionId, turnKey, row, text, at: row.at };
}

/** A row's own pictures and videos, as media items. */
function mediaOfRow(row: TimelineEntry): ConversationMediaItem[] {
  const refs = row.body.type === "user" || row.body.type === "agent" ? row.body.attachments
    : row.body.type === "tool_use" ? row.body.tool.attachments ?? [] : [];
  return refs.map((attachment) => ({ timelineId: row.timeline_id, attachment }));
}

/* ── the parts ───────────────────────────────────────────────────────────── */

function Prompt({ sessionId, turnKey, row, slots }: {
  readonly sessionId: string; readonly turnKey: string; readonly row: TimelineEntry; readonly slots: ConversationTurnSlots;
}) {
  // A prompt stored as a member (a long paste) reads its whole text through
  // the session, as a reply does; its preview stands until then, and the host
  // is given the same words the bubble draws.
  const text = useWholeText(row.body.type === "user" ? row.body.text : null);
  const prompt = promptOf(sessionId, turnKey, row, text);
  const drawn = (
    <div className="tr-conv__you">
      {prompt.text !== "" && <p className="tr-conv__bubble">{prompt.text}</p>}
      <ConversationMediaRail sessionId={sessionId} items={mediaOfRow(row)} onOpenMedia={slots.onOpenMedia} />
    </div>
  );
  return <>{slots.renderPrompt === undefined ? drawn : slots.renderPrompt(prompt, drawn)}</>;
}

/** A prompt or a reply stored as a member reads its whole text through the
 * session; its preview stands until then. */
function useWholeText(text: CanonicalText | null): string {
  const { sessions } = useParts();
  const sessionId = useReadingSession();
  const [whole, setWhole] = useState<{ digest: string; text: string } | null>(null);
  const member = text?.type === "member" ? text : null;
  useEffect(() => {
    if (member === null || sessionId === null) return;
    const controller = new AbortController();
    sessions.run(sessionId, (client) => client.readTextAsset(member.asset, controller.signal)).then(
      (read) => {
        if (!controller.signal.aborted) setWhole({ digest: member.asset.digest, text: read });
      },
      () => {},
    );
    return () => controller.abort();
  }, [member?.asset.digest, sessionId, sessions]);
  if (member !== null && whole?.digest === member.asset.digest) return whole.text;
  return textOf(text);
}

function Reply({ sessionId, row, slots }: { readonly sessionId: string; readonly row: TimelineEntry; readonly slots: ConversationTurnSlots }) {
  const text = useWholeText(row.body.type === "agent" ? row.body.text : null);
  return (
    <div className="tr-conv__reply" data-timeline-id={row.timeline_id}>
      {text !== "" && <ConversationProse text={text} links={slots.links} onReceipt={slots.onReceipt} />}
      <ConversationMediaList sessionId={sessionId} items={mediaOfRow(row)} onOpenMedia={slots.onOpenMedia} words={slots.words} />
    </div>
  );
}

/** Whether a host's node draws anything: null, undefined and a boolean draw nothing in React. */
function drawsSomething(node: ReactNode): boolean {
  return node !== null && node !== undefined && typeof node !== "boolean";
}

function Run({ sessionId, turnKey, run, slots }: {
  readonly sessionId: string; readonly turnKey: string; readonly run: TurnRun; readonly slots: ConversationTurnSlots;
}) {
  const words = slots.runWords(run);
  // The host's lead is asked only for a line that is drawn.
  const lead = words === null ? null : slots.runLead?.(run);
  const [open, setOpen] = useState(false);
  const [rows, setRows] = useState<RunRowsRead | null>(null);
  const keep = slots.keep;
  useEffect(() => (open && keep !== undefined ? keep(sessionId, turnKey) : undefined), [open, keep, sessionId, turnKey]);
  const media = run.media.map((each) => ({ timelineId: each.timeline_id, attachment: each.attachment }));
  const press = () => {
    // Opened again over a first read that failed: read again.
    if (!open) setRows(rowsOnOpening);
    setOpen((now) => !now);
  };
  return (
    <div className="tr-conv__part" data-part="run">
      {words !== null && (
        <button type="button" className="tr-conv__run" aria-expanded={open} onClick={press}>
          {drawsSomething(lead) && <span className="tr-conv__run-lead" aria-hidden="true">{lead}</span>}
          <span className="tr-conv__run-words">{words}</span>
          <span className="tr-conv__chev" aria-hidden="true"><LineChevron /></span>
        </button>
      )}
      {open && words !== null && (
        <ConversationRunRows run={run} rowWords={slots.runRowWords} state={rows} onState={setRows} words={slots.words}
          read={(o, signal) => slots.readRows(sessionId, turnKey, o, signal)} />
      )}
      <ConversationMediaList sessionId={sessionId} items={media} onOpenMedia={slots.onOpenMedia} words={slots.words} />
    </div>
  );
}

/** A compaction: a quiet line, opening to the summary when one was recorded. */
export function ConversationCompaction({ row, words, onReceipt, defaultOpen = false }: {
  readonly row: TimelineEntry; readonly words: string; readonly onReceipt: (message: string) => void;
  readonly defaultOpen?: boolean;
}) {
  const [open, setOpen] = useState(defaultOpen);
  const summary = row.body.type === "summary" ? row.body.text : null;
  if (summary === null) return <p className="tr-conv__quiet tr-conv__compaction" data-timeline-id={row.timeline_id}>{words}</p>;
  return (
    <details className="tr-conv__compaction" data-timeline-id={row.timeline_id} open={open}
      onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary className="tr-conv__quiet">
        <span className="tr-conv__chev" aria-hidden="true"><LineChevron /></span>
        {words}
      </summary>
      {open && (
        <SummaryBody key={summary.type === "member" ? summary.asset.digest : "inline"} canonical={summary}
          messageKey={`conv:${row.timeline_id}`} matched={false} onReceipt={onReceipt} />
      )}
    </details>
  );
}

function Part({ sessionId, turnKey, part, slots }: {
  readonly sessionId: string; readonly turnKey: string; readonly part: TurnPart; readonly slots: ConversationTurnSlots;
}) {
  switch (part.kind) {
    case "reply":
      return <Reply sessionId={sessionId} row={part.row} slots={slots} />;
    case "run":
      return <Run sessionId={sessionId} turnKey={turnKey} run={part.run} slots={slots} />;
    case "request": {
      const words = slots.requestWords(part.row);
      return words === null ? null : <p className="tr-conv__quiet tr-conv__request" data-timeline-id={part.row.timeline_id}>{words}</p>;
    }
    case "compaction":
      return <ConversationCompaction row={part.row} words={slots.compactionWords} onReceipt={slots.onReceipt} />;
    default:
      return null;
  }
}

/* ── the turn ────────────────────────────────────────────────────────────── */

export interface ConversationTurnViewProps {
  readonly sessionId: string;
  readonly turn: ConversationTurn;
  /** The turn's place in its session's outline. */
  readonly index: number;
  /** The agent's lead draws on this turn's first part after its prompt. */
  readonly lead: boolean;
  readonly slots: ConversationTurnSlots;
}

function partKey(part: TurnPart, at: number): string {
  return part.kind === "run" ? `run:${part.run.first_ordinal}` : `${part.kind}:${part.row.timeline_id}:${at}`;
}

export const ConversationTurnView = memo(function ConversationTurnView({ sessionId, turn, index, lead, slots }: ConversationTurnViewProps) {
  const parts = knownParts(turn.parts);
  const facts: ConversationTurnFacts = {
    sessionId, turnKey: turn.key, index, outcome: turn.outcome, tools: turn.tools, mcp: turn.mcp,
    firstAt: turn.first_at, lastAt: turn.last_at,
  };
  const outcome = slots.outcomeWords(turn.outcome);
  const guttered = slots.agentLead !== undefined;
  return (
    <ReadingSessionProvider value={sessionId}>
      <div className="tr-conv__turn" data-turn-key={turn.key} data-turn-state={turn.outcome.state}>
        {turn.prompt !== null && <Prompt sessionId={sessionId} turnKey={turn.key} row={turn.prompt} slots={slots} />}
        {(parts.length > 0 || turn.parts_omitted > 0) && (
          <div className="tr-conv__agent" data-gutter={guttered || undefined}>
            {guttered && <div className="tr-conv__lead" aria-hidden="true">{lead ? slots.agentLead : null}</div>}
            <div className="tr-conv__parts">
              {turn.parts_omitted > 0 && <p className="tr-conv__quiet tr-conv__omitted">{slots.words.omittedParts(turn.parts_omitted)}</p>}
              {parts.map((part, at) => (
                <Part key={partKey(part, at)} sessionId={sessionId} turnKey={turn.key} part={part} slots={slots} />
              ))}
            </div>
          </div>
        )}
        {outcome !== null && <p className="tr-conv__outcome" data-outcome={turn.outcome.state}>{outcome}</p>}
        {slots.renderAfterTurn?.(facts)}
      </div>
    </ReadingSessionProvider>
  );
});
