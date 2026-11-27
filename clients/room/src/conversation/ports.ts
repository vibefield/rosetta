// The conversation view's doors and props. The view reads one conversation by
// turns, over a chain of sessions, through ports a host hands it, and lets the
// host place its own items, words and drawings in named slots. Types only, but
// for one helper that reads an error: nothing here dials, draws or keeps.
import type {
  ApiError,
  AssetRef,
  AttachmentRef,
  ConversationTurn,
  McpCalls,
  SubscriptionStatus,
  TimelineEntry,
  TimelinePage,
  TurnOutcome,
  TurnOutline,
  TurnPage,
  TurnRun,
} from "@vibefield/rosetta-protocol";
import type { ReactNode, Ref } from "react";
import type { AssetSource } from "../ports";

/**
 * What a turns subscription tells its reader: one snapshot of the newest turns
 * (with the session's outline when it was asked for), then each turn that
 * changed or arrived, a reset whenever the session must be read again, its
 * status, and its errors.
 *
 * The TypeScript client declares the same handlers beside its turn methods;
 * until a client that has them is in use this copy stands for them, and the
 * client's own type replaces it. Its one difference: `onError` takes any
 * `Error`, so the client's "turns unsupported" error, which this copy cannot
 * import, is told by its `name` (`isTurnsUnsupported`).
 */
export type TurnsSubscriptionHandlers = {
  /** `withheld`: the session is not readable yet, so no turn is not an empty conversation. */
  onSnapshot?(s: { turns: ConversationTurn[]; outline: TurnOutline | null; watermark: string; moreBefore: boolean; withheld: boolean }): void;
  onTurn?(t: ConversationTurn): void;
  /** Held turns stay until the next snapshot. */
  onReset?(): void;
  onStatus?(s: SubscriptionStatus): void;
  onError?(e: ApiError | Error): void;
};

/** The `name` the client's error carries when a daemon has no turn reads: a
 * daemon before them answers a turn route as it answers any route it does not
 * know, and a turns socket with a timeline snapshot. */
export const TURNS_UNSUPPORTED_ERROR = "TurnsUnsupportedError";

/** True for the client's "this daemon has no turn reads" error, told by its
 * name so that no import of the client's class is needed. */
export function isTurnsUnsupported(error: unknown): boolean {
  return error instanceof Error && error.name === TURNS_UNSUPPORTED_ERROR;
}

/** What the view asks of ONE session. A RosettaClient is one once it reads
 * turns: a compile check holds the two together from then on. */
export interface ConversationSessionClient {
  subscribeTurns(sessionId: string, h: TurnsSubscriptionHandlers, o?: { limit?: number; outline?: boolean }): { close(): void };
  turnOutline(sessionId: string, signal?: AbortSignal): Promise<TurnOutline>;
  turns(sessionId: string, o?: { limit?: number; before?: number; since?: number; watermark?: string }, signal?: AbortSignal): Promise<TurnPage>;
  turnRows(sessionId: string, key: string, o?: { first?: number; last?: number; limit?: number; cursor?: string }, signal?: AbortSignal): Promise<TimelinePage>;
  readAsset(asset: AssetRef, signal?: AbortSignal): Promise<Uint8Array>;
  readTextAsset(asset: AssetRef, signal?: AbortSignal): Promise<string>;
}

/**
 * Opens one session for the view. `open` may answer at once or with a promise
 * (a host that must ask for a credential first). The view opens each session
 * once, for its turn reads and its parts together, and follows every `open`
 * with exactly one `close`.
 */
export interface ConversationSessionPort {
  open(sessionId: string): ConversationSessionClient | PromiseLike<ConversationSessionClient>;
  close(sessionId: string): void;                    // every open is followed by exactly one close
}

/** One thing the host places among the turns by its time: `side` says whose it
 * is, for the agent's lead. */
export interface ConversationHostItem { readonly key: string; readonly at: number; readonly side: "agent" | "person" | "none" }

/** A turn's prompt, as the host may draw it instead of the view's own bubble.
 * `text` is the words the bubble draws: for a prompt stored as a member (past
 * the store's inline size), its preview until the whole text is read, then the
 * whole; the host is asked again when it lands. */
export interface ConversationPrompt { sessionId: string; turnKey: string; row: TimelineEntry; text: string; at: number | null }

/** A turn's facts, for a node the host draws after it. `index` is the turn's
 * place in its session's outline. */
export interface ConversationTurnFacts { sessionId: string; turnKey: string; index: number; outcome: TurnOutcome;
  tools: number; mcp: readonly McpCalls[]; firstAt: number | null; lastAt: number | null }

/** The chain's newest turn, as a host's tail and items read it. */
export interface ConversationLatest { sessionId: string; turnKey: string; firstAt: number | null; replies: number;
  lastReplyOrdinal: number | null; outcome: TurnOutcome; running: boolean }

/** Why the view cannot read: the client has no turn reads, or the port
 * refused or closed the session with its own words. */
export type ConversationUnavailable = { kind: "unsupported" } | { kind: "refused" | "closed"; message: string };

/** A picture or a video the reader pressed. */
export interface ConversationMedia { sessionId: string; timelineId: string; attachment: AttachmentRef }

/**
 * The lines the view draws inside a turn that a host may say in its own words.
 * Each is the WHOLE line: the view adds nothing to it. A host passes any of
 * them as `words`; the rest are rosetta's own.
 */
export interface ConversationViewWords {
  /** A run's rows while they are read. */
  runReading: string;
  /** A run's rows could not be read. Handed the read's own reason, which the
   * line may leave out; rosetta's says it after its own words. */
  runFailed(reason: string): string;
  /** The press that reads a run's earlier rows. */
  runEarlier: string;
  /** A turn's oldest parts, `count` of them, that its read left out. */
  omittedParts(count: number): string;
  /** A picture that could not be loaded, and the press that tries again. */
  mediaFailed: string;
  mediaRetry: string;
  /** A video's play, spoken before its facts: "‹play›, ‹name› · ‹length› · ‹size›". */
  mediaPlay: string;
}

export interface ConversationViewProps<I extends ConversationHostItem = ConversationHostItem> {
  sessionPort: ConversationSessionPort;
  assets: AssetSource;
  host?: { copyText?: (text: string) => Promise<void>; homeDir?: string | null } | null;
  chain: readonly string[];                          // rosetta session ids, oldest first
  items?: readonly I[];
  renderItem?(item: I, place: { lead: boolean; latest: ConversationLatest | null }): ReactNode;
  renderPrompt?(prompt: ConversationPrompt, drawn: ReactNode): ReactNode;
  renderAfterTurn?(turn: ConversationTurnFacts): ReactNode;
  renderBoundary?(b: { before: string | null; after: string }): ReactNode;   // before null = the chain's top
  agentLead?: ReactNode;
  runWords?(run: TurnRun): string | null;            // null hides the line
  /** A node drawn before a run line's words, inside the line, in a span of its own that assistive tech skips (the
   * words carry the meaning). Absent, or null for a run, draws nothing there and the line is as without it. */
  runLead?(run: TurnRun): ReactNode;
  runRowWords?(row: TimelineEntry): { words: string; detail?: string } | null;
  requestWords?(row: TimelineEntry): string | null;
  outcomeWords?(outcome: TurnOutcome): string | null;
  compactionWords?: string;
  dayWords?(at: number): string;
  /** The lines of a turn's runs, parts and media in the host's words, each whole. */
  words?: Partial<ConversationViewWords>;
  links?: "open" | "inert";                          // default "open"
  onOpenMedia?(media: ConversationMedia): void;
  head?: ReactNode; foot?: ReactNode;
  tail?: ReactNode | ((latest: ConversationLatest | null) => ReactNode);
  empty?: ReactNode; reading?: ReactNode; catchingUp?: ReactNode;
  unavailable?(reason: ConversationUnavailable): ReactNode;
  onLatest?(latest: ConversationLatest | null): void;
  onAway?(away: boolean, unseen: number): void;
  label?: string;
  ref?: Ref<ConversationViewHandle>;
}

/** What a host may ask of a mounted view. `jumpTo` answers true once the
 * turn's row is placed, false when it is not in the chain or its row could not
 * be placed (a row merely drawn is not placed). */
export interface ConversationViewHandle {
  scrollToLatest(): void;
  jumpTo(target: { sessionId: string; turnKey: string } | { sessionId: string; ordinal: number }): Promise<boolean>;
}
