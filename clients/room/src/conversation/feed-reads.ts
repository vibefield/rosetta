// What the conversation view's feed reads out of an answer: an error's code
// and words, whether a client has the turn reads, the reply text a turn holds,
// a turn's mark made from its body, the chain's newest turn as a host reads it.
// Pure: no React, no IO, no clock.
import type { ConversationTurn, TurnMark } from "@vibefield/rosetta-protocol";
import type { ConversationLatest, ConversationSessionClient } from "./ports";

/* ── reading an answer ───────────────────────────────────────────────────── */

export function codeOf(error: unknown): string | null {
  const code = typeof error === "object" && error !== null ? (error as { code?: unknown }).code : undefined;
  return typeof code === "string" ? code : null;
}

export function messageOf(error: unknown): string {
  if (error instanceof Error) return error.message;
  const message = typeof error === "object" && error !== null ? (error as { message?: unknown }).message : undefined;
  return typeof message === "string" ? message : String(error);
}

export function isAbort(error: unknown): boolean {
  return typeof error === "object" && error !== null && (error as { name?: unknown }).name === "AbortError";
}

export function hasTurnReads(client: ConversationSessionClient): boolean {
  return (
    typeof client?.subscribeTurns === "function" && typeof client.turnOutline === "function" &&
    typeof client.turns === "function" && typeof client.turnRows === "function"
  );
}

/** A promise of what `read` answers, a throw included. */
export function attempt<T>(read: () => PromiseLike<T> | T): Promise<T> {
  return new Promise<T>((resolve) => resolve(read()));
}

/** UTF-8 bytes of a string, without encoding it. */
export function utf8Length(text: string): number {
  let bytes = 0;
  for (let i = 0; i < text.length; i += 1) {
    const unit = text.charCodeAt(i);
    if (unit < 0x80) bytes += 1;
    else if (unit < 0x800) bytes += 2;
    else if (unit >= 0xd800 && unit < 0xdc00 && i + 1 < text.length) {
      bytes += 4;
      i += 1;
    } else bytes += 3;
  }
  return bytes;
}

/** The reply text a body holds: an inline reply whole, a stored one by the
 * preview it carries. */
export function replyBytesOf(turn: ConversationTurn): number {
  let bytes = 0;
  for (const part of turn.parts) {
    if (part.kind !== "reply") continue;
    const body = part.row.body;
    if (body.type !== "agent" || body.text === null) continue;
    bytes += utf8Length(body.text.type === "inline" ? body.text.text : body.text.preview);
  }
  return bytes;
}

const PREVIEW_MAX_BYTES = 160;

/** A turn's mark, made from its body, for a turn heard before an outline
 * names it: as the daemon's outline makes it. */
export function markOfTurn(turn: ConversationTurn): TurnMark {
  let preview: string | null = null;
  const prompt = turn.prompt?.body;
  if (prompt?.type === "user" && prompt.text !== null) {
    const text = prompt.text.type === "inline" ? prompt.text.text : prompt.text.preview;
    let bytes = 0;
    let out = "";
    for (const char of text) {
      bytes += utf8Length(char);
      if (bytes > PREVIEW_MAX_BYTES) break;
      out += char;
    }
    preview = out === "" ? null : out;
  }
  let media = 0;
  for (const part of turn.parts) if (part.kind === "run") media += part.run.media.length + part.run.media_omitted;
  return {
    key: turn.key, first_ordinal: turn.first_ordinal, last_ordinal: turn.last_ordinal, first_at: turn.first_at,
    last_at: turn.last_at, preview, state: turn.outcome.state, media,
  };
}

export function sameStructure(a: readonly TurnMark[], b: readonly TurnMark[]): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i += 1) if (a[i]!.key !== b[i]!.key || a[i]!.first_at !== b[i]!.first_at) return false;
  return true;
}

export function latestOf(sessionId: string, turn: ConversationTurn): ConversationLatest {
  let replies = 0;
  let lastReplyOrdinal: number | null = null;
  for (const part of turn.parts) {
    if (part.kind !== "reply") continue;
    replies += 1;
    lastReplyOrdinal = part.row.ordinal;
  }
  return {
    sessionId, turnKey: turn.key, firstAt: turn.first_at, replies, lastReplyOrdinal, outcome: turn.outcome,
    running: turn.outcome.state === "open" || turn.running > 0,
  };
}

export function sameLatest(a: ConversationLatest | null, b: ConversationLatest | null): boolean {
  if (a === null || b === null) return a === b;
  return (
    a.sessionId === b.sessionId && a.turnKey === b.turnKey && a.firstAt === b.firstAt && a.replies === b.replies &&
    a.lastReplyOrdinal === b.lastReplyOrdinal && a.running === b.running && a.outcome.state === b.outcome.state &&
    a.outcome.reason === b.outcome.reason && a.outcome.at === b.outcome.at
  );
}
