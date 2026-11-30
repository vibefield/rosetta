// The document's layout plan — where the turns sit inside the sittings.
//
// Two frozen models describe the same rows from two angles: `documentTurns`
// cuts them into prompt-and-answer, `sittings` cuts them into day and pause.
// The two cuts do NOT nest — a fifteen-minute silence can fall in the middle
// of a reply (§07's own measured example: Grok resumed after ten and a half
// hours with no prompt between). This module reconciles them.
//
// Two decisions the record left to the implementation:
//
//  1. A sitting boundary inside a turn SPLITS the turn. Every sitting must be
//     its own `section` or the sticky pills stack on each other instead of
//     pushing each other out (§07), and a section cannot start in the middle
//     of an element. So the turn's segments are cut at the boundary and the
//     second part continues without a head — T-4 says one head per response,
//     and a continuation is the same response.
//
//  2. Only adjacent successful setting commands may cluster. Human prose and
//     parent-agent prompts always remain standalone messages with their own
//     anchor and actions. A response, marker, or sitting boundary also ends a
//     configuration group.
//
// Pure: no clock, no DOM, no React.
import type { TimelineEntry } from "@vibefield/rosetta-protocol";
import type { Prompt, Segment, Sitting, Turn } from "../../lib/transcript";

/** One drawn block: a slice of one turn, inside exactly one sitting. */
export interface TurnPart {
  readonly key: string;
  readonly sittingIndex: number;
  readonly turn: Turn;
  /** The prompts this part opens with — several only for grouped settings. */
  readonly prompts: readonly Prompt[];
  /** Segments before the head (leading markers) and after it. */
  readonly before: readonly Segment[];
  readonly after: readonly Segment[];
  /** T-4's eyebrow belongs to this part. */
  readonly showHead: boolean;
  /** The first row drawn here — the paging hook's landing contract. */
  readonly firstRowId: string | null;
  /** The first stamp under this part, for placing an unanchored child run. */
  readonly at: number | null;
}

export interface PlannedSitting {
  readonly sitting: Sitting;
  readonly parts: readonly TurnPart[];
}

function firstStampOf(prompts: readonly Prompt[], segments: readonly Segment[]): number | null {
  for (const prompt of prompts) if (prompt.at !== null) return prompt.at;
  for (const segment of segments) {
    for (const row of segmentRows(segment)) if (row.at !== null) return row.at;
  }
  return null;
}

function firstRowIdOf(prompts: readonly Prompt[], segments: readonly Segment[]): string | null {
  const prompt = prompts[0];
  if (prompt !== undefined) return prompt.row.timeline_id;
  const segment = segments[0];
  if (segment === undefined) return null;
  return segment.kind === "ledger" ? (segment.rows[0]?.timeline_id ?? null) : segment.row.timeline_id;
}

function segmentRows(segment: Segment): readonly TimelineEntry[] {
  return segment.kind === "ledger" || segment.kind === "compaction" ? segment.rows : [segment.row];
}

/** A turn's own first row, for the sitting it belongs to. */
function turnSitting(turn: Turn, indexOf: (row: TimelineEntry) => number): number {
  if (turn.prompt !== null) return indexOf(turn.prompt.row);
  const first = turn.segments[0];
  return first === undefined ? 0 : indexOf(segmentRows(first)[0]!);
}

/** Whether a setting turn joins the compact configuration group the turn before it ends. */
function joinsGroup(previous: Turn, turn: Turn, sittingOf: (turn: Turn) => number): boolean {
  return turn.clusteredWithPrevious &&
    turn.prompt !== null &&
    previous.prompt !== null &&
    turn.prompt.setting !== null &&
    previous.prompt.setting !== null &&
    !turn.prompt.fromParent &&
    !previous.prompt.fromParent &&
    previous.segments.length === 0 &&
    sittingOf(previous) === sittingOf(turn);
}

/**
 * Fold turns and sittings into the sections the column draws. Sittings that
 * end up with nothing drawable are dropped: a pill over an empty section would
 * be a cut with nothing on the far side of it.
 */
export function documentPlan(
  turns: readonly Turn[],
  sittings: readonly Sitting[],
): PlannedSitting[] {
  const { byRow, unique } = sittingIndexByRow(sittings);
  const indexOf = (row: TimelineEntry) => byRow.get(row.timeline_id) ?? 0;
  const sittingOf = (turn: Turn) => turnSitting(turn, indexOf);

  const parts: TurnPart[] = [];
  for (const made of groupedParts(turns, sittings, unique, sittingOf, indexOf)) parts.push(...made);

  const planned: PlannedSitting[] = sittings.map((sitting) => ({ sitting, parts: [] as TurnPart[] }));
  for (const part of parts) {
    const target = planned[part.sittingIndex] ?? planned[0];
    if (target === undefined) continue;
    (target.parts as TurnPart[]).push(part);
  }
  return planned.filter((entry) => entry.parts.length > 0).map(keptPlan);
}

/** One row-to-sitting map, and the sittings it was made over. */
interface SittingIndex {
  /** A copy: a caller may grow its own array after a call. */
  readonly sittings: readonly Sitting[];
  readonly byRow: Map<string, number>;
  /** No id is in two of its sittings, nor twice in one. */
  readonly unique: boolean;
}

/** The last maps of each conversation, by its first sitting's first row (2026-11-29, the reader's arrival cost). */
const sittingIndexes = new WeakMap<TimelineEntry, readonly SittingIndex[]>();

/**
 * Each row's sitting, by `timeline_id`; a row in two sittings is the later
 * one's. Sittings that begin as the last map's sittings did, as the same
 * objects at the same places, keep their rows' entries, so one arriving row
 * maps the sittings it changed and not every row of the document (2026-11-29,
 * the reader's arrival cost). Only a map whose ids were each in one sitting is
 * carried on; any other is made again.
 */
function sittingIndexByRow(sittings: readonly Sitting[]): { readonly byRow: ReadonlyMap<string, number>; readonly unique: boolean } {
  const head = sittings[0]?.rows[0];
  const known = head === undefined ? [] : (sittingIndexes.get(head) ?? []);
  let held: SittingIndex | undefined;
  let kept = 0;
  for (const index of known) {
    if (!index.unique) continue;
    let same = 0;
    while (same < sittings.length && same < index.sittings.length && sittings[same] === index.sittings[same]) same += 1;
    if (same > kept) {
      held = index;
      kept = same;
    }
  }
  let byRow: Map<string, number>;
  let unique = true;
  if (held !== undefined) {
    byRow = held.byRow;
    for (let index = kept; index < held.sittings.length; index += 1) {
      for (const row of held.sittings[index]!.rows) byRow.delete(row.timeline_id);
    }
    for (let index = kept; index < sittings.length && unique; index += 1) {
      for (const row of sittings[index]!.rows) {
        if (byRow.has(row.timeline_id)) {
          unique = false;
          break;
        }
        byRow.set(row.timeline_id, index);
      }
    }
  }
  if (held === undefined || !unique) {
    byRow = new Map<string, number>();
    let rows = 0;
    sittings.forEach((sitting, index) => {
      rows += sitting.rows.length;
      for (const row of sitting.rows) byRow.set(row.timeline_id, index);
    });
    unique = byRow.size === rows;
  }
  if (head !== undefined) {
    const made: SittingIndex = { sittings: sittings.slice(), byRow: byRow!, unique };
    // Two per conversation: its column and its document may plan two chronologies that begin with the same row.
    sittingIndexes.set(head, [made, ...known.filter((index) => index !== held).slice(0, 1)]);
  }
  return { byRow: byRow!, unique };
}

/** One grouping of a conversation's turns into configuration groups, and the parts each group draws. */
interface GroupFold {
  /** Copies: a caller may grow its own arrays after a call. */
  readonly turns: readonly Turn[];
  readonly sittings: readonly Sitting[];
  readonly groups: readonly (readonly Turn[])[];
  /** Each group's first turn, by index. */
  readonly starts: readonly number[];
  readonly parts: readonly (readonly TurnPart[])[];
  /** Each group's highest sitting: the sittings its parts are placed by are this one and those before it. */
  readonly reach: readonly number[];
}

/** The last groupings of each conversation, by its first turn (2026-11-29, the reader's arrival cost). */
const groupFolds = new WeakMap<Turn, readonly GroupFold[]>();

function leading<T>(a: readonly T[], b: readonly T[]): number {
  let at = 0;
  while (at < a.length && at < b.length && a[at] === b[at]) at += 1;
  return at;
}

/**
 * The turns grouped, and each group's parts. A group of the last grouping is
 * kept as it was when its turns are the same objects at the same places and
 * every sitting it is placed by is the same object at the same place, in a
 * document where each row is in one sitting: its parts are then what they
 * were. The turns after the kept groups are grouped again, the first of them
 * against the last kept group, so one arriving row groups the turn it joins
 * and not every turn of the document (2026-11-29, the reader's arrival cost).
 */
function groupedParts(
  turns: readonly Turn[],
  sittings: readonly Sitting[],
  unique: boolean,
  sittingOf: (turn: Turn) => number,
  indexOf: (row: TimelineEntry) => number,
): readonly (readonly TurnPart[])[] {
  const head = turns[0];
  const known = head === undefined ? [] : (groupFolds.get(head) ?? []);
  let held: GroupFold | undefined;
  let keep = 0;
  if (unique) {
    for (const fold of known) {
      const sameTurns = leading(turns, fold.turns);
      const sameSittings = leading(sittings, fold.sittings);
      let count = 0;
      while (count < fold.groups.length && fold.starts[count]! + fold.groups[count]!.length <= sameTurns &&
        fold.reach[count]! < sameSittings) count += 1;
      if (count > keep) {
        held = fold;
        keep = count;
      }
    }
  }
  const groups: (readonly Turn[])[] = held === undefined ? [] : held.groups.slice(0, keep);
  const starts: number[] = held === undefined ? [] : held.starts.slice(0, keep);
  const parts: (readonly TurnPart[])[] = held === undefined ? [] : held.parts.slice(0, keep);
  const reach: number[] = held === undefined ? [] : held.reach.slice(0, keep);
  // Groups from `made` on are this call's own arrays, and their parts are made below.
  let made = keep;
  const from = keep === 0 ? 0 : starts[keep - 1]! + groups[keep - 1]!.length;
  for (let index = from; index < turns.length; index += 1) {
    const turn = turns[index]!;
    const last = groups.length - 1;
    const current = groups[last];
    const previous = current?.at(-1);
    if (current !== undefined && previous !== undefined && joinsGroup(previous, turn, sittingOf)) {
      if (last < made) {
        groups[last] = [...current, turn];
        made = last;
      } else (current as Turn[]).push(turn);
    } else {
      groups.push([turn]);
      starts.push(index);
    }
  }
  parts.length = made;
  reach.length = made;
  for (let at = made; at < groups.length; at += 1) {
    const kept = keptGroupParts(groups[at]!, indexOf);
    parts.push(kept.parts);
    reach.push(kept.reach);
  }
  if (head !== undefined) {
    const fold: GroupFold = { turns: turns.slice(), sittings: sittings.slice(), groups, starts, parts, reach };
    // Two per conversation: its column and its document may plan two chronologies that begin with the same turn.
    groupFolds.set(head, [fold, ...known.filter((other) => other !== held).slice(0, 1)]);
  }
  return parts;
}

/** The parts one cluster of turns draws, kept by its last turn (2026-11-29, the
 * reader's arrival cost): the same turns, opening and cut in the same sittings,
 * give back the parts made before, as the same objects. */
const madeGroupParts = new WeakMap<Turn, {
  readonly group: readonly Turn[];
  readonly indices: readonly number[];
  readonly parts: readonly TurnPart[];
}>();

function keptGroupParts(group: readonly Turn[], indexOf: (row: TimelineEntry) => number): {
  readonly parts: readonly TurnPart[];
  /** The highest sitting the parts are placed by. */
  readonly reach: number;
} {
  const turn = group[group.length - 1]!;
  // Every sitting the parts are placed by: each prompt's, and each segment's first row's.
  const indices: number[] = [];
  for (const member of group) if (member.prompt !== null) indices.push(indexOf(member.prompt.row));
  for (const segment of turn.segments) indices.push(indexOf(segmentRows(segment)[0]!));
  const reach = indices.reduce((highest, index) => Math.max(highest, index), 0);
  const held = madeGroupParts.get(turn);
  if (held !== undefined && sameItems(held.group, group) && sameItems(held.indices, indices)) return { parts: held.parts, reach };
  const parts = groupParts(group, indexOf);
  madeGroupParts.set(turn, { group: [...group], indices, parts });
  return { parts, reach };
}

function groupParts(group: readonly Turn[], indexOf: (row: TimelineEntry) => number): TurnPart[] {
  const out: TurnPart[] = [];

  // Only the last turn of a cluster can carry an answer, by construction.
  const turn = group[group.length - 1]!;
  const prompts = group
    .map((member) => member.prompt)
    .filter((prompt): prompt is Prompt => prompt !== null);
  const openIndex = prompts[0] === undefined ? null : indexOf(prompts[0].row);

  // Cut the segments wherever the sitting changes under them.
  const slices: { index: number; segments: Segment[]; from: number }[] = [];
  turn.segments.forEach((segment, at) => {
    const index = indexOf(segmentRows(segment)[0]!);
    const last = slices.at(-1);
    if (last !== undefined && last.index === index) last.segments.push(segment);
    else slices.push({ index, segments: [segment], from: at });
  });

  const headSlice = turn.head === null ? -1 : slices.findIndex(
    (slice) => turn.headIndex >= slice.from && turn.headIndex < slice.from + slice.segments.length,
  );
  // A head with no segments to sit above still belongs to the reply that
  // reported it; it rides with the prompt rather than disappearing.
  const headOnOpener = turn.head !== null && headSlice === -1;

  if (slices.length === 0) {
    out.push({
      key: turn.key,
      sittingIndex: openIndex ?? 0,
      turn,
      prompts,
      before: [],
      after: [],
      showHead: turn.head !== null,
      firstRowId: firstRowIdOf(prompts, []),
      at: firstStampOf(prompts, []),
    });
    return out;
  }

  slices.forEach((slice, at) => {
    const opensWithPrompt = at === 0 && openIndex !== null && openIndex === slice.index;
    const slicePrompts = at === 0 && (opensWithPrompt || openIndex === null) ? prompts : [];
    const cut = Math.max(0, Math.min(turn.headIndex - slice.from, slice.segments.length));
    const showHead = at === headSlice || (headOnOpener && at === 0);
    out.push({
      key: `${turn.key}:${at}`,
      sittingIndex: slice.index,
      turn,
      prompts: slicePrompts,
      before: slice.segments.slice(0, cut),
      after: slice.segments.slice(cut),
      showHead,
      firstRowId: firstRowIdOf(slicePrompts, slice.segments),
      at: firstStampOf(slicePrompts, slice.segments),
    });
  });

  // The prompt fell in an earlier sitting than every segment: it needs its
  // own part so its pill and its panel are not filed under the reply's day.
  if (openIndex !== null && slices[0]!.index !== openIndex) {
    out.splice(out.length - slices.length, 0, {
      key: `${turn.key}:opener`,
      sittingIndex: openIndex,
      turn,
      prompts,
      before: [],
      after: [],
      showHead: false,
      firstRowId: firstRowIdOf(prompts, []),
      at: firstStampOf(prompts, []),
    });
  }
  return out;
}

/** Planned sittings kept by their sitting (2026-11-29, the reader's arrival cost): the same sitting holding parts
 * equal field by field (the same turns, prompts and segments) is handed back as the same object, so the reading
 * blocks drawn from it are not made again. */
const madePlans = new WeakMap<Sitting, PlannedSitting>();

function keptPlan(entry: PlannedSitting): PlannedSitting {
  const held = madePlans.get(entry.sitting);
  if (held !== undefined && held.parts.length === entry.parts.length &&
    held.parts.every((part, index) => samePart(part, entry.parts[index]!))) return held;
  madePlans.set(entry.sitting, entry);
  return entry;
}

function samePart(a: TurnPart, b: TurnPart): boolean {
  return a === b || a.key === b.key && a.sittingIndex === b.sittingIndex && a.turn === b.turn && a.showHead === b.showHead &&
    a.firstRowId === b.firstRowId && a.at === b.at && sameItems(a.prompts, b.prompts) &&
    sameItems(a.before, b.before) && sameItems(a.after, b.after);
}

function sameItems<T>(a: readonly T[], b: readonly T[]): boolean {
  return a.length === b.length && a.every((item, index) => item === b[index]);
}
