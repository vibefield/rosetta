// The document as turns — §03's anatomy.
//
// A turn is one prompt and everything that answered it until the next prompt.
// T-1: the prompt is the ONLY filled container in the document; the reply is
// bare and the machinery is typography on a rail. T-4: one head per reply, with
// every later segment still pointable-at through its own row.
//
// Group kinds decide what opens a turn (`docs/ARCHITECTURE.md`: every entry
// belongs to a deterministic causal group, and its derivation exists precisely
// so a client never presents an inferred boundary as source evidence):
//
//   · `human_turn`       opens a turn. The row is the prompt.
//   · `parent_invocation` opens a turn, flagged `fromParent` — inside a
//     subthread the objective the parent sent IS the prompt, and it is drawn as
//     one (§03 F draws the child run headed by its own mark and range).
//   · `agent_cycle`      answers. Never opens a turn.
//   · `system_cycle`     answers — a lifecycle record is part of the reply it
//     happened inside, and every Notice is a hairline marker (§03 G).
//   · `synthetic`        answers. The group carries NO native evidence of a
//     boundary (it is the fallback in `crates/core/src/ops.rs`), and on today's
//     daemon it is the commonest kind of all: 2,748 rows across 38 sessions.
//     Cutting a turn on a group the source could not prove would be inventing
//     structure, so these rows keep their ordinal position and nothing more.
//
// One honest override: a `user` body ALWAYS opens a turn whatever its group
// says, because the projection contract is that `user` means human-authored
// prose — tool results, developer prompts and environment injections cannot
// become one. A person speaking is the document's structure.
import type {
  AttachmentKind,
  AttachmentRef,
  CanonicalText,
  CitationRef,
  CollaborationEvent,
  Notice,
  SummaryPurpose,
  TimelineEntry,
} from "@vibefield/rosetta-protocol";
import type { LedgerLine, RunOther, RunSummary } from "./ledger";
import { ledgerLines, runSummary } from "./ledger";
import { withinPromptCluster } from "./sittings";
import type { LedgerContext } from "./vocabulary";
import {
  canonicalText,
  citationLabel,
  noticeText,
  stampSpan,
} from "./vocabulary";

/* ── attachments ─────────────────────────────────────────────────────────── */

/** One image/attachment occurrence, including unavailable bytes. */
export interface AttachmentFact {
  readonly key: string;
  readonly kind: AttachmentKind;
  readonly name: string | null;
  readonly mediaType: string | null;
  readonly byteLen: number | null;
  readonly width: number | null;
  readonly height: number | null;
  readonly missing: boolean;
  readonly ref: AttachmentRef | null;
  readonly caption: string;
}

function mediaShortName(mediaType: string | null, name: string | null): string | null {
  if (mediaType !== null && mediaType !== "") {
    const subtype = mediaType.split("/").at(-1) ?? mediaType;
    return subtype.replace(/^x-/, "").toUpperCase();
  }
  const extension = name === null ? null : /\.([A-Za-z0-9]{1,5})$/.exec(name);
  if (extension === null) return null;
  const upper = extension[1]!.toUpperCase();
  return upper === "JPG" ? "JPEG" : upper;
}

function caption(width: number | null, height: number | null, type: string | null): string {
  const size = width !== null && height !== null ? `${width}×${height}` : null;
  return [size, type].filter((piece): piece is string => piece !== null).join(" · ");
}

function factFromRef(ref: AttachmentRef): AttachmentFact {
  const name = ref.name;
  const type = mediaShortName(ref.media_type, name);
  return {
    key: ref.id,
    kind: ref.kind,
    name,
    mediaType: ref.media_type,
    byteLen: ref.byte_len,
    width: ref.dimensions?.width ?? null,
    height: ref.dimensions?.height ?? null,
    missing: ref.source.type !== "asset",
    ref,
    caption: caption(ref.dimensions?.width ?? null, ref.dimensions?.height ?? null, type),
  };
}

/** Native wrappers and image grammar belong to adapters, never the renderer. */
export function readAttachments(
  text: string | null,
  refs: readonly AttachmentRef[],
): { text: string | null; attachments: AttachmentFact[] } {
  return { text: text?.trim() ? text : null, attachments: refs.map(factFromRef) };
}

export interface AttachmentMention {
  readonly start: number;
  readonly end: number;
  readonly target: AttachmentFact;
}

/** Exact canonical Unicode-scalar spans, converted once to JS string offsets.
 * Missing images retain their link; undocumented numbering stays plain text. */
export function attachmentMentions(text: string, attachments: readonly AttachmentFact[]): readonly AttachmentMention[] {
  if (!attachments.some(fact => fact.ref?.message_ranges?.length)) return [];
  const offsets = [0];
  let offset = 0;
  for (const char of text) { offset += char.length; offsets.push(offset); }
  const mentions: AttachmentMention[] = [];
  for (const target of attachments) {
    if (target.kind !== "image") continue;
    for (const range of target.ref?.message_ranges ?? []) {
      if (!Number.isInteger(range.start) || !Number.isInteger(range.end) || range.start < 0 || range.end <= range.start || range.end >= offsets.length) continue;
      mentions.push({ start: offsets[range.start]!, end: offsets[range.end]!, target });
    }
  }
  mentions.sort((a, b) => a.start - b.start);
  return mentions.filter((mention, index) => !mentions.some((other, otherIndex) =>
    index !== otherIndex && other.start < mention.end && mention.start < other.end));
}

/* ── the prompt ──────────────────────────────────────────────────────────── */

// A local command as the reader typed it: one line, a leading slash, a name.
const LOCAL_COMMAND = /^\/[A-Za-z][\w:.-]*(?:\s+\S.*)?$/;

export interface LocalSetting {
  readonly kind: "model" | "effort";
  readonly label: "Model" | "Effort";
  readonly value: string;
}

export interface Prompt {
  readonly key: string;
  readonly row: TimelineEntry;
  /** The prompt row plus an absorbed `command_output` notice — the pair is one
   * object (§03 H), so the marker never draws twice. */
  readonly rows: readonly TimelineEntry[];
  readonly at: number | null;
  readonly text: string | null;
  readonly attachments: readonly AttachmentFact[];
  /** Draw a pill, not a panel: this prompt is a local command. */
  readonly isCommand: boolean;
  readonly command: string | null;
  /** The command's reply, riding beside the pill in the caption ramp. */
  readonly commandOutput: string | null;
  readonly commandOutputRow: TimelineEntry | null;
  /** A successful local setting change, reduced to label + canonical value. */
  readonly setting: LocalSetting | null;
  /** The parent session sent this, not a person (`parent_invocation`). */
  readonly fromParent: boolean;
  /** Machine-delivered context has prompt semantics but never human styling. */
  readonly machine: MachinePrompt | null;
}

export interface MachinePrompt {
  readonly label: string;
  readonly sender: string | null;
}

function looksLocalCommand(text: string | null): boolean {
  if (text === null) return false;
  const trimmed = text.trim();
  return !trimmed.includes("\n") && LOCAL_COMMAND.test(trimmed);
}

/** Project a normalized setting value into the two words the reader needs.
 * Diagnostics deliberately fail this predicate and retain the generic command
 * treatment, so compact presentation never conceals a rejected command. */
export function localSetting(
  command: string | null,
  output: string | null,
): LocalSetting | null {
  if (command === null || output === null) return null;
  const value = output.trim();
  if (value === "" || value.includes("\n") || value.length > 96) return null;

  const name = command.trim().split(/\s+/, 1)[0]?.toLowerCase();
  if (name === "/effort") {
    return /^[a-z][\w-]*$/i.test(value)
      ? { kind: "effort", label: "Effort", value }
      : null;
  }
  if (name === "/model") {
    return /^(?:set|invalid|unknown|error|failed|usage)\b/i.test(value)
      ? null
      : { kind: "model", label: "Model", value };
  }
  return null;
}

/* ── segments ────────────────────────────────────────────────────────────── */

export type Segment =
  | {
      readonly kind: "prose";
      readonly key: string;
      readonly row: TimelineEntry;
      readonly at: number | null;
      readonly text: string | null;
      readonly attachments: readonly AttachmentFact[];
      readonly citations: readonly CitationRef[];
      readonly citationLabels: readonly string[];
    }
  | {
      readonly kind: "thinking";
      readonly key: string;
      readonly row: TimelineEntry;
      readonly at: number | null;
      readonly text: string;
      /** From adjacent stamps — what `more · reasoning, 12s` states. */
      readonly spanMs: number | null;
    }
  | {
      readonly kind: "ledger";
      readonly key: string;
      readonly at: number | null;
      /** Every row in the run, in order: the tool rows and the thoughts,
       * notices and summaries between them (R-1). */
      readonly rows: readonly TimelineEntry[];
      /** The tool lines, folded (T-3) — what the sentence counts and what the
       * worker subthreads hang from. */
      readonly lines: readonly LedgerLine[];
      /** The ladder, in order. */
      readonly members: readonly LedgerMember[];
      readonly summary: RunSummary;
    }
  | {
      readonly kind: "marker";
      readonly key: string;
      readonly row: TimelineEntry;
      readonly at: number | null;
      readonly notice: Notice;
      readonly text: string;
      /** A runtime error takes red TEXT — still a line, never a filled alarm. */
      readonly tone: "plain" | "failed";
    }
  | {
      readonly kind: "summary";
      readonly key: string;
      readonly row: TimelineEntry;
      readonly at: number | null;
      readonly purpose: SummaryPurpose;
      readonly text: string;
    }
  | {
      readonly kind: "compaction";
      readonly key: string;
      readonly row: TimelineEntry;
      /** The summary and, when proven, its neighboring boundary, in order. */
      readonly rows: readonly TimelineEntry[];
      readonly at: number | null;
      readonly text: CanonicalText;
    }
  | {
      readonly kind: "collaboration";
      readonly key: string;
      readonly row: TimelineEntry;
      readonly at: number | null;
      readonly event: CollaborationEvent;
    };

/**
 * One drawn member of a run's ladder: a tool line, or the thought, notice or
 * summary that happened between two lines. Inside the ladder each keeps the
 * form it had as a segment; only the run's head is new (transcript-fold).
 */
export type LedgerMember =
  | { readonly kind: "line"; readonly key: string; readonly line: LedgerLine }
  | Extract<Segment, { kind: "thinking" | "marker" | "summary" }>;

/* ── the head ────────────────────────────────────────────────────────────── */

/** A reply's list-price cost (§4.1.3). `microUsd` is null when nothing in the
 * reply could be priced; `partial` when some of its usage could not be. */
export interface ResponseCost {
  readonly microUsd: number | null;
  readonly partial: boolean;
}

export interface ResponseHead {
  /** The model the reply opened with. A mid-reply change is a `model_changed`
   * marker in the segments, never a second head (§05 draws exactly that). */
  readonly model: string | null;
  readonly effort: string | null;
  /** Reported tokens across the reply's response groups. Null means the agent
   * never reported any, which must never be coerced to zero. */
  readonly tokens: number | null;
  /** List-price cost of the reply's usage; null when it carried none. */
  readonly cost: ResponseCost | null;
  readonly startedAt: number | null;
  readonly endedAt: number | null;
  readonly spanMs: number | null;
}

export interface Turn {
  /** Stable across renders: the prompt's `timeline_id`, else the first row's. */
  readonly key: string;
  readonly prompt: Prompt | null;
  /** One head per reply (T-4). Null when nothing agent-authored answered. */
  readonly head: ResponseHead | null;
  readonly segments: readonly Segment[];
  /** Where the eyebrow belongs: the index of the first agent-authored segment,
   * so a leading marker is not drawn under a head it does not belong to. */
  readonly headIndex: number;
  /** Every row in the turn, in order — anchors, focus landing, watermark. */
  readonly rows: readonly TimelineEntry[];
  readonly at: number | null;
  /** §07: this successful human setting command joins the previous setting
   * command's compact group. Conversational and parent-agent prompts are
   * always standalone turns. */
  readonly clusteredWithPrevious: boolean;
}

export interface DocumentOptions {
  /** Paths draw relative to the session's own cwd, then home-relative. */
  readonly context?: LedgerContext;
  /** Team child rows interleaved into their parent's shared chronology. Their
   * native parent-invocation group must not masquerade as a human turn here. */
  readonly sharedCollaborationSessionIds?: ReadonlySet<string>;
  /** Rows that begin a new sitting (§07). A run never straddles a pill, so it
   * is cut before each of these; `document-model.ts` supplies them. */
  readonly cutBefore?: ReadonlySet<string>;
}

function opensTurn(row: TimelineEntry, options: DocumentOptions): boolean {
  if (row.body.type === "user") return true;
  if (
    row.body.type === "collaboration" &&
    options.sharedCollaborationSessionIds?.has(row.session_id) === true
  ) {
    return false;
  }
  return row.body.type === "collaboration" &&
    (row.group.kind === "human_turn" || row.group.kind === "parent_invocation");
}

function isAgentAuthored(row: TimelineEntry): boolean {
  switch (row.body.type) {
    case "agent":
    case "thinking":
    case "tool_use":
      return true;
    case "summary":
      return row.body.purpose !== "compaction";
    case "collaboration":
    case "user":
    case "notice":
      return false;
  }
}

/** Every usage record in the reply, summed. A record sits on exactly one row
 * (a response's usage on its first projectable row, a multi-step message's
 * steps each on their own), and the six buckets are mutually exclusive
 * (ARCHITECTURE §4.1.3), so the sum is the reply's total and the heads add up
 * to the same figure as every aggregate. */
function reportedTokens(rows: readonly TimelineEntry[]): number | null {
  let total = 0;
  let reported = false;
  for (const row of rows) {
    const parts = [
      row.usage.input,
      row.usage.output,
      row.usage.cache_read,
      row.usage.cache_write,
      row.usage.cache_write_1h,
      row.usage.thinking,
    ];
    if (parts.every((value) => value === null || value === undefined)) continue;
    reported = true;
    total += parts.reduce<number>((sum, value) => sum + (value ?? 0), 0);
  }
  return reported ? total : null;
}

/** A record whose prompt was recorded but whose output never was: its price
 * is a lower bound (a streamed reply that never got its final usage record). */
function outputUnrecorded(row: TimelineEntry): boolean {
  const usage = row.usage;
  const prompt = [usage.input, usage.cache_read, usage.cache_write, usage.cache_write_1h];
  return prompt.some((value) => value !== null && value !== undefined)
    && (usage.output === null || usage.output === undefined);
}

/** The reply's list-price cost from each row's read-time `cost`. Partial when
 * any usage-bearing row could not be priced or its output was never recorded;
 * null when no row carried usage. */
function reportedCost(rows: readonly TimelineEntry[]): ResponseCost | null {
  let microUsd: number | null = null;
  let partial = false;
  let reported = false;
  for (const row of rows) {
    const cost = row.cost;
    if (cost === undefined || cost === null) continue;
    reported = true;
    if (cost.status === "priced") {
      microUsd = (microUsd ?? 0) + cost.micro_usd;
      if (outputUnrecorded(row)) partial = true;
    } else partial = true;
  }
  return reported ? { microUsd, partial } : null;
}

function buildPrompt(
  row: TimelineEntry,
  outputRow: TimelineEntry | null,
): Prompt {
  const body = row.body;
  const collaboration = body.type === "collaboration" ? body.event : null;
  const rawText =
    body.type === "user" && body.text !== null
      ? canonicalText(body.text)
      : collaboration?.body !== null && collaboration?.body !== undefined
        ? canonicalText(collaboration.body)
        : (collaboration?.summary ?? null);
  const refs = body.type === "user" ? body.attachments : [];
  const { text, attachments } = readAttachments(rawText, refs);
  const isCommand = body.type === "user" && attachments.length === 0 && looksLocalCommand(text);
  const output =
    outputRow !== null && outputRow.body.type === "notice"
      ? canonicalText(
          outputRow.body.notice.type === "command_output"
            ? outputRow.body.notice.output
            : { type: "inline", text: "" },
        )
      : null;
  const command = isCommand && text !== null ? text.trim() : null;
  const commandOutput = output === null || output === "" ? null : output;
  return {
    key: row.timeline_id,
    row,
    rows: outputRow === null ? [row] : [row, outputRow],
    at: row.at,
    text,
    attachments,
    isCommand,
    command,
    commandOutput,
    commandOutputRow: outputRow,
    setting: localSetting(command, commandOutput),
    fromParent: row.group.kind === "parent_invocation",
    machine:
      collaboration === null
        ? null
        : {
            label:
              collaboration.kind === "assignment"
                ? "Assignment"
                : collaboration.channel === "coordinator"
                  ? "Coordinator follow-up"
                  : collaboration.channel === "peer"
                    ? "Peer message"
                    : "Team message",
            sender: collaboration.sender,
          },
  };
}

function thinkingSegment(
  row: TimelineEntry,
  nextAtOf: (row: TimelineEntry) => number | null,
): Extract<Segment, { kind: "thinking" }> | null {
  if (row.body.type !== "thinking") return null;
  const text = canonicalText(row.body.text);
  if (text.trim() === "") return null;
  const next = nextAtOf(row);
  return {
    kind: "thinking",
    key: row.timeline_id,
    row,
    at: row.at,
    text,
    spanMs: row.at !== null && next !== null && next > row.at ? next - row.at : null,
  };
}

/** A row the fold draws nothing for: a turn's end whose outcome is finished.
 * Whoever anchors a line or a count on a row asks this first (`activityCuts`,
 * the tail's arrivals, the sittings), so no line or count is anchored on a
 * finished end. */
export function drawsNoMarker(row: TimelineEntry): boolean {
  return row.body.type === "notice" && row.body.notice.type === "turn_ended" &&
    row.body.notice.outcome === "finished";
}

/** A notice row's hairline marker. A turn that finished draws none: its reply is
 * there, so the end says nothing more. The fold skips a null segment before it
 * cuts a run, so such a row adds nothing to a run and counts nothing; a cut its
 * caller places on the row (`cutBefore`) still closes the run there. A failed
 * end, a stopped end and an outcome this reader does not know are drawn as ever. */
function markerSegment(row: TimelineEntry): Extract<Segment, { kind: "marker" }> | null {
  if (row.body.type !== "notice" || drawsNoMarker(row)) return null;
  const notice = row.body.notice;
  return {
    kind: "marker",
    key: row.timeline_id,
    row,
    at: row.at,
    notice,
    text: noticeText(notice),
    tone:
      notice.type === "runtime_error" ||
      (notice.type === "turn_ended" && notice.outcome === "failed") ||
      (notice.type === "async_task" && ["failed", "denied", "timed_out"].includes(notice.status))
        ? "failed"
        : "plain",
  };
}

function summarySegment(row: TimelineEntry): Extract<Segment, { kind: "summary" }> | null {
  if (row.body.type !== "summary") return null;
  const text = canonicalText(row.body.text);
  if (text.trim() === "") return null;
  return {
    kind: "summary",
    key: row.timeline_id,
    row,
    at: row.at,
    purpose: row.body.purpose,
    text,
  };
}

function runOther(member: LedgerMember): RunOther | null {
  switch (member.kind) {
    case "line":
      return null;
    case "thinking":
      return { kind: "thinking", row: member.row };
    case "marker":
      return { kind: "marker", row: member.row, failed: member.tone === "failed" };
    case "summary":
      return { kind: "summary", row: member.row };
  }
}

/** Combine only a direct native parent/child pair. Reversed timestamps are
 * common after compaction; proximity to `/compact` is not evidence of a link.
 * A page or sitting boundary leaves each record independently drawable. */
function compactionPairs(
  rows: readonly TimelineEntry[],
  cutBefore: ReadonlySet<string>,
): Map<string, readonly TimelineEntry[]> {
  const pairs = new Map<string, readonly TimelineEntry[]>();
  // index runs from 1 below rows.length, so index - 1 and index are rows.
  const rowAt = (index: number): TimelineEntry => rows[index]!;
  for (let index = 1; index < rows.length; index += 1) {
    const previous = rowAt(index - 1);
    const current = rowAt(index);
    if (cutBefore.has(current.timeline_id) || previous.session_id !== current.session_id
        || current.ordinal !== previous.ordinal + 1) continue;
    const summary = previous.body.type === "summary" ? previous : current;
    const boundary = summary === previous ? current : previous;
    if (summary.body.type !== "summary" || summary.body.purpose !== "compaction"
        || boundary.body.type !== "notice" || boundary.body.notice.type !== "compaction"
        || boundary.native_id === null || summary.parent_native_id !== boundary.native_id
        || pairs.has(summary.timeline_id) || pairs.has(boundary.timeline_id)) continue;
    const pair = [previous, current];
    pairs.set(summary.timeline_id, pair);
    pairs.set(boundary.timeline_id, pair);
  }
  return pairs;
}

/**
 * The reply's segments. R-1: speech is the boundary — a prose row or a team
 * message closes the run, and everything between two of them (tool rows,
 * thoughts, notices, summaries) is ONE run, in order. Even a lone tool line
 * gets the run's summary fold. A lone thought stays a `thinking` segment,
 * a lone notice a `marker`. A run that holds only notices and summaries has
 * no sentence to close to, so its members stand as
 * their own segments. Compaction recaps (and their paired boundary) stay
 * outside activity folds. A sitting boundary (`cutBefore`) also closes a run,
 * so no run straddles a pill.
 */
function buildSegments(
  rows: readonly TimelineEntry[],
  nextAtOf: (row: TimelineEntry) => number | null,
  context: LedgerContext,
  cutBefore: ReadonlySet<string>,
): Segment[] {
  const segments: Segment[] = [];
  const pairs = compactionPairs(rows, cutBefore);
  let members: LedgerMember[] = [];
  let runRows: TimelineEntry[] = [];
  let tools: TimelineEntry[] = [];
  const flushTools = () => {
    if (tools.length === 0) return;
    for (const line of ledgerLines(tools, context)) {
      members.push({ kind: "line", key: line.key, line });
    }
    tools = [];
  };
  const flushRun = () => {
    flushTools();
    if (members.length === 0) return;
    const folds = members.some((member) => member.kind === "line" || member.kind === "thinking");
    if (!folds || (members.length === 1 && members[0]!.kind !== "line")) {
      // R-2: a lone thought stays a thinking segment, and notices or
      // summaries with nothing to fold around stand as their own markers.
      for (const member of members) if (member.kind !== "line") segments.push(member);
    } else {
      const lines = members.flatMap((member) => (member.kind === "line" ? [member.line] : []));
      const others = members.flatMap((member) => {
        const other = runOther(member);
        return other === null ? [] : [other];
      });
      segments.push({
        kind: "ledger",
        key: runRows[0]!.timeline_id,
        at: firstStamp(runRows),
        rows: runRows,
        lines,
        members,
        summary: runSummary(lines, others),
      });
    }
    members = [];
    runRows = [];
  };

  for (const row of rows) {
    if (cutBefore.has(row.timeline_id)) flushRun();
    switch (row.body.type) {
      case "tool_use":
        if (row.body.tool.action.type === "question") {
          // A question to the reader, and their answer, is speech (R-1): it
          // closes the run before it and stands alone, open, as §04 draws it.
          flushRun();
          tools.push(row);
          runRows.push(row);
          flushRun();
          continue;
        }
        tools.push(row);
        runRows.push(row);
        continue;
      case "thinking": {
        const segment = thinkingSegment(row, nextAtOf);
        if (segment === null) continue;
        flushTools();
        members.push(segment);
        runRows.push(row);
        continue;
      }
      case "notice": {
        if (pairs.has(row.timeline_id)) {
          flushRun();
          continue;
        }
        const segment = markerSegment(row);
        if (segment === null) continue;
        flushTools();
        members.push(segment);
        runRows.push(row);
        continue;
      }
      case "summary": {
        if (row.body.purpose === "compaction") {
          flushRun();
          const paired = pairs.get(row.timeline_id) ?? [row];
          segments.push({
            kind: "compaction",
            key: row.timeline_id,
            row,
            rows: paired,
            at: firstStamp(paired),
            text: row.body.text,
          });
          continue;
        }
        const segment = summarySegment(row);
        if (segment === null) continue;
        flushTools();
        members.push(segment);
        runRows.push(row);
        continue;
      }
      case "agent": {
        const text = row.body.text === null ? null : canonicalText(row.body.text);
        const { text: prose, attachments } = readAttachments(text, row.body.attachments);
        // A blank agent row said nothing, so it closes nothing (R-1).
        if (prose === null && attachments.length === 0 && row.body.citations.length === 0) continue;
        flushRun();
        segments.push({
          kind: "prose",
          key: row.timeline_id,
          row,
          at: row.at,
          text: prose,
          attachments,
          citations: row.body.citations,
          citationLabels: row.body.citations.map(citationLabel),
        });
        continue;
      }
      case "collaboration":
        flushRun();
        segments.push({
          kind: "collaboration",
          key: row.timeline_id,
          row,
          at: row.at,
          event: row.body.event,
        });
        continue;
      case "user":
        // Unreachable: a user row always opens its own turn.
        continue;
    }
  }
  flushRun();
  return segments;
}

/**
 * Fold an ordered timeline into turns. Pure: no clock, no IO. The rows behind
 * every prompt, segment and ledger line stay reachable, so the anchors, the
 * focus landing and the live watermark all keep working off `timeline_id` and
 * `ordinal` exactly as they do today.
 */
export function documentTurns(
  rows: readonly TimelineEntry[],
  options: DocumentOptions = {},
): Turn[] {
  const context = options.context ?? {};
  const cutBefore = options.cutBefore ?? NO_CUTS;
  // Rows that extend the last ones folded resume the fold at the last turn
  // they began (2026-11-29, the reader's arrival cost): the turns before it are
  // handed back as they were, so one arriving row reads the turn it joins and
  // not every row of the document. `resumable` says when that is exact.
  const head = rows[0];
  const folds = head === undefined ? undefined : turnFolds.get(head);
  const held = folds?.find((fold) => resumable(fold, rows, options, cutBefore));
  const from = held?.lastStart ?? 0;
  const firstIndex = held?.firstIndex ?? new Map<string, number>();
  let lastStamped = held?.lastStamped ?? -1;
  for (let index = held?.rows.length ?? 0; index < rows.length; index += 1) {
    const row = rows[index]!;
    if (!firstIndex.has(row.timeline_id)) firstIndex.set(row.timeline_id, index);
    if (row.at !== null) lastStamped = index;
  }

  // The next stamped row, for a reasoning segment's span: only a reasoning
  // segment reads it, so only the ids of reasoning rows are kept, each from
  // the last row that carries the id (2026-11-29, the reader's arrival cost).
  // A resumed fold reads the rows it folds again: no row before them carries
  // one of their ids, and each row before them has a stamped row after it.
  const nextAt = new Map<string, number | null>();
  const thinkingIds = new Set<string>();
  for (let index = from; index < rows.length; index += 1) {
    const row = rows[index]!;
    if (row.body.type === "thinking") thinkingIds.add(row.timeline_id);
  }
  if (thinkingIds.size > 0) {
    let following: number | null = null;
    for (let index = rows.length - 1; index >= from; index -= 1) {
      const row = rows[index]!;
      if (thinkingIds.has(row.timeline_id) && !nextAt.has(row.timeline_id)) nextAt.set(row.timeline_id, following);
      if (row.at !== null) following = row.at;
    }
  }
  const nextAtOf = (row: TimelineEntry) => nextAt.get(row.timeline_id) ?? null;

  // Group the rows into turns, absorbing a command prompt's `command_output`
  // notice as we go — the pair is one object, decided by adjacency and nothing
  // else, so the notice never also draws as a marker.
  const groups: TurnGroup[] = held === undefined ? [] : held.groups.slice(0, -1);
  let lastStart = held === undefined ? 0 : from;
  for (let index = from; index < rows.length; index += 1) {
    const row = rows[index]!;
    if (opensTurn(row, options)) {
      groups.push({ prompt: row, output: null, body: [] });
      lastStart = index;
      continue;
    }
    const current = groups.at(-1);
    if (current === undefined) {
      groups.push({ prompt: null, output: null, body: [row] });
      lastStart = index;
      continue;
    }
    const promptRow = current.prompt;
    if (
      promptRow !== null &&
      !cutBefore.has(row.timeline_id) &&
      current.output === null &&
      current.body.length === 0 &&
      row.body.type === "notice" &&
      row.body.notice.type === "command_output" &&
      looksLocalCommand(
        promptRow.body.type === "user" && promptRow.body.text !== null
          ? canonicalText(promptRow.body.text)
          : null,
      )
    ) {
      current.output = row;
      continue;
    }
    current.body.push(row);
  }

  const turns: Turn[] = held === undefined ? [] : held.turns.slice(0, -1);
  let state: ClusterState = held === undefined ? FIRST_CLUSTER_STATE : held.beforeLast;
  let beforeLast = state;
  for (let at = turns.length; at < groups.length; at += 1) {
    beforeLast = state;
    const built = builtTurn(groups[at]!, nextAtOf, context, cutBefore, turns.length);
    const prompt = built.turn.prompt;
    const clusteredWithPrevious =
      prompt !== null &&
      prompt.setting !== null &&
      !prompt.fromParent &&
      state.previousWasHumanSetting &&
      !state.previousHadReply &&
      withinPromptCluster(state.previousPromptAt, prompt.at);
    if (clusteredWithPrevious) built.clustered ??= { ...built.turn, clusteredWithPrevious: true };
    turns.push(clusteredWithPrevious ? built.clustered! : built.turn);

    if (prompt !== null) {
      state = {
        previousPromptAt: prompt.at,
        previousHadReply: built.replied,
        previousWasHumanSetting: prompt.setting !== null && !prompt.fromParent,
      };
    }
  }

  if (head !== undefined) {
    const fold: TurnFold = {
      rows: rows.slice(),
      cwd: context.cwd ?? null,
      home: context.home ?? null,
      shared: options.sharedCollaborationSessionIds === undefined ? null : [...options.sharedCollaborationSessionIds],
      cuts: [...cutBefore],
      firstIndex,
      lastStamped,
      lastStart,
      groups,
      turns: turns.slice(),
      beforeLast,
    };
    // Two folds per conversation: its column and its document may fold two
    // chronologies that begin with the same row, one after the other.
    const others = (folds ?? []).filter((fold) => fold !== held).slice(0, 1);
    turnFolds.set(head, [fold, ...others]);
  }
  return turns;
}

const NO_CUTS: ReadonlySet<string> = new Set();

interface TurnGroup {
  prompt: TimelineEntry | null;
  output: TimelineEntry | null;
  body: TimelineEntry[];
}

/** What the setting-cluster rule carries from one turn to the next. */
interface ClusterState {
  readonly previousPromptAt: number | null;
  readonly previousHadReply: boolean;
  readonly previousWasHumanSetting: boolean;
}

const FIRST_CLUSTER_STATE: ClusterState = {
  previousPromptAt: null,
  previousHadReply: true,
  previousWasHumanSetting: false,
};

/** One fold of a conversation's rows into turns, and what it was folded from. */
interface TurnFold {
  /** A copy: a caller may grow its own array after a call. */
  readonly rows: readonly TimelineEntry[];
  readonly cwd: string | null;
  readonly home: string | null;
  readonly shared: readonly string[] | null;
  readonly cuts: readonly string[];
  /** Each id's first row. The fold that reads it next adds its own rows, then hands it on. */
  readonly firstIndex: Map<string, number>;
  /** The last row with a stamp, or -1. */
  readonly lastStamped: number;
  /** The row the last turn begins at. */
  readonly lastStart: number;
  readonly groups: readonly TurnGroup[];
  readonly turns: readonly Turn[];
  /** The cluster rule's state before the last turn. */
  readonly beforeLast: ClusterState;
}

/** The last folds of each conversation, by its first row (2026-11-29, the reader's arrival cost). */
const turnFolds = new WeakMap<TimelineEntry, readonly TurnFold[]>();

/**
 * Whether `rows` resume `fold` at its last turn and fold into what a fold of
 * every row makes. The rows begin with every row it read, as the same objects;
 * the options are the same, but for cuts placed on the rows it folds again;
 * no row from its last turn on carries the id of a row before that turn; and a
 * row before that turn has a stamped row after it, so no reasoning span before
 * the last turn moves.
 */
function resumable(
  fold: TurnFold,
  rows: readonly TimelineEntry[],
  options: DocumentOptions,
  cutBefore: ReadonlySet<string>,
): boolean {
  const read = fold.rows;
  if (fold.lastStart === 0 || read.length > rows.length || fold.lastStamped < fold.lastStart) return false;
  if ((options.context?.cwd ?? null) !== fold.cwd || (options.context?.home ?? null) !== fold.home) return false;
  const shared = options.sharedCollaborationSessionIds;
  if (shared === undefined ? fold.shared !== null
    : fold.shared === null || fold.shared.length !== shared.size || !fold.shared.every((id) => shared.has(id))) {
    return false;
  }
  for (let index = read.length - 1; index >= 0; index -= 1) if (read[index] !== rows[index]) return false;
  const before = (id: string) => {
    const first = fold.firstIndex.get(id);
    return first !== undefined && first < fold.lastStart;
  };
  for (let index = fold.lastStart; index < read.length; index += 1) {
    if (fold.firstIndex.get(read[index]!.timeline_id) !== index) return false;
  }
  for (let index = read.length; index < rows.length; index += 1) {
    if (fold.firstIndex.has(rows[index]!.timeline_id)) return false;
  }
  const was = new Set(fold.cuts);
  for (const id of cutBefore) if (!was.delete(id) && before(id)) return false;
  for (const id of was) if (before(id)) return false;
  return true;
}

/** One turn as it was last derived, with everything it was derived from. */
interface BuiltTurn {
  readonly output: TimelineEntry | null;
  readonly body: readonly TimelineEntry[];
  /** Per body row: the next stamp after it (a reasoning row's alone), and whether a sitting or a gap cuts before it. */
  readonly nextAts: readonly (number | null)[];
  readonly cuts: readonly boolean[];
  readonly cwd: string | null;
  readonly home: string | null;
  readonly key: string;
  /** As derived alone; `clustered` is the same turn joining the setting command before it. */
  readonly turn: Turn;
  clustered: Turn | null;
  readonly replied: boolean;
}

/** Turns kept by their first row (2026-11-29, the reader's arrival cost). A turn
 * is a function of its own rows, the next stamp after each, the cuts among them
 * and the paths' context; rows are replaced, never changed in place, so a turn
 * whose inputs are all the same is handed back as the same object. One arriving
 * row then derives the turn it joins, not the document, and every block drawn
 * from an unchanged turn keeps its identity. */
const builtTurns = new WeakMap<TimelineEntry, BuiltTurn>();

function builtTurn(
  group: { readonly prompt: TimelineEntry | null; readonly output: TimelineEntry | null; readonly body: readonly TimelineEntry[] },
  nextAtOf: (row: TimelineEntry) => number | null,
  context: LedgerContext,
  cutBefore: ReadonlySet<string>,
  index: number,
): BuiltTurn {
  const { prompt: promptRow, output: outputRow, body } = group;
  const first = promptRow ?? body[0];
  const cwd = context.cwd ?? null;
  const home = context.home ?? null;
  const key = promptRow?.timeline_id ?? body[0]?.timeline_id ?? `turn-${index}`;
  const held = first === undefined ? undefined : builtTurns.get(first);
  if (
    held !== undefined && held.output === outputRow && held.key === key && held.cwd === cwd && held.home === home &&
    sameInputs(held, body, nextAtOf, cutBefore)
  ) {
    return held;
  }
  const nextAts = body.map((row) => (row.body.type === "thinking" ? nextAtOf(row) : null));
  const cuts = body.map((row) => cutBefore.has(row.timeline_id));
  const prompt = promptRow === null ? null : buildPrompt(promptRow, outputRow);
  const segments = buildSegments(body, nextAtOf, context, cutBefore);
  const agentRows = body.filter(isAgentAuthored);
  const head: ResponseHead | null =
    agentRows.length === 0
      ? null
      : {
          model: agentRows.find((row) => row.model !== null)?.model ?? null,
          effort: agentRows.find((row) => row.effort !== null)?.effort ?? null,
          tokens: reportedTokens(agentRows),
          cost: reportedCost(agentRows),
          startedAt: firstStamp(body),
          endedAt: lastStamp(body),
          spanMs: stampSpan(body),
        };
  const headIndex = Math.max(
    0,
    segments.findIndex((segment) => segment.kind !== "marker" && segment.kind !== "compaction"),
  );
  const allRows = [
    ...(prompt === null ? [] : prompt.rows),
    ...body,
  ];
  const built: BuiltTurn = {
    output: outputRow,
    body: [...body],
    nextAts,
    cuts,
    cwd,
    home,
    key,
    replied: agentRows.length > 0,
    clustered: null,
    turn: {
      key: prompt?.key ?? allRows[0]?.timeline_id ?? `turn-${index}`,
      prompt,
      head,
      segments,
      headIndex,
      rows: allRows,
      at: promptRow?.at ?? firstStamp(body),
      clusteredWithPrevious: false,
    },
  };
  if (first !== undefined) builtTurns.set(first, built);
  return built;
}

/** The same body rows, each with the same next stamp and the same cut before it. */
function sameInputs(
  held: BuiltTurn,
  body: readonly TimelineEntry[],
  nextAtOf: (row: TimelineEntry) => number | null,
  cutBefore: ReadonlySet<string>,
): boolean {
  if (held.body.length !== body.length) return false;
  for (let index = 0; index < body.length; index += 1) {
    const row = body[index]!;
    if (held.body[index] !== row || held.cuts[index] !== cutBefore.has(row.timeline_id) ||
      (row.body.type === "thinking" && !Object.is(held.nextAts[index], nextAtOf(row)))) return false;
  }
  return true;
}

function firstStamp(rows: readonly TimelineEntry[]): number | null {
  for (const row of rows) if (row.at !== null) return row.at;
  return null;
}

function lastStamp(rows: readonly TimelineEntry[]): number | null {
  // index walks rows from its last index down to 0.
  const rowAt = (index: number): TimelineEntry => rows[index]!;
  for (let index = rows.length - 1; index >= 0; index -= 1) {
    const at = rowAt(index).at;
    if (at !== null) return at;
  }
  return null;
}
