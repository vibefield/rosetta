// The conversation view's window: only the rows near the viewport are
// mounted, each measured as it draws, its height remembered by its key.
//
// - It opens at the end, and follows the foot while the reader is there
//   (within 4 px): a new row, or the last row growing, keeps the foot in view.
//   Away from the foot nothing moves, and the host hears how many turns
//   arrived since the reader left (`onAway`).
// - It holds the reader's place when rows land above. The first row in view
//   and its offset are the anchor, taken whenever the reader scrolls; after
//   every commit that moved it (an older session's rows prepended, bodies read
//   in place of placeholders above, a row above growing), the scroll is set so
//   the anchor stands where it stood. The virtualizer's own end anchor and
//   size adjustments do most of it at once; the commit's check makes it exact.
//   Its own writes and the virtualizer's are not the reader's: they move no
//   anchor.
// - A jump scrolls a row to the top and answers once it is placed.
// - A column whose width changes by more than 1 px is measured again.
// - The rows in view are told from the scroll as it stands, over every row's
//   place, on every scroll and after every commit, and never before the window
//   has opened: the first rows told are the ones the reader opens on.
//
// The host's `--tr-conv-pad` and `--tr-conv-gap` are read from the root once
// it mounts, so the window's own sums are the host's.
import { elementScroll, useVirtualizer } from "@tanstack/react-virtual";
import type { Virtualizer, VirtualItem } from "@tanstack/react-virtual";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { RefObject } from "react";
import type { ConversationRowRef } from "./model";

/** Rows mounted beyond the viewport, on either side. */
export const WINDOW_OVERSCAN = 6;
/** Within this many px of the foot, the reader is at it. */
export const FOOT_SLACK_PX = 4;
/** A width change larger than this re-measures every row. */
export const WIDTH_SLACK_PX = 1;

/** The host's box around the rows: `--tr-conv-pad` (1 to 4 lengths, as CSS
 * padding) and `--tr-conv-gap`. */
export interface WindowBox { readonly top: number; readonly right: number; readonly bottom: number; readonly left: number; readonly gap: number }
export const DEFAULT_WINDOW_BOX: WindowBox = Object.freeze({ top: 6, right: 28, bottom: 26, left: 28, gap: 14 });

/** `6px 28px 26px` as CSS reads padding; a value that is not px lengths is the default. */
export function windowBoxOf(pad: string, gap: string): WindowBox {
  const lengths = pad.trim() === "" ? [] : pad.trim().split(/\s+/).map((each) => (/^-?\d+(\.\d+)?px$/.test(each) ? Number.parseFloat(each) : Number.NaN));
  const spacing = /^\d+(\.\d+)?px$/.test(gap.trim()) ? Number.parseFloat(gap) : DEFAULT_WINDOW_BOX.gap;
  if (lengths.length === 0 || lengths.length > 4 || lengths.some((each) => !Number.isFinite(each))) {
    return { ...DEFAULT_WINDOW_BOX, gap: spacing };
  }
  const [top, right = top, bottom = top, left = right] = lengths as [number, number?, number?, number?];
  return { top, right, bottom, left, gap: spacing };
}

export interface ConversationWindowOptions {
  readonly rows: readonly ConversationRowRef[];
  /** A row's height before it is measured, given the row and its place in
   * `rows`: the one remembered for its key wins over this. */
  readonly estimate: (row: ConversationRowRef, index: number) => number;
  /** False while a row draws only its placeholder: its height is not kept. */
  readonly measured: (row: ConversationRowRef) => boolean;
  readonly scroller: RefObject<HTMLDivElement | null>;
  readonly root: RefObject<HTMLDivElement | null>;
  /** The view has its first rows to show: it opens at the end once. */
  readonly ready: boolean;
  /** The rows in view changed: first and last index. Told once the window
   * has opened; when the scroll stands where no row is drawn (a pad), the row
   * nearest it stands for both. */
  readonly onRange?: ((first: number, last: number) => void) | undefined;
  readonly onAway?: ((away: boolean, unseen: number) => void) | undefined;
}

export interface ConversationWindow {
  readonly virtualizer: Virtualizer<HTMLDivElement, HTMLDivElement>;
  readonly items: readonly VirtualItem[];
  readonly totalSize: number;
  readonly box: WindowBox;
  readonly measure: (element: HTMLDivElement | null) => void;
  scrollToLatest(): void;
  /** Scroll the row with this key to the top; true once it is placed there,
   * or as near as the list's end allows. */
  scrollToKey(key: string): Promise<boolean>;
}

const nextFrame = () => new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));

export function useConversationWindow(o: ConversationWindowOptions): ConversationWindow {
  const { rows, scroller, root } = o;
  const rowsNow = useRef(rows);
  rowsNow.current = rows;
  const heights = useRef(new Map<string, number>());
  const [box, setBox] = useState<WindowBox>(DEFAULT_WINDOW_BOX);
  const estimate = useRef(o.estimate);
  estimate.current = o.estimate;
  const measured = useRef(o.measured);
  measured.current = o.measured;

  // The last scroll written by the window or its virtualizer: a scroll event
  // that lands there is not the reader's.
  const written = useRef<number | null>(null);
  // Run before each of those writes: see `beforeWrite` below.
  const beforeWrite = useRef<() => void>(() => {});
  // The same function while the rows are the same: the virtualizer places
  // every row again whenever it changes, so a new one on every render would
  // place every row on every render, not once when the rows change.
  const itemKey = useCallback((index: number) => rows[index]?.key ?? index, [rows]);
  const virtualizer = useVirtualizer<HTMLDivElement, HTMLDivElement>({
    count: rows.length,
    scrollToFn: (offset, options, instance) => {
      beforeWrite.current();
      written.current = offset + (options.adjustments ?? 0);
      elementScroll(offset, options, instance);
    },
    getScrollElement: () => scroller.current,
    getItemKey: itemKey,
    estimateSize: (index) => {
      const row = rowsNow.current[index];
      if (row === undefined) return 0;
      return heights.current.get(row.key) ?? estimate.current(row, index);
    },
    measureElement: (element, entry, instance) => {
      const size = entry?.borderBoxSize?.[0]?.blockSize ?? element.getBoundingClientRect().height;
      const index = instance.indexFromElement(element);
      const row = rowsNow.current[index];
      if (row !== undefined && measured.current(row)) heights.current.set(row.key, size);
      return size;
    },
    overscan: WINDOW_OVERSCAN,
    paddingStart: box.top,
    paddingEnd: box.bottom,
    gap: box.gap,
    // Rows prepended or inserted keep the first visible row in place, by key.
    anchorTo: "end",
    scrollEndThreshold: FOOT_SLACK_PX,
    // Measured in the next frame, so a row's new height never lands in the
    // same layout pass that changed it.
    useAnimationFrameWithResizeObserver: true,
  });
  // A row entirely above the viewport that grows or shrinks moves the scroll
  // by as much, whichever way the reader was going: the place holds.
  virtualizer.shouldAdjustScrollPositionOnItemSizeChange = (item, _delta, instance) =>
    item.start + item.size <= (instance.scrollOffset ?? 0);

  // The host's box, once the root mounts.
  useLayoutEffect(() => {
    const element = root.current;
    if (element === null) return;
    const style = getComputedStyle(element);
    const next = windowBoxOf(style.getPropertyValue("--tr-conv-pad"), style.getPropertyValue("--tr-conv-gap"));
    setBox((now) => (now.top === next.top && now.right === next.right && now.bottom === next.bottom && now.left === next.left &&
      now.gap === next.gap ? now : next));
  }, [root]);

  // At the foot: from the scroll position, read on every scroll.
  const stuck = useRef(true);
  /** The first row in view and how far the scroll stands below its top. */
  const anchor = useRef<{ key: string; offset: number } | null>(null);
  const jumping = useRef(false);
  const capture = useCallback(() => {
    const element = scroller.current;
    if (element === null) return;
    const top = element.scrollTop;
    const item = virtualizer.getVirtualItems().find((each) => each.end > top);
    const row = item === undefined ? undefined : rowsNow.current[item.index];
    anchor.current = item === undefined || row === undefined ? null : { key: row.key, offset: top - item.start };
  }, [scroller, virtualizer]);
  const awayFrom = useRef<number | null>(null);
  const onAway = useRef(o.onAway);
  onAway.current = o.onAway;
  const turns = useMemo(() => rows.reduce((sum, row) => sum + (row.kind === "turn" ? 1 : 0), 0), [rows]);
  const turnsNow = useRef(turns);
  turnsNow.current = turns;
  const told = useRef<{ away: boolean; unseen: number }>({ away: false, unseen: 0 });
  const tell = useCallback(() => {
    const away = !stuck.current;
    const unseen = away && awayFrom.current !== null ? Math.max(0, turnsNow.current - awayFrom.current) : 0;
    if (told.current.away === away && told.current.unseen === unseen) return;
    told.current = { away, unseen };
    onAway.current?.(away, unseen);
  }, []);
  // What the scroll position says, read on every scroll event and again at the
  // start of every commit's check: the virtualizer re-renders from its own
  // scroll listener, which can run before this one hears the same scroll.
  // The reader leaves the foot by scrolling up; a scroll that moves down short
  // of the foot, or one the window or its virtualizer wrote, leaves the reader
  // where they were.
  const lastTop = useRef<number | null>(null);
  const opened = useRef(false);
  /** The reader's scroll from `before` to `top`: true when it leaves the foot. */
  const leaveFoot = useCallback((element: HTMLDivElement, before: number | null, top: number): boolean => {
    if (!stuck.current || before === null || top >= before - 1) return false;
    if (element.scrollHeight - top - element.clientHeight <= FOOT_SLACK_PX) return false;
    stuck.current = false;
    awayFrom.current = turnsNow.current;
    return true;
  }, []);
  // The virtualizer also reads the scroll by a timer, 150 ms after it last
  // moved. A scroll of the reader's in that moment is drawn from there: the
  // rows above are measured and the scroll corrected for their heights, before
  // the event of the reader's scroll. Where the scroll stands is therefore
  // read before every write, or the correction would pass for all of the
  // movement and the commit's check would go back to the foot. The place held
  // is taken after the write, by that check.
  beforeWrite.current = () => {
    const element = scroller.current;
    if (element === null) return;
    const top = element.scrollTop;
    if (written.current !== null && Math.abs(top - written.current) < 1.5) return;
    if (leaveFoot(element, lastTop.current, top)) anchor.current = null;
  };

  // The rows in view, told when they change. Read from the scroll as it
  // stands, after this commit's own writes (the foot at open, an anchor held),
  // over every row's place: never from the render's items, which describe the
  // scroll before those writes, so a view opened at its foot would tell the
  // rows at its top, or none.
  const onRange = useRef(o.onRange);
  onRange.current = o.onRange;
  const lastRange = useRef<string>("");
  const tellRange = useCallback(() => {
    const element = scroller.current;
    if (element === null || !opened.current) return;
    virtualizer.getVirtualItems();
    const places = virtualizer.measurementsCache;
    if (places.length === 0) return;
    const top = element.scrollTop;
    const bottom = top + element.clientHeight;
    // The first row that ends below the top, by halving: the rows' places
    // never go back, and a walk from the first row would cost every row above.
    let low = 0;
    let high = places.length;
    while (low < high) {
      const mid = (low + high) >>> 1;
      if (places[mid]!.end <= top) low = mid + 1;
      else high = mid;
    }
    let first = -1;
    let last = -1;
    for (let i = low; i < places.length; i += 1) {
      const item = places[i]!;
      if (item.start >= bottom) break;
      if (first < 0) first = item.index;
      last = item.index;
    }
    if (first < 0) {
      // The scroll stands in a pad, where no row is drawn: the row nearest it.
      first = low < places.length ? low : places.length - 1;
      last = first;
    }
    const key = `${first}:${last}:${rowsNow.current[first]?.key ?? ""}:${rowsNow.current[last]?.key ?? ""}`;
    if (key === lastRange.current) return;
    lastRange.current = key;
    onRange.current?.(first, last);
  }, [scroller, virtualizer]);

  const observe = useCallback(() => {
    const element = scroller.current;
    if (element === null) return;
    const top = element.scrollTop;
    const before = lastTop.current;
    lastTop.current = top;
    const atFoot = element.scrollHeight - top - element.clientHeight <= FOOT_SLACK_PX;
    if (atFoot && !stuck.current) {
      stuck.current = true;
      awayFrom.current = null;
    }
    if (before !== null && Math.abs(top - before) < 0.5) return;
    const ours = written.current !== null && Math.abs(top - written.current) < 1.5;
    written.current = null;
    if (ours) return;
    leaveFoot(element, before, top);
    if (!jumping.current) capture();
  }, [scroller, capture, leaveFoot]);
  useEffect(() => {
    const element = scroller.current;
    if (element === null) return;
    const read = () => {
      observe();
      tell();
      tellRange();
    };
    element.addEventListener("scroll", read, { passive: true });
    return () => element.removeEventListener("scroll", read);
  }, [scroller, tell, observe, tellRange]);

  // The foot: the list's own end, its bottom pad included (the last row's end
  // alone stops short of it by the pad).
  const toFoot = useCallback(() => {
    if (typeof virtualizer.scrollToEnd === "function") virtualizer.scrollToEnd();
    else virtualizer.scrollToOffset(Math.max(0, virtualizer.getTotalSize() - (scroller.current?.clientHeight ?? 0)));
  }, [virtualizer, scroller]);

  // Open at the end, once there is something to show.
  useLayoutEffect(() => {
    if (!o.ready || opened.current || rows.length === 0) return;
    opened.current = true;
    stuck.current = true;
    toFoot();
  }, [o.ready, rows.length, toFoot]);

  // After every commit: at the foot, keep the foot in view (a row added or
  // grown while the reader was there); away, keep the anchor where it stood.
  const total = virtualizer.getTotalSize();
  useLayoutEffect(() => {
    const element = scroller.current;
    if (!opened.current || element === null) return;
    observe();
    if (stuck.current) {
      if (element.scrollHeight - element.scrollTop - element.clientHeight > FOOT_SLACK_PX) toFoot();
    } else if (!jumping.current) {
      const held = anchor.current;
      const index = held === null ? -1 : rowsNow.current.findIndex((row) => row.key === held.key);
      virtualizer.getVirtualItems();
      const item = index < 0 ? undefined : virtualizer.measurementsCache[index];
      if (held === null || item === undefined) capture();
      else {
        const target = Math.max(0, item.start + held.offset);
        if (Math.abs(element.scrollTop - target) > 0.5) {
          written.current = target;
          element.scrollTop = target;
          lastTop.current = element.scrollTop;
        }
      }
    }
    tell();
  });

  // A new width re-measures every row.
  useEffect(() => {
    const element = scroller.current;
    if (element === null) return;
    let width = element.clientWidth;
    const observer = new ResizeObserver(() => {
      const next = element.clientWidth;
      if (Math.abs(next - width) <= WIDTH_SLACK_PX) return;
      width = next;
      heights.current.clear();
      virtualizer.measure();
    });
    observer.observe(element);
    return () => observer.disconnect();
  }, [scroller, virtualizer]);

  // After every commit (its layout effects have written the scroll): the rows
  // in view, if they changed.
  const items = virtualizer.getVirtualItems();
  useEffect(() => {
    tellRange();
  });

  const scrollToLatest = useCallback(() => {
    stuck.current = true;
    awayFrom.current = null;
    toFoot();
    tell();
  }, [toFoot, tell]);

  const scrollToKey = useCallback(async (key: string) => {
    const index = rowsNow.current.findIndex((row) => row.key === key);
    const element = scroller.current;
    if (index < 0 || element === null) return false;
    stuck.current = false;
    awayFrom.current = turnsNow.current;
    jumping.current = true;
    try {
      virtualizer.scrollToIndex(index, { align: "start" });
      for (let frame = 0; frame < 60; frame += 1) {
        await nextFrame();
        const row = element.querySelector<HTMLElement>(`[data-key="${CSS.escape(key)}"]`);
        if (row === null) continue;
        const delta = row.getBoundingClientRect().top - element.getBoundingClientRect().top;
        const atEnd = element.scrollHeight - element.scrollTop - element.clientHeight <= 1;
        if (Math.abs(delta) <= 1 || (atEnd && delta > 0)) return true;
      }
      // Never placed in time: a row merely mounted is not at the top.
      return false;
    } finally {
      // The place the jump reached is the reader's from now on.
      jumping.current = false;
      capture();
    }
  }, [scroller, virtualizer, capture]);

  return { virtualizer, items, totalSize: total, box, measure: virtualizer.measureElement, scrollToLatest, scrollToKey };
}
