// The document — §03's anatomy, drawn.
//
// Primary speech stays visible; adjacent secondary events share one activity
// fold (§04B), after ownership and team chronology. Blocks retain their
// sittings (§07), because a sticky pill's containing
// block is its parent and only a section per sitting makes the next pill push
// the previous one OUT instead of stacking on it.
//
// Everything the shipped column did keeps working here: the live watermark,
// the focus landing from a search hit, subthreads interleaved by timestamp for
// a parent-only link and anchored under their own delegate line when the link
// is proven, and the honest states for a session the daemon has not reached.
import { useContext, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { ReactNode } from "react";
import type { SessionRow } from "@vibefield/rosetta-protocol";
import type { AttachmentFact, PathFact } from "../../lib/transcript";
import type { LedgerLine } from "../../lib/transcript/ledger";
import {
  linkedChildSessionIds,
  standaloneWorkerSessions,
  teamMemberPresentations,
  teamChronology,
  teamParticipants,
  teamSessionIds,
  workerThreadLinks,
  workflowAttemptIndex,
} from "../../lib/transcript";
import type { TimelineFeed } from "../../lib/hooks";
import type { TimelineLayout } from "../../lib/transcript/use-transcript-tail";
import { useTeamTimelines } from "../../lib/hooks";
import { useRoom } from "../../room-context";
import { lastActive } from "../../lib/format";
import { sessionLastActive } from "../../lib/session-activity";
import { indexHistoryWindow } from "../../lib/transcript/history-window";
import { useViewerDay } from "./viewer-day";
import { EmptyState, Meter } from "../ui";
import { transcriptModel } from "./document-model";
import type { TranscriptModel } from "./document-model";
import { activityCuts, activityPlan, activityPlanMemo } from "./activity-plan";
import type { ActivityPlanMemo, ReadingBlock, ReadingSitting } from "./activity-plan";
import { readingBlockRows, retainReadingIdentity, sameValue } from "./reading-identity";
import { revealActivityTarget } from "./Activity";
import { DisclosureState } from "./disclosure-state";
import { ThreadNavigationContext } from "./thread-navigation";
import { drawChild, drawsFromScope, ReadingSittingView } from "./ReadingBlocks";
import type { LatestReading, ReadingActions, ReadingScope, ReadingView } from "./ReadingBlocks";
import type { ThreadFocus, ThreadIndex } from "./thread-index";
import { messageDomId, sessionContains } from "./thread-index";
import { KnownTeamRoster } from "./Team";
import {
  ImportAnnouncement, ImportBanner, ImportEmptyState, TranscriptUnavailableMark, useImportHold, useImportedAnnouncement,
} from "./ImportState";
import { importStanding } from "../../lib/import-state";
import type { ImportCourse } from "../../lib/import-state";

export interface TranscriptDocumentProps {
  readonly session: SessionRow;
  readonly model: TranscriptModel;
  readonly feed: TimelineFeed;
  /** The cold backfill is running: a streaming session is being INDEXED by the
   * daemon, not run by an agent — the watermark must not claim life. */
  readonly duringBackfill: boolean;
  /** When the running import opens a session it has not reached. */
  readonly importCourse?: ImportCourse | undefined;
  /** The session's agent, as a `runtime-close` promise names it. */
  readonly importAgent?: string | undefined;
  readonly index: ThreadIndex;
  readonly focus: ThreadFocus | null;
  readonly highlightedTimelineId: string | null;
  readonly onFocusConsumed: () => void;
  readonly onReceipt: (text: string) => void;
  readonly onOpenAttachment: (fact: AttachmentFact, row?: readonly AttachmentFact[]) => void;
  readonly onOpenPath: (path: PathFact) => void;
  readonly getRuntimeKind: (runtimeId: string) => string;
  readonly homeDirectory: string | null;
  /** The day list only exists where a menu can be drawn: the root column. */
  readonly onPillPress: ((element: HTMLElement, dayKey: string | null) => void) | null;
  /** The head of the document (§08), mounted above the first sitting. */
  readonly head?: ReactNode;
  readonly nested?: boolean;
  /** Root scroll surface observes the actual rendered team chronology. */
  readonly onTimelineLayout?: (layout: TimelineLayout) => void;
}

const NO_OTHER_SESSION: ReadonlyMap<string, string> = new Map();
const NO_LINES: readonly LedgerLine[] = [];

interface LegacyWorkflowChildIndex {
  readonly key: string;
  readonly ids: ReadonlySet<string>;
  readonly complete: boolean;
}

/** A value kept as the previous object while it is equal: what a block draws
 * from is re-derived on every arrival, and an equal one must not render it. */
function useRetained<T>(value: T): T {
  const held = useRef(value);
  if (held.current !== value && !sameValue(held.current, value)) held.current = value;
  return held.current;
}

export function TranscriptDocument({
  session,
  model: baseModel,
  feed,
  duringBackfill,
  importCourse,
  importAgent,
  index,
  focus,
  highlightedTimelineId: parentHighlightedTimelineId,
  onFocusConsumed,
  onReceipt,
  onOpenAttachment,
  onOpenPath,
  getRuntimeKind,
  homeDirectory,
  onPillPress,
  head,
  nested = false,
  onTimelineLayout,
}: TranscriptDocumentProps) {
  const { sessions } = useRoom();
  const navigation = useContext(ThreadNavigationContext);
  const childNavigation = useMemo(() => ({ ...navigation, depth: navigation.depth + 1 }), [navigation]);
  const runtimeKind = getRuntimeKind(session.runtime_id);
  // Stream state describes indexing. Only newly arriving conversation rows
  // can receive an activity accent, and it expires with recorded activity.
  const recentActivity = !duringBackfill &&
    lastActive(sessionLastActive(session), Date.now()) === "now";
  const directChildren = index.childrenByParent.get(session.id) ?? [];
  // What the root transcript says while the import has not reached it.
  const standing = nested ? null : importStanding(session, duringBackfill, directChildren.length > 0);
  const importHold = useImportHold(session, feed, !nested && duringBackfill);
  const teamIds = useMemo(
    () => teamSessionIds(session.id, directChildren, feed.rows),
    [session.id, directChildren, feed.rows],
  );
  // Re-derived on every arrival; kept as the previous set while it is equal.
  const teamIdSet = useRetained(useMemo(() => new Set(teamIds), [teamIds]));
  const teamFeed = useTeamTimelines(sessions, teamIds);
  const hasEarlier = !feed.snapshotReady || feed.earlier.kind !== "none";
  const chronology = useMemo(
    () => teamChronology(feed.rows, teamFeed.rowsBySession, { hasEarlier, ready: feed.snapshotReady }),
    [feed.rows, teamFeed.rowsBySession, hasEarlier, feed.snapshotReady],
  );
  const displayedRows = chronology.rows;
  const cuts = useMemo(() => activityCuts(feed.rows, feed.watermark, displayedRows), [feed.rows, feed.watermark, displayedRows]);
  // A pill's words are the drawing's: the derived model is re-derived when the viewer's day turns.
  const viewerDay = useViewerDay();
  const model = useMemo(
    () => {
        const derived =
          displayedRows === feed.rows
            ? baseModel
            : transcriptModel(displayedRows, session, homeDirectory, viewerDay.now, {
                sharedCollaborationSessionIds: teamIdSet,
                cutBefore: cuts.cutBefore,
              });
        if (chronology.duplicateRepresentatives.size === 0) return { ...derived, gaps: cuts.gaps };
        return {
          ...derived,
          gaps: cuts.gaps,
          representatives: new Map([
            ...derived.representatives,
            ...chronology.duplicateRepresentatives,
          ]),
        };
    },
    [
      displayedRows,
      feed.rows,
      baseModel,
      session,
      homeDirectory,
      teamIdSet,
      chronology.duplicateRepresentatives,
      cuts,
      viewerDay.now,
    ],
  );
  const previousReading = useRef<{ sessionId: string; reading: readonly ReadingSitting[] } | null>(null);
  // The plan's sittings as last made: an unchanged sitting is handed back, not made again.
  const planMemo = useRef<{ sessionId: string; memo: ActivityPlanMemo } | null>(null);
  if (planMemo.current?.sessionId !== session.id) planMemo.current = { sessionId: session.id, memo: activityPlanMemo() };
  const sittingsMade = planMemo.current.memo;
  const reading = useMemo(() => retainReadingIdentity(
    previousReading.current?.sessionId === session.id ? previousReading.current.reading : [], activityPlan(model.plan, {
    gaps: cuts.gaps, watermarkId: cuts.watermarkId, trailingGap: cuts.trailingGap, partial: !feed.snapshotReady || feed.earlier.kind !== "none",
  }, sittingsMade)), [session.id, model.plan, cuts, feed.snapshotReady, feed.earlier.kind]);
  useLayoutEffect(() => { previousReading.current = { sessionId: session.id, reading }; }, [session.id, reading]);
  const workflowAttempts = useRetained(useMemo(() => workflowAttemptIndex(displayedRows), [displayedRows]));
  const teamMembers = useRetained(useMemo(
    () =>
      teamMemberPresentations(
        feed.rows,
        index.byId,
        teamFeed.rowsBySession,
        teamFeed.responseRuntimesBySession,
        feed.snapshotReady && feed.earlier.kind === "none",
      ),
    [
      feed.rows,
      feed.snapshotReady,
      feed.earlier.kind,
      index.byId,
      teamFeed.rowsBySession,
      teamFeed.responseRuntimesBySession,
    ],
  ));
  const knownTeamSessions = useMemo(
    () => directChildren.filter((child) => teamIdSet.has(child.id)),
    [directChildren, teamIdSet],
  );
  const participants = useRetained(useMemo(
    () =>
      teamParticipants(
        teamMembers,
        knownTeamSessions,
        teamFeed.rowsBySession,
        teamFeed.responseRuntimesBySession,
      ),
    [
      teamMembers,
      knownTeamSessions,
      teamFeed.rowsBySession,
      teamFeed.responseRuntimesBySession,
    ],
  ));
  const responseRuntimesBySession = useRetained(teamFeed.responseRuntimesBySession);
  // Every reader asks it `?? session.id`, so a document whose rows are all its
  // own session's answers the same with no map: one arriving row then builds
  // none over every row (2026-11-29, the reader's arrival cost).
  const sessionByTimelineId = useMemo(
    () => displayedRows.every((row) => row.session_id === session.id)
      ? NO_OTHER_SESSION
      : new Map(displayedRows.map((row) => [row.timeline_id, row.session_id])),
    [displayedRows, session.id],
  );
  const focusTimelineId =
    focus !== null && (focus.sessionId === session.id || teamIdSet.has(focus.sessionId))
      ? (chronology.duplicateRepresentatives.get(focus.timelineId) ?? focus.timelineId)
      : null;
  const domIdOf = (timelineId: string) =>
    messageDomId(sessionByTimelineId.get(timelineId) ?? session.id, timelineId);
  useLayoutEffect(() => {
    onTimelineLayout?.({
      sessionId: session.id,
      rows: displayedRows,
      observedRows: [...feed.rows, ...[...teamFeed.rowsBySession.values()].flat()],
      ready: feed.snapshotReady && (feed.rows[0]?.session_id ?? session.id) === session.id,
      initialReady: teamFeed.historyReady || teamFeed.historyError !== null,
      readySessionIds: [session.id, ...(teamFeed.historyReady ? teamIds : [])],
      elementForRow: (row) => document.getElementById(messageDomId(row.session_id, row.timeline_id)),
      elementForAnchor: (timelineId) => {
        const representative = model.representatives.get(timelineId) ?? timelineId;
        return document.getElementById(messageDomId(sessionByTimelineId.get(representative) ?? session.id, representative));
      },
    });
  }, [onTimelineLayout, session.id, displayedRows, feed.snapshotReady, feed.rows, teamFeed.historyReady, teamFeed.historyError, teamFeed.rowsBySession, teamIds, model.representatives, sessionByTimelineId]);
  const teamFocus = focus !== null && teamIdSet.has(focus.sessionId) ? focus : null;
  const [teamHighlight, setTeamHighlight] = useState<string | null>(null);
  const teamFocusRequest = useRef<string | null>(null);
  const highlightedTimelineId = teamHighlight ?? parentHighlightedTimelineId;

  useEffect(() => {
    if (focus === null || focus.sessionId !== session.id) return;
    const drawnBy = chronology.duplicateRepresentatives.get(focus.timelineId);
    if (drawnBy === undefined) return;
    const element = document.getElementById(
      messageDomId(sessionByTimelineId.get(drawnBy) ?? session.id, drawnBy),
    );
    if (element === null) return;
    revealActivityTarget(element);
    setTeamHighlight(drawnBy);
    onFocusConsumed();
    window.setTimeout(() => setTeamHighlight(null), 1500);
  }, [
    focus,
    session.id,
    chronology.duplicateRepresentatives,
    sessionByTimelineId,
    onFocusConsumed,
  ]);

  useEffect(() => {
    if (teamFocus === null) {
      teamFocusRequest.current = null;
      return;
    }
    const drawnBy = model.representatives.get(teamFocus.timelineId) ?? null;
    if (drawnBy !== null) {
      const element = document.getElementById(
        messageDomId(sessionByTimelineId.get(drawnBy) ?? session.id, drawnBy),
      );
      if (element !== null) {
        revealActivityTarget(element);
        setTeamHighlight(drawnBy);
        onFocusConsumed();
        window.setTimeout(() => setTeamHighlight(null), 1500);
      }
      return;
    }

    const source = teamFeed.rowsBySession
      .get(teamFocus.sessionId)
      ?.find((row) => row.timeline_id === teamFocus.timelineId);
    if (source?.body.type === "collaboration" && source.body.event.channel === "coordinator" &&
      source.body.event.kind === "assignment") {
      onFocusConsumed();
      onReceipt("That message is private team context, not shared team chronology");
      return;
    }
    // A known delivery outside the current parent window needs its surrounding
    // conversation. Never draw a floating, apparently complete history island.
    if (!feed.snapshotReady) return;
    if (!teamFeed.historyReady) {
      if (teamFeed.historyError !== null) {
        onFocusConsumed();
        onReceipt("Could not load that team message. Retry the team history in the conversation.");
      }
      return;
    }
    if (source !== undefined && feed.earlier.kind !== "none") {
      if (feed.earlier.kind === "idle" || feed.earlier.kind === "held") feed.loadEarlier();
      if (feed.earlier.kind === "failed" && teamFocusRequest.current !== teamFocus.timelineId) {
        teamFocusRequest.current = teamFocus.timelineId;
        onReceipt("Could not load the surrounding conversation. Retry loading earlier history.");
      }
      return;
    }
    onFocusConsumed();
    onReceipt("That team message is no longer available");
  }, [
    teamFocus,
    teamFeed.historyReady,
    teamFeed.historyError,
    teamFeed.rowsBySession,
    feed,
    model,
    onFocusConsumed,
    onReceipt,
    session.id,
    sessionByTimelineId,
  ]);

  // Children this document owns. A proven `child_session_id` anchors an
  // ordinary Agent worker under its earliest line. Team members are consumed
  // above as roster + shared chronology and must never open duplicate threads.
  const workerChildren = directChildren.filter((child) => !teamIdSet.has(child.id));
  // A line links a worker only when this document has children: with none,
  // an arriving row gathers no line of the document (2026-11-29, the reader's
  // arrival cost).
  const childless = directChildren.length === 0;
  const ledgerLines = useMemo(
    () => childless ? NO_LINES :
      model.turns.flatMap((turn) =>
        turn.segments.flatMap((segment) => (segment.kind === "ledger" ? segment.lines : [])),
      ),
    [model, childless],
  );
  const workerLinks = useRetained(useMemo(
    () => workerThreadLinks(ledgerLines, session.id, index.byId, teamIdSet),
    [ledgerLines, session.id, index.byId, teamIdSet],
  ));
  // Protocol-v14 daemons built before workflow child references were added
  // omit `child_session_ids`. Resolve their lightweight workflow anchors once
  // so a rolling client upgrade remains exact instead of guessing from a
  // worker's arbitrary agent type/title. New daemons never take this path.
  const legacyWorkflowRows = useMemo(
    () => (feed.timelineMeta?.workflows ?? [])
      .filter((workflow) => workflow.child_session_ids === undefined)
      .map((workflow) => ({ id: workflow.id, timelineId: workflow.timeline_id })),
    [feed.timelineMeta],
  );
  const legacyWorkflowKey = `${session.id}\u0002${legacyWorkflowRows
    .map((workflow) => `${workflow.id}\u0000${workflow.timelineId ?? ""}`)
    .join("\u0001")}`;
  const [legacyWorkflowIndex, setLegacyWorkflowIndex] = useState<LegacyWorkflowChildIndex | null>(
    null,
  );
  useEffect(() => {
    if (legacyWorkflowRows.length === 0) {
      setLegacyWorkflowIndex(null);
      return;
    }
    let current = true;
    const anchors = legacyWorkflowRows.flatMap((workflow) =>
      workflow.timelineId === null ? [] : [workflow.timelineId]
    );
    void Promise.allSettled(
      anchors.map(async (timelineId) => {
        const row = await sessions.run(session.id, (client) => client.timelineEntry(session.id, timelineId));
        return linkedChildSessionIds(row);
      }),
    ).then((results) => {
      if (!current) return;
      const ids = new Set(
        results.flatMap((result) => result.status === "fulfilled" ? result.value : []),
      );
      setLegacyWorkflowIndex({
        key: legacyWorkflowKey,
        ids,
        complete: anchors.length === legacyWorkflowRows.length
          && results.every((result) => result.status === "fulfilled"),
      });
    });
    return () => {
      current = false;
    };
  }, [legacyWorkflowKey, session.id, sessions]);
  const indexedWorkflowChildren = useMemo(
    () => {
      const ids = new Set(
        (feed.timelineMeta?.workflows ?? []).flatMap(
          (workflow) => workflow.child_session_ids ?? [],
        ),
      );
      const legacyReady = feed.timelineMeta !== null
        && (legacyWorkflowRows.length === 0
          || (legacyWorkflowIndex?.key === legacyWorkflowKey && legacyWorkflowIndex.complete));
      if (legacyWorkflowIndex?.key === legacyWorkflowKey) {
        for (const id of legacyWorkflowIndex.ids) ids.add(id);
      }
      if (!legacyReady) {
        // Until every old-daemon anchor answers, fail closed only for children
        // whose sidecar proves delegation but supplies no ordinary Agent tool
        // owner. Exact ordinary workers and parent-only children still render.
        for (const child of workerChildren) {
          if (
            child.delegation !== null
            && child.delegation.parent_tool_native_id == null
          ) ids.add(child.id);
        }
      }
      return ids;
    }, [
      feed.timelineMeta,
      legacyWorkflowIndex,
      legacyWorkflowKey,
      legacyWorkflowRows.length,
      workerChildren,
    ]
  );
  const standalone = standaloneWorkerSessions(
    workerChildren,
    workerLinks,
    indexedWorkflowChildren,
  );
  const needsCoverage = feed.snapshotReady && standalone.length > 0;
  const coverage = useMemo(() => needsCoverage ? indexHistoryWindow(feed.rows) : null, [feed.rows, needsCoverage]);
  const floating = standalone.filter(child =>
    (!hasEarlier || child.delegation?.parent_tool_native_id == null) &&
    coverage?.contains(child.activity?.first_at ?? child.started_at, hasEarlier));
  useEffect(() => {
    if (focus === null || !hasEarlier || !feed.snapshotReady) return;
    const child = workerChildren.find(child => sessionContains(child.id, focus.sessionId, index.byId));
    if (child === undefined || workerLinks.anchorRowByChild.has(child.id) || floating.some(row => row.id === child.id)) return;
    if (feed.earlier.kind === "idle" || feed.earlier.kind === "held") feed.loadEarlier();
  }, [focus, hasEarlier, feed, workerChildren, workerLinks, floating, index.byId]);
  const [revealedWorker, setRevealedWorker] = useState<{
    readonly childId: string;
    readonly anchorTimelineId: string;
    readonly request: number;
  } | null>(null);
  const revealRequest = useRef(0);
  const revealLinkedWorker = (childId: string) => {
    const anchorTimelineId = workerLinks.anchorRowByChild.get(childId);
    if (anchorTimelineId === undefined) return;
    revealRequest.current += 1;
    setRevealedWorker({ childId, anchorTimelineId, request: revealRequest.current });
  };

  useEffect(() => {
    if (revealedWorker === null) return;
    const frame = window.requestAnimationFrame(() => {
      const element = document.getElementById(messageDomId(session.id, revealedWorker.anchorTimelineId));
      if (element !== null) revealActivityTarget(element);
    });
    return () => window.cancelAnimationFrame(frame);
  }, [revealedWorker, session.id]);

  // One handler object per session for every block; each member reads the
  // document's latest value. It is written while this document renders, so a
  // block rendering in the same pass reads this pass's values (the session of a
  // row that just arrived among them).
  const latest = useRef<LatestReading | null>(null);
  latest.current = {
    domIdOf,
    onReceipt,
    onOpenAttachment,
    onOpenPath,
    getRuntimeKind,
    onFocusConsumed,
    onLoadEarlier: feed.loadEarlier,
    onRetryTeam: teamFeed.retry,
    onOpenLinkedChild: revealLinkedWorker,
    onPillPress: (element, dayKey) => onPillPress?.(element, dayKey),
  };
  const actions = useMemo<ReadingActions>(() => {
    const now = () => latest.current!;
    return {
      sessionId: session.id,
      domIdOf: (timelineId) => now().domIdOf(timelineId),
      onReceipt: (text) => now().onReceipt(text),
      onOpenAttachment: (fact, row) => now().onOpenAttachment(fact, row),
      onOpenPath: (path) => now().onOpenPath(path),
      getRuntimeKind: (runtimeId) => now().getRuntimeKind(runtimeId),
      onFocusConsumed: () => now().onFocusConsumed(),
      onLoadEarlier: () => now().onLoadEarlier(),
      onRetryTeam: () => now().onRetryTeam(),
      onOpenLinkedChild: (childId) => now().onOpenLinkedChild(childId),
      onPillPress: (element, dayKey) => now().onPillPress(element, dayKey),
    };
  }, [session.id]);
  const view = useMemo<ReadingView>(() => ({
    sessionId: session.id,
    runtimeKind,
    recentActivity,
    watermark: feed.watermark,
    highlightedTimelineId,
    focusTimelineId,
    earlier: feed.earlier.kind,
    teamLoading: !teamFeed.historyReady,
    teamError: teamFeed.historyError,
  }), [session.id, runtimeKind, recentActivity, feed.watermark, highlightedTimelineId, focusTimelineId,
    feed.earlier.kind, teamFeed.historyReady, teamFeed.historyError]);
  const revealedChildId = revealedWorker?.childId ?? null;
  const revealedRequest = revealedWorker?.request ?? 0;
  const scope = useMemo<ReadingScope>(() => ({
    index, focus, revealedChildId, revealRequest: revealedRequest, duringBackfill, homeDirectory, workerLinks,
    workflowAttempts, teamMembers, participants, teamIdSet, responseRuntimesBySession,
  }), [index, focus, revealedChildId, revealedRequest, duringBackfill, homeDirectory, workerLinks, workflowAttempts,
    teamMembers, participants, teamIdSet, responseRuntimesBySession]);
  // Whether a sitting holds a block that draws from the scope, kept per
  // sitting entry and per block for as long as what `drawsFromScope` reads of
  // the scope (its team members and worker links) is the same objects: a scope
  // made again for a session list made again reads no block, and a sitting made
  // again reads only its blocks made again (2026-11-29, the reader's arrival cost).
  const [drawsScope] = useState(() => new WeakMap<ReadingSitting | ReadingBlock, {
    readonly teamMembers: ReadingScope["teamMembers"];
    readonly workerLinks: ReadingScope["workerLinks"];
    readonly draws: boolean;
  }>());
  const drawnFrom = (entry: ReadingSitting | ReadingBlock): boolean | undefined => {
    const known = drawsScope.get(entry);
    return known !== undefined && known.teamMembers === scope.teamMembers && known.workerLinks === scope.workerLinks
      ? known.draws : undefined;
  };
  const blockDrawsScope = (block: ReadingBlock): boolean => {
    const known = drawnFrom(block);
    if (known !== undefined) return known;
    const draws = readingBlockRows(block).some((row) => drawsFromScope(row, scope));
    drawsScope.set(block, { teamMembers: scope.teamMembers, workerLinks: scope.workerLinks, draws });
    return draws;
  };
  const sittingDrawsScope = (entry: ReadingSitting): boolean => {
    const known = drawnFrom(entry);
    if (known !== undefined) return known;
    const draws = entry.blocks.some(blockDrawsScope);
    drawsScope.set(entry, { teamMembers: scope.teamMembers, workerLinks: scope.workerLinks, draws });
    return draws;
  };
  // A worker with no anchoring line is drawn before the first block that
  // starts after it began; the rest follow the last sitting. A sitting's
  // placement is kept as the previous object while it is equal.
  const placedBefore = useRef(new Map<string, ReadonlyMap<string, readonly SessionRow[]>>());
  const placements = new Map<string, ReadonlyMap<string, readonly SessionRow[]>>();
  let floatingAt = 0;
  if (floating.length > 0) {
    for (const entry of reading) {
      const placed = new Map<string, SessionRow[]>();
      for (const block of entry.blocks) {
        const before: SessionRow[] = [];
        while (floatingAt < floating.length && (block.at === null || floating[floatingAt]!.started_at <= block.at)) {
          before.push(floating[floatingAt]!);
          floatingAt += 1;
        }
        if (before.length > 0) placed.set(block.key, before);
      }
      if (placed.size === 0) continue;
      const key = entry.renderKey ?? entry.sitting.key;
      const held = placedBefore.current.get(key);
      placements.set(key, held !== undefined && sameValue(held, placed) ? held : placed);
    }
  }
  placedBefore.current = placements;
  const trailing = floating.slice(floatingAt);
  const showPills = model.sittings.length > 1;

  const partialParentHistory = !feed.snapshotReady || feed.earlier.kind !== "none";
  const hasSafeRosterLine = [...teamMembers.values()].some(
    (member) => member.operation === "known",
  );
  // A session the import has not reached (or whose rows are still the empty
  // Pending ones) shows that alone: its children wait with it.
  const importFace = !nested && feed.snapshotReady && model.plan.length === 0 &&
    (standing === "not-imported" || importHold);
  const showKnownTeam = !importFace &&
    knownTeamSessions.length > 0 &&
    (teamMembers.size === 0 || (partialParentHistory && !hasSafeRosterLine));
  const empty = importFace || (model.plan.length === 0 && floating.length === 0 && !showKnownTeam);
  const imported = useImportedAnnouncement(importFace, !importFace && model.plan.length > 0);
  return (
    <ThreadNavigationContext.Provider value={childNavigation}>
    <DisclosureState key={session.id}>
      {head}
      {!nested && <ImportAnnouncement opened={imported} />}
      {!nested && duringBackfill && standing === null && !importHold && <ImportBanner />}
      {standing === "unavailable" && !empty && <TranscriptUnavailableMark />}
      {showKnownTeam && (
        <KnownTeamRoster
          sessions={knownTeamSessions}
          rowsBySession={teamFeed.rowsBySession}
          responseRuntimesBySession={teamFeed.responseRuntimesBySession}
          historyReady={teamFeed.historyReady}
          historyError={teamFeed.historyError}
          onRetry={teamFeed.retry}
        />
      )}
      {reading.map((entry) => {
        const key = entry.renderKey ?? entry.sitting.key;
        const placed = placements.get(key) ?? null;
        return <ReadingSittingView key={key} entry={entry} showPills={showPills} view={view}
          scope={placed !== null || sittingDrawsScope(entry) ? scope : null} floating={placed} actions={actions} />;
      })}
      {!importFace && trailing.map((child) => drawChild(scope, actions, child, false))}
      {empty &&
        feed.snapshotReady &&
        (nested ? (
          <p className="tr-quiet">
            {session.stream_state === "indexed"
              ? "No readable messages in this subthread."
              : "This subthread has not been indexed yet."}
          </p>
        ) : importFace || standing === "unavailable" ? (
          <ImportEmptyState standing={importFace ? "not-imported" : "unavailable"} duringBackfill={duringBackfill}
            course={importCourse} agent={importAgent} />
        ) : session.stream_state !== "indexed" ? (
          <EmptyState
            title={
              duringBackfill ? "Indexing history" : "History not yet available"
            }
            description={duringBackfill
              ? "This session's messages appear here once they are indexed."
              : "No readable messages have been indexed for this session yet."}
          >
            {/* No amount is known for one session: the meter sweeps. */}
            {duringBackfill && <Meter fraction={null} />}
          </EmptyState>
        ) : (
          <EmptyState
            title="Nothing readable yet"
            description="This session has no readable timeline rows in the index."
          />
        ))}
      {session.stream_state === "streaming" && (
        <div className="tr-mark" title="Some source records have not been fully indexed">
          {duringBackfill ? "indexing history" : "history incomplete"}
        </div>
      )}
    </DisclosureState>
    </ThreadNavigationContext.Provider>
  );
}
