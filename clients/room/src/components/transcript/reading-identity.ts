import type { TimelineEntry } from "@vibefield/rosetta-protocol";
import type { ReadingBlock, ReadingSitting } from "./activity-plan";
import { activityRowKey, activityRows } from "./activity-plan";

type Identity = { readonly key: string; readonly rows: readonly TimelineEntry[] };

/** Every row a reading block draws, in order. */
export function readingBlockRows(block: ReadingBlock): readonly TimelineEntry[] {
  switch (block.kind) {
    case "prompt": return block.prompts.flatMap(prompt => prompt.rows);
    case "reply": return [block.segment.row];
    case "activity": return block.rows;
    case "request": return activityRows(block.item);
    case "gap":
    case "watermark": return [];
  }
}

/** A derived value past this depth is never called equal: the document is
 * plain data a few levels deep, and a cycle must not recurse forever. */
const MAX_DEPTH = 48;

/** Structural equality over the document's plain data: arrays, maps and sets
 * in order, own keys of plain objects (whose prototype is `Object.prototype`
 * or null), and identity for everything else: two dates, two patterns or two
 * instances of a class are equal only when they are one object. A row that is
 * the same object is equal without being read. */
export function sameValue(a: unknown, b: unknown, depth = 0): boolean {
  if (Object.is(a, b)) return true;
  if (typeof a !== "object" || typeof b !== "object" || a === null || b === null || depth > MAX_DEPTH) return false;
  if (Array.isArray(a) || Array.isArray(b)) {
    if (!Array.isArray(a) || !Array.isArray(b) || a.length !== b.length) return false;
    for (let index = 0; index < a.length; index += 1) if (!sameValue(a[index], b[index], depth + 1)) return false;
    return true;
  }
  if (a instanceof Map || b instanceof Map) {
    if (!(a instanceof Map) || !(b instanceof Map) || a.size !== b.size) return false;
    const right = b.entries();
    for (const [key, value] of a) {
      const next = right.next().value as [unknown, unknown];
      if (!Object.is(key, next[0]) || !sameValue(value, next[1], depth + 1)) return false;
    }
    return true;
  }
  if (a instanceof Set || b instanceof Set) {
    if (!(a instanceof Set) || !(b instanceof Set) || a.size !== b.size) return false;
    const right = b.values();
    for (const value of a) if (!sameValue(value, right.next().value, depth + 1)) return false;
    return true;
  }
  const prototype = Object.getPrototypeOf(a);
  if (prototype !== Object.getPrototypeOf(b) || (prototype !== Object.prototype && prototype !== null)) return false;
  const keys = Object.keys(a);
  if (keys.length !== Object.keys(b).length) return false;
  for (const key of keys) {
    if (!Object.prototype.hasOwnProperty.call(b, key)) return false;
    if (!sameValue((a as Record<string, unknown>)[key], (b as Record<string, unknown>)[key], depth + 1)) return false;
  }
  return true;
}

function sameRows(a: readonly TimelineEntry[], b: readonly TimelineEntry[]): boolean {
  if (a.length !== b.length) return false;
  for (let index = 0; index < a.length; index += 1) if (a[index] !== b[index]) return false;
  return true;
}

/** The same rows, as the same objects in the same order, and every other
 * field equal: the block draws exactly what it drew. */
function sameBlock(previous: ReadingBlock, next: ReadingBlock): boolean {
  return previous.kind === next.kind && previous.key === next.key
    && sameRows(readingBlockRows(previous), readingBlockRows(next)) && sameValue(previous, next);
}

/** Prefer the largest surviving overlap, with one owner per old key. Inserting
 * older rows must not remount an existing sitting, fold, or attachment rail.
 * Real splits/merges keep the best surviving owner; row disclosure state is
 * independently keyed by canonical identity. No historical rows are retained. */
function retainedKeys(previous: readonly Identity[], next: readonly Identity[], taken: ReadonlySet<string> = new Set()): string[] {
  const owner = new Map<string, string>();
  for (const group of previous) for (const row of group.rows) owner.set(activityRowKey(row), group.key);
  const matches = next.flatMap((group, index) => {
    const counts = new Map<string, number>();
    for (const row of group.rows) {
      const key = owner.get(activityRowKey(row));
      if (key !== undefined) counts.set(key, (counts.get(key) ?? 0) + 1);
    }
    return [...counts].map(([key, count]) => ({ index, key, count }));
  }).sort((a, b) => b.count - a.count || a.index - b.index);
  const assigned = new Map<number, string>();
  const used = new Set<string>(taken);
  for (const match of matches) {
    if (assigned.has(match.index) || used.has(match.key)) continue;
    assigned.set(match.index, match.key);
    used.add(match.key);
  }
  return next.map((group, index) => {
    const saved = assigned.get(index);
    if (saved !== undefined) return saved;
    let key = group.key;
    while (used.has(key)) key += ":split";
    used.add(key);
    return key;
  });
}

/** Keys survive as before; beyond that, a block whose rows did not change is
 * handed back as the PREVIOUS object, and a sitting whose blocks all came back
 * is the previous sitting. A memoised view of either then skips its render, so
 * one arriving row costs the blocks it changed and not the document. */
export function retainReadingIdentity(previous: readonly ReadingSitting[], next: readonly ReadingSitting[]): ReadingSitting[] {
  // The leading sittings the plan handed back as the objects it made last time
  // keep what they were retained as: retaining a sitting again against its own
  // result gives that result, so they are neither read nor compared, and one
  // arriving row compares the sittings it changed (2026-11-29, the reader's
  // arrival cost). Their keys stay taken for the sittings after them.
  let kept = 0;
  while (kept < next.length && kept < previous.length && retainedFrom.get(next[kept]!) === previous[kept]) kept += 1;
  const head = previous.slice(0, kept);
  const result = [...head, ...retainSittings(previous.slice(kept), next.slice(kept), new Set(head.map(renderKeyOf)))];
  next.forEach((entry, index) => retainedFrom.set(entry, result[index]!));
  return result;
}

/** What each sitting the plan made was retained as. */
const retainedFrom = new WeakMap<ReadingSitting, ReadingSitting>();

const renderKeyOf = (entry: ReadingSitting) => entry.renderKey ?? entry.sitting.key;

function retainSittings(previous: readonly ReadingSitting[], next: readonly ReadingSitting[], taken: ReadonlySet<string>): ReadingSitting[] {
  const previousByKey = new Map(previous.map(entry => [renderKeyOf(entry), entry]));
  const sittingKeys = retainedKeys(previous.map(entry => ({ key: renderKeyOf(entry), rows: entry.sitting.rows })),
    next.map(entry => entry.sitting), taken);
  return next.map(({ sitting, blocks }, index) => {
    const renderKey = sittingKeys[index]!;
    const old = previousByKey.get(renderKey);
    const groups = blocks.filter(block => block.kind === "activity");
    const keys = retainedKeys(old?.blocks.filter(block => block.kind === "activity") ?? [], groups);
    const oldByKey = new Map((old?.blocks ?? []).map(block => [block.key, block]));
    let groupIndex = 0;
    let unchanged = old !== undefined && old.renderKey === renderKey && old.blocks.length === blocks.length;
    const kept = blocks.map((block, at) => {
      let keyed: ReadingBlock = block;
      if (block.kind === "activity") {
        const key = keys[groupIndex++]!;
        if (key !== block.key) keyed = { ...block, key };
      }
      const prior = oldByKey.get(keyed.key);
      const result = prior !== undefined && sameBlock(prior, keyed) ? prior : keyed;
      if (unchanged && old!.blocks[at] !== result) unchanged = false;
      return result;
    });
    if (unchanged && sameValue(old!.sitting, sitting)) return old!;
    return { sitting, renderKey, blocks: kept };
  });
}
