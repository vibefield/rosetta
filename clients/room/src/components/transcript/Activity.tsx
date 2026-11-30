import { useEffect, useId, useMemo, useRef, useState } from "react";
import type { ReactNode } from "react";
import type { TimelineEntry } from "@vibefield/rosetta-protocol";
import { clock } from "../../lib/format";
import type { ActivityItem } from "./activity-plan";
import { activityRowKey, summarizeActivity } from "./activity-plan";
import { useGroupDisclosure, useRowDisclosure } from "./disclosure-state";
import { useFoldPreference } from "./fold-preference";
import { FamilyGlyph, LineChevron } from "./glyphs";
import { MessagePreview } from "./MessagePreview";
import type { AttachmentFact, Segment } from "../../lib/transcript";
import { timelineImages } from "../../lib/transcript/images";
import { ActivityImagesContext, Attachments, useAttachmentActions } from "./Attachments";
import { scrollRowTo } from "./scroll-to-row";
import type { EarlierState } from "../../lib/transcript/head-state";
import "../../styles/transcript-activity.css";

export function revealActivityTarget(element: HTMLElement): void {
  if (element.getClientRects().length === 0) return;
  const scroller = element.closest<HTMLElement>(".tr-scroll");
  if (scroller !== null) scrollRowTo(scroller, element, "center");
  const target = element.matches("button, summary, [tabindex]") ? element
    : element.querySelector<HTMLElement>("summary, button, [tabindex]");
  target?.focus({ preventScroll: true });
}

/** What a force (a landing, a focus, a search hit, a revealed worker) does to a
 * run while it stands. A run that becomes forced is open in that same render,
 * whatever the reader chose before. A press under the force closes (or opens)
 * the run for as long as that same force stands; it is held here, not in the
 * disclosure store, so it never outlives the force. A new force opens the run
 * again. When the force ends, a run the reader pressed while forced is as the
 * reader left it before (the store's choice, else the fold preference); a run
 * the reader left alone stays open, and that open is then written to the store
 * as the reader's own choice. */
interface Forced {
  /** The force standing at the last render, or null. */
  readonly force: string | null;
  /** Whether the run is open under that force. */
  readonly open: boolean;
  /** Whether the reader pressed the head since the run was last unforced. */
  readonly pressed: boolean;
  /** A force just ended with no press under it: the run stays open until the
   * store holds that open. */
  readonly carry: boolean;
}

function nextForced(held: Forced, force: string | null): Forced {
  if (held.force === force) return held;
  if (force !== null) return { force, open: true, pressed: held.force !== null && held.pressed, carry: false };
  return { force: null, open: false, pressed: false, carry: !held.pressed };
}

/** A run's head, its rail and its list. The list draws its children only while
 * the run is open: a closed run mounts none of its rows, so `children` is a
 * function the group calls when it opens. */
export function ActivityGroup({ items, rows, partial, force, highlightedId, alive, onOpenAttachment, onReceipt,
  earlier, onLoadEarlier, teamLoading, teamError, onRetryTeam, children }: {
  readonly items: readonly ActivityItem[];
  readonly rows: readonly TimelineEntry[];
  readonly partial: boolean;
  readonly earlier: EarlierState["kind"];
  readonly onLoadEarlier: () => void;
  readonly teamLoading: boolean;
  readonly teamError: string | null;
  readonly onRetryTeam: () => void;
  /** The forces standing on this run besides a highlight (a landing, a search
   * hit inside a worker, a revealed worker), each named so that another one
   * reads as new; null when none stands. */
  readonly force: string | null;
  readonly highlightedId: string | null;
  readonly alive: (row: TimelineEntry) => boolean;
  readonly onOpenAttachment: (fact: AttachmentFact, row?: readonly AttachmentFact[]) => void;
  readonly onReceipt: (text: string) => void;
  readonly children: () => ReactNode;
}) {
  const preference = useFoldPreference();
  const keys = useMemo(() => rows.map(activityRowKey), [rows]);
  const [override, setOverride] = useGroupDisclosure(keys, preference.revision);
  const standing = highlightedId === null ? force : `${force === null ? "" : `${force} `}hit:${highlightedId}`;
  // Worked out in render, never by an effect: a search landing inside a run the
  // reader closed finds its row's element in the commit that lands, since a
  // closed run has none.
  const [held, setHeld] = useState<Forced>(() => ({ force: standing, open: standing !== null, pressed: false, carry: false }));
  const forced = nextForced(held, standing);
  if (forced !== held) setHeld(forced);
  const expanded = forced.force !== null ? forced.open : forced.carry || (override ?? !preference.folded);
  const listId = useId();
  const root = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!forced.carry) return;
    // The run stays open in render already; this makes that open the store's.
    setOverride(true);
    setHeld(current => current.carry ? { ...current, carry: false } : current);
  }, [forced.carry, setOverride]);
  useEffect(() => {
    if (highlightedId === null || !expanded) return;
    const frame = requestAnimationFrame(() => {
      const target = root.current?.querySelector<HTMLElement>(`[id][data-timeline-id="${CSS.escape(highlightedId)}"]`);
      if (target !== null && target !== undefined) revealActivityTarget(target);
    });
    return () => cancelAnimationFrame(frame);
  }, [expanded, highlightedId]);
  const summary = useMemo(() => summarizeActivity(items), [items]);
  const images = useMemo(() => timelineImages(rows), [rows]);
  const { open: openImage, reveal } = useAttachmentActions(onOpenAttachment, onReceipt, images);
  const running = summary.runningRows.some(alive);
  const text = summary.nouns.map(noun => [noun.text, noun.names.join(", "), noun.more > 0 ? `… ${noun.more} more` : ""].filter(Boolean).join(" ")).join(" · ");
  const range = summary.firstAt === null ? null : summary.lastAt === null || summary.firstAt === summary.lastAt
    ? clock(summary.firstAt) : `${clock(summary.firstAt)}–${clock(summary.lastAt)}`;
  const label = [partial ? "More activity to load" : null, teamLoading ? "Loading team activity" : null, text, summary.failed > 0 ? `${summary.failed} failed` : null,
    summary.interrupted > 0 ? `${summary.interrupted} interrupted` : null,
    summary.cancelled > 0 ? `${summary.cancelled} cancelled` : null, running ? "Running" : null, range].filter(Boolean).join(" · ");
  return <div className="tr-seg tr-activity" ref={root} data-partial={partial || undefined}>
    <button type="button" className="tr-line tr-fold tr-activity__head" aria-expanded={expanded}
      aria-controls={listId} aria-label={label} title={label} onClick={() => {
        if (!expanded && partial) onLoadEarlier();
        if (forced.force !== null) setHeld({ ...forced, open: !expanded, pressed: true });
        else {
          setOverride(!expanded);
          if (forced.carry) setHeld({ ...forced, carry: false });
        }
      }}>
      <span className="tr-line__g chev"><LineChevron /></span>
      <span className="tr-line__v">
        {partial && <span>More activity to load · </span>}
        {teamLoading && <span>Loading team activity · </span>}
        {summary.nouns.map((noun, index) => <span key={noun.key}>
          {index > 0 && " · "}{noun.text}{noun.names.length > 0 && <> <span className="names">{noun.names.join(", ")}{noun.more > 0 ? ` … ${noun.more} more` : ""}</span></>}
        </span>)}
      </span>
      <span className="tr-line__r">
        {summary.failed > 0 && <b>{summary.failed} failed</b>}
        {summary.interrupted > 0 && <span>{summary.interrupted} interrupted</span>}
        {summary.cancelled > 0 && <span>{summary.cancelled} cancelled</span>}
        {running && <span className="tr-activity__running"><i aria-hidden="true" />Running</span>}
        {range !== null && <span className="t">{range}</span>}
      </span>
    </button>
    <Attachments facts={images} onOpenAttachment={openImage} reveal={reveal} />
    <ActivityImagesContext.Provider value={openImage}>
      <div id={listId} className="tr-activity__list" hidden={!expanded}>
        {expanded && <>
          {partial && <div className="tr-activity__loading" role="status">
            {earlier === "fetching" || earlier === "revealing" ? "Loading earlier activity…" : <>
              <span>{earlier === "failed" ? "Could not load earlier activity." : "This activity continues in earlier history."}</span>
              <button type="button" onClick={onLoadEarlier}>{earlier === "failed" ? "Retry" : "Load more activity"}</button>
            </>}
          </div>}
          {(teamLoading || teamError !== null) && <div className="tr-activity__loading" role="status">
            <span>{teamError !== null ? "Could not load team messages." : "Loading team messages…"}</span>
            {teamError !== null && <button type="button" onClick={onRetryTeam}>Retry</button>}
          </div>}
          {children()}
        </>}
      </div>
    </ActivityImagesContext.Provider>
  </div>;
}

/** The second disclosure is independent of the room's outer fold preference. */
export function ActivityEvent({ domId, timelineId, label, summary, at, glyph, hit = false, forceOpen = false, failed = false, children }: {
  readonly domId: string; readonly timelineId: string; readonly label: string;
  readonly summary?: ReactNode; readonly at?: number | null; readonly glyph?: ReactNode;
  readonly hit?: boolean; readonly forceOpen?: boolean; readonly failed?: boolean; readonly children: ReactNode;
}) {
  const [open, setOpen] = useRowDisclosure(domId);
  useEffect(() => { if (hit || forceOpen) setOpen(true); }, [hit, forceOpen, setOpen]);
  return <details className="tr-activity-event" id={domId} data-timeline-id={timelineId}
    data-hit={hit || undefined} data-failed={failed || undefined} open={open || forceOpen}
    onToggle={event => setOpen(event.currentTarget.open)}>
    <summary>
      <span className="tr-activity-event__glyph">{glyph ?? <FamilyGlyph glyph="doc" />}</span>
      <span className="tr-activity-event__label"><strong>{label}</strong>{summary !== undefined && <span>{summary}</span>}</span>
      {at != null && <time>{clock(at)}</time>}
      <span className="chev"><LineChevron /></span>
    </summary>
    {(open || forceOpen) && <div className="tr-activity-event__body">{children}</div>}
  </details>;
}

export function ContextEvent({ segment, domId, hit, forceOpen, onReceipt }: {
  readonly segment: Extract<Segment, { kind: "marker" | "summary" }>;
  readonly domId: string; readonly hit: boolean; readonly forceOpen: boolean;
  readonly onReceipt: (text: string) => void;
}) {
  const summary = segment.kind === "summary";
  const label = summary ? `${segment.purpose} summary` : "Session notice";
  const canonical = segment.row.body.type === "summary" ? segment.row.body.text
    : segment.kind === "marker" && segment.notice.type === "command_output" ? segment.notice.output : null;
  return <ActivityEvent domId={domId} timelineId={segment.row.timeline_id} label={label}
    summary={summary ? undefined : segment.text} at={segment.at} hit={hit} forceOpen={forceOpen}
    failed={segment.kind === "marker" && segment.tone === "failed"}>
    <div className="tr-prose"><MessagePreview messageKey={domId} role="agent" title={label}
      matched={hit}
      text={segment.text} recordedText={canonical} onReceipt={onReceipt} /></div>
  </ActivityEvent>;
}
