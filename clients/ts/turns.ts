// A session read by turns over the session socket's turns view
// (`/ws/sessions/{id}?view=turns`): one snapshot of the newest turns, then
// each turn that changed or arrived, replaced by its key. A turn is the
// daemon's digest (crates/store/src/turn_read.rs); nothing here re-derives
// one from rows. The REST reads that go with it are RosettaClient's `turns`,
// `turnOutline` and `turnRows`.

import type { ApiError } from "./generated/ApiError";
import type { ConversationTurn } from "./generated/ConversationTurn";
import type { ErrorCode } from "./generated/ErrorCode";
import type { ServerFrame } from "./generated/ServerFrame";
import type { TimelineEntry } from "./generated/TimelineEntry";
import type { TurnMark } from "./generated/TurnMark";
import type { TurnOutline } from "./generated/TurnOutline";
import type { RosettaClient, SubscriptionStatus } from "./client";
import { BaseSubscription, type SubscriptionTransport } from "./subscription.js";

/**
 * The daemon has no turn reads: it predates them. A turn route answered as a
 * route the daemon does not know (a 401 `wrong-route` to a grant, a 404 with
 * no error code to the bearer), or a turns socket answered with a timeline
 * snapshot. A 404 `not_found` is a missing session or turn, never this.
 */
export class TurnsUnsupportedError extends Error {
  constructor(message = "This daemon does not read sessions by turns.", options?: ErrorOptions) {
    super(message, options);
    this.name = "TurnsUnsupportedError";
  }
}

export type TurnsSubscriptionHandlers = {
  /** The newest turns, oldest first; the session's outline when it was asked
   * for. `withheld` is the frame's own: the session is not readable yet, so no
   * turn is not an empty conversation. */
  onSnapshot?(s: {
    turns: ConversationTurn[];
    outline: TurnOutline | null;
    watermark: string;
    moreBefore: boolean;
    withheld: boolean;
  }): void;
  /** A turn that changed or arrived, whole. */
  onTurn?(t: ConversationTurn): void;
  /** The session is read again: held turns stay until the next snapshot. */
  onReset?(): void;
  onStatus?(s: SubscriptionStatus): void;
  onError?(e: ApiError | TurnsUnsupportedError): void;
};

/** `TURN_PREVIEW_MAX_BYTES` of the store's turn read. */
const PREVIEW_MAX_BYTES = 160;

/** At most `max` UTF-8 bytes of `text`, cut on a character boundary; null
 * when nothing is left. The store cuts an outline's previews the same way. */
function cutUtf8(text: string, max: number): string | null {
  const bytes = new TextEncoder().encode(text);
  if (bytes.length <= max) return text === "" ? null : text;
  let cut = max;
  // A continuation byte (10xxxxxx) is never a character's first.
  while (cut > 0 && ((bytes[cut] ?? 0) & 0xc0) === 0x80) cut -= 1;
  return cut === 0 ? null : new TextDecoder().decode(bytes.subarray(0, cut));
}

/** A prompt's words, as an outline previews them: a person's text, inline or
 * a stored member's own preview. Another opener has none to read here. */
function promptText(prompt: TimelineEntry | null): string | null {
  if (prompt === null || prompt.body.type !== "user" || prompt.body.text === null) return null;
  const text = prompt.body.text;
  return text.type === "inline" ? text.text : text.type === "member" ? text.preview : null;
}

/** The outline's mark of a turn, made from the turn itself. Exact but for
 * `media` when the turn left parts out (their runs' media are not on it). */
function markOf(turn: ConversationTurn): TurnMark {
  let media = 0;
  for (const part of turn.parts) {
    if (part.kind === "run") media += part.run.media.length + part.run.media_omitted;
  }
  const text = promptText(turn.prompt);
  return {
    key: turn.key,
    first_ordinal: turn.first_ordinal,
    last_ordinal: turn.last_ordinal,
    first_at: turn.first_at,
    last_at: turn.last_at,
    preview: text === null ? null : cutUtf8(text, PREVIEW_MAX_BYTES),
    state: turn.outcome.state,
    media,
  };
}

function sameMark(a: TurnMark, b: TurnMark): boolean {
  return (
    a.key === b.key && a.first_ordinal === b.first_ordinal && a.last_ordinal === b.last_ordinal &&
    a.first_at === b.first_at && a.last_at === b.last_at && a.preview === b.preview &&
    a.state === b.state && a.media === b.media
  );
}

/** The outline with a turn that changed or arrived: a new key newer than every
 * mark grows it by the turn's mark; a known key's mark takes the turn's range,
 * bounds and state, and keeps the preview the daemon read. Unchanged, the same
 * object. */
function outlineWith(outline: TurnOutline, turn: ConversationTurn): TurnOutline {
  const index = outline.turns.findIndex((mark) => mark.key === turn.key);
  const made = markOf(turn);
  if (index < 0) {
    const last = outline.turns.at(-1);
    if (last !== undefined && last.first_ordinal >= turn.first_ordinal) return outline;
    return { ...outline, turns: [...outline.turns, made] };
  }
  const was = outline.turns[index]!;
  const mark: TurnMark = {
    ...made,
    preview: was.preview,
    media: turn.parts_omitted === 0 ? made.media : Math.max(was.media, made.media),
  };
  if (sameMark(mark, was)) return outline;
  const turns = outline.turns.slice();
  turns[index] = mark;
  return { ...outline, turns };
}

function apiErrorOf(error: unknown, fallback: string): ApiError {
  const code =
    typeof error === "object" && error !== null && "code" in error && typeof error.code === "string"
      ? (error.code as ErrorCode)
      : "internal";
  return { code, message: error instanceof Error ? error.message : fallback };
}

type SnapshotFrame = Extract<ServerFrame, { frame: "turns_snapshot" }>;

/** A snapshot waiting for its outline; the frames after it wait with it. */
interface PendingSnapshot {
  readonly frame: SnapshotFrame;
  readonly controller: AbortController;
  readonly queued: ServerFrame[];
}

/**
 * One session's turns, live. Held turns are the last snapshot's, each change
 * replacing its turn by key and each newer key appended; a reset keeps them
 * until the next snapshot replaces them. With `outline`, each snapshot reads
 * the session's outline first and hands it over with the turns, and a turn
 * that arrives grows it by its mark.
 */
export class TurnsSubscription extends BaseSubscription {
  private readonly handlers: TurnsSubscriptionHandlers;
  private readonly client: Pick<RosettaClient, "turnOutline">;
  private readonly sessionId: string;
  private readonly withOutline: boolean;
  private held: ConversationTurn[] = [];
  private heldOutline: TurnOutline | null = null;
  /** The held snapshot's watermark; null before one, and after a reset. */
  private watermark: string | null = null;
  private pending: PendingSnapshot | null = null;

  constructor(
    transport: SubscriptionTransport,
    handlers: TurnsSubscriptionHandlers,
    client: Pick<RosettaClient, "turnOutline">,
    sessionId: string,
    outline: boolean,
  ) {
    super(transport);
    this.handlers = handlers;
    this.client = client;
    this.sessionId = sessionId;
    this.withOutline = outline;
    this.start();
  }

  /** The held turns, oldest first. */
  turns(): ConversationTurn[] {
    return this.held.slice();
  }

  /** The outline as the last snapshot read it, grown since; null unless asked for. */
  outline(): TurnOutline | null {
    return this.heldOutline;
  }

  protected dispose(): void {
    this.abandon();
  }

  /** A snapshot whose socket closed before its outline was read is not held:
   * the read is dropped, and with it the position, so the next connection
   * asks for a fresh snapshot. A reset the reader was owed was said when the
   * snapshot came. */
  protected disconnected(): void {
    if (this.pending === null) return;
    this.abandon();
    this.stamp = null;
  }

  private abandon(): void {
    this.pending?.controller.abort();
    this.pending = null;
  }

  /** A reset: what is held stays, and the reader hears it once. */
  protected invalidate(): void {
    this.abandon();
    if (this.watermark === null) return;
    this.watermark = null;
    this.handlers.onReset?.();
  }

  protected handleFrame(frame: ServerFrame): void {
    if (
      this.pending !== null &&
      frame.frame !== "turns_snapshot" &&
      frame.frame !== "resync" &&
      frame.frame !== "timeline_snapshot"
    ) {
      this.pending.queued.push(frame);
      return;
    }
    switch (frame.frame) {
      case "turns_snapshot":
        this.invalidate();
        // A reader that closed in its onReset is handed nothing more.
        if (this.closed) break;
        if (this.withOutline) this.readOutline(frame);
        else this.snapshot(frame, null);
        break;
      case "turn_changed":
        this.turn(frame.turn);
        if (frame.stamp !== null && !this.closed) {
          this.stamp = frame.stamp;
          this.live();
        }
        break;
      case "caught_up":
        this.stamp = frame.stamp;
        this.live();
        break;
      case "resync":
        this.stamp = null;
        this.invalidate();
        if (!this.closed) this.setStatus("resyncing");
        break;
      case "timeline_snapshot":
        // A daemon before the turns view answers this socket as a timeline.
        this.handlers.onError?.(
          new TurnsUnsupportedError("This daemon answered a turns socket with a timeline: it has no turns view."),
        );
        this.close();
        break;
      default:
        break;
    }
  }

  private snapshot(frame: SnapshotFrame, outline: TurnOutline | null): void {
    this.held = frame.turns.slice();
    this.heldOutline = outline;
    this.watermark = frame.watermark;
    this.stamp = frame.stamp;
    this.handlers.onSnapshot?.({
      turns: this.turns(),
      outline,
      watermark: frame.watermark,
      moreBefore: frame.more_before,
      withheld: frame.withheld,
    });
    if (!this.closed) this.live();
  }

  private turn(turn: ConversationTurn): void {
    const index = this.held.findIndex((held) => held.key === turn.key);
    if (index >= 0) this.held[index] = turn;
    else if (this.held.every((held) => held.first_ordinal < turn.first_ordinal)) this.held.push(turn);
    if (this.heldOutline !== null) this.heldOutline = outlineWith(this.heldOutline, turn);
    this.handlers.onTurn?.(turn);
  }

  /** Read the outline for this snapshot, then hand both over, then the frames
   * that came meanwhile. An outline that cannot be read is said, and the next
   * connection, after the socket's backoff, asks for a fresh snapshot. */
  private readOutline(frame: SnapshotFrame): void {
    const pending: PendingSnapshot = { frame, controller: new AbortController(), queued: [] };
    this.pending = pending;
    this.client.turnOutline(this.sessionId, pending.controller.signal).then(
      (outline) => {
        if (this.pending !== pending || this.closed) return;
        this.pending = null;
        try {
          this.snapshot(frame, outline);
          for (const queued of pending.queued) {
            if (this.closed || this.pending !== null) break;
            this.handleFrame(queued);
          }
        } catch (error) {
          this.fail(apiErrorOf(error, "Invalid daemon frame"));
        }
      },
      (error: unknown) => {
        if (this.pending !== pending || this.closed) return;
        this.pending = null;
        if (error instanceof TurnsUnsupportedError) {
          this.handlers.onError?.(error);
          this.close();
          return;
        }
        this.fail(apiErrorOf(error, "The session's outline could not be read"));
      },
    );
  }

  private fail(error: ApiError): void {
    this.stamp = null;
    this.handlers.onError?.(error);
    this.reconnect();
  }

  protected flushChanges(): void {}
  protected onStatus(status: SubscriptionStatus): void {
    this.handlers.onStatus?.(status);
  }
  protected onError(error: ApiError): void {
    this.handlers.onError?.(error);
  }
}
