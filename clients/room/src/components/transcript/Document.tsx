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
import { Fragment, memo, useContext, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { ComponentProps, ReactNode } from "react";
import type { ParticipantColor, SessionRow, TimelineEntry } from "@vibefield/rosetta-protocol";
import type {
  AttachmentFact,
  LedgerLine,
  PathFact,
  RuntimeProfile,
  Segment,
  TeamMemberPresentation,
  TeamParticipantPresentation,
  WorkerThreadLinks,
  WorkflowAttemptIndex,
} from "../../lib/transcript";
import type { EarlierState } from "../../lib/transcript/head-state";
import {
  collaborationStamp,
  linkedChildSessionIds,
  participantPresentation,
  runtimeProfile,
  runSummary,
  standaloneWorkerSessions,
  taskBoundedReportWork,
  teamMemberPresentations,
  teamChronology,
  teamParticipants,
  teamSessionIds,
  workerThreadLinks,
  workflowAttemptIndex,
  workflowAttemptsFor,
} from "../../lib/transcript";
import type { TimelineFeed } from "../../lib/hooks";
import type { TimelineLayout } from "../../lib/transcript/use-transcript-tail";
import { useTeamTimelines } from "../../lib/hooks";
import { useRoom } from "../../room-context";
import { lastActive } from "../../lib/format";
import { sessionLastActive } from "../../lib/session-activity";
import { withinHistoryWindow } from "../../lib/transcript/history-window";
import { useViewerDay } from "./viewer-day";
import { EmptyState, Meter } from "../ui";
import { Anchor } from "./Anchor";
import { DayPill, Sitting } from "./DayPill";
import { transcriptModel } from "./document-model";
import type { TranscriptModel } from "./document-model";
import { activityCuts, activityPlan } from "./activity-plan";
import type { ActivityItem, ReadingBlock, ReadingSitting } from "./activity-plan";
import { readingBlockRows, retainReadingIdentity, sameValue } from "./reading-identity";
import { ActivityGroup, ContextEvent, revealActivityTarget } from "./Activity";
import { messageAttachments } from "../../lib/transcript/images";
import { DisclosureState } from "./disclosure-state";
import { ThreadNavigationContext } from "./thread-navigation";
import { Ledger } from "./Ledger";
import { GapMarker, Marker, Watermark } from "./Marker";
import { Compaction } from "./Compaction";
import { Prompt } from "./Prompt";
import { SegmentActs } from "./Prose";
import { AuthoredMessage } from "./AuthoredMessage";
import { ResponseHead } from "./ResponseHead";
import { Subthread } from "./Subthread";
import type { ThreadFocus, ThreadIndex } from "./thread-index";
import { messageDomId, sessionContains } from "./thread-index";
import { ThoughtLine } from "./Thinking";
import type { TeamReportWorkPresentation } from "./Team";
import { KnownTeamRoster, TeamEvent, TeamWorkthread } from "./Team";
import {
  ImportAnnouncement, ImportBanner, ImportEmptyState, TranscriptUnavailableMark, useImportHold, useImportedAnnouncement,
} from "./ImportState";
import { importStanding } from "../../lib/import-state";
import type { ImportCourse } from "../../lib/import-state";

/** Mounted only by an open work disclosure; ordinary team traffic carries no private work. */
function LazyReportWork({ report, ...props }: {
  report: TimelineEntry;
} & Omit<ComponentProps<typeof ReportWorkDocument>, "rows" | "startedAt" | "endedAt">) {
  const [rows, setRows] = useState<TimelineEntry[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const { sessions } = useRoom();
  useEffect(() => {
    const controller = new AbortController();
    setRows(null);
    setError(null);
    void sessions.run(report.session_id, (client) =>
      client.reportWork(report.session_id, report.timeline_id, controller.signal)).then(
      (rows) => { if (!controller.signal.aborted) setRows(rows); },
      (error: unknown) => { if (!controller.signal.aborted) setError(error instanceof Error ? error.message : "The recorded work is unavailable"); },
    );
    return () => controller.abort();
  }, [report, sessions]);
  if (error !== null) return <p className="tr-quiet">{error}</p>;
  if (rows === null) return <p className="tr-quiet">Loading recorded work…</p>;
  const work = taskBoundedReportWork(report, rows);
  if (work === null) return <p className="tr-quiet">The recorded work is no longer available.</p>;
  return (
    <>
      <p className="tr-quiet">{work.actionCount} {work.actionCount === 1 ? "action" : "actions"}</p>
      <ReportWorkDocument {...props} rows={work.rows} startedAt={work.startedAt} endedAt={work.endedAt} />
    </>
  );
}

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

interface LegacyWorkflowChildIndex {
  readonly key: string;
  readonly ids: ReadonlySet<string>;
  readonly complete: boolean;
}

function staticTimelineFeed(rows: readonly TimelineEntry[]): TimelineFeed {
  const nothing = () => undefined;
  return {
    rows: [...rows],
    snapshotReady: true,
    error: null,
    retry: nothing,
    timelineMeta: null,
    status: "live",
    watermark: null,
    earlier: { kind: "none" },
    earlierNotice: null,
    earlierAbove: 0,
    landed: null,
    holdEarlier: nothing,
    revealEarlier: nothing,
    retryEarlier: nothing,
    dismissEarlierNotice: nothing,
    canLoadEarlier: false,
    loadEarlier: nothing,
    loadAnchor: async () => false,
  };
}

function ReportWorkDocument({
  session,
  rows,
  name,
  color,
  runtime,
  startedAt,
  endedAt,
  index,
  onReceipt,
  onOpenAttachment,
  onOpenPath,
  getRuntimeKind,
  homeDirectory,
}: {
  readonly session: SessionRow;
  readonly rows: readonly TimelineEntry[];
  readonly name: string | null;
  readonly color: ParticipantColor | null;
  readonly runtime: RuntimeProfile;
  readonly startedAt: number | null;
  readonly endedAt: number | null;
  readonly index: ThreadIndex;
  readonly onReceipt: (text: string) => void;
  readonly onOpenAttachment: (fact: AttachmentFact, row?: readonly AttachmentFact[]) => void;
  readonly onOpenPath: (path: PathFact) => void;
  readonly getRuntimeKind: (runtimeId: string) => string;
  readonly homeDirectory: string | null;
}) {
  const boundedSession = useMemo(
    () => ({ ...session, stream_state: "indexed" as const }),
    [session],
  );
  const feed = useMemo(() => staticTimelineFeed(rows), [rows]);
  // A pill's words are the drawing's: the model is re-derived when the viewer's day turns.
  const viewerDay = useViewerDay();
  const model = useMemo(
    () => transcriptModel(rows, boundedSession, homeDirectory, viewerDay.now),
    [rows, boundedSession, homeDirectory, viewerDay.now],
  );
  const scopedIndex = useMemo<ThreadIndex>(() => {
    const linked = new Set(rows.flatMap((row) => linkedChildSessionIds(row)));
    const childrenByParent = new Map(index.childrenByParent);
    childrenByParent.set(
      session.id,
      (index.childrenByParent.get(session.id) ?? []).filter((child) => linked.has(child.id)),
    );
    return { byId: index.byId, childrenByParent };
  }, [rows, session.id, index]);

  return (
    <TeamWorkthread
      name={name}
      color={color}
      runtime={runtime}
      startedAt={startedAt}
      endedAt={endedAt}
    >
      <TranscriptDocument
        session={boundedSession}
        model={model}
        feed={feed}
        duringBackfill={false}
        index={scopedIndex}
        focus={null}
        highlightedTimelineId={null}
        onFocusConsumed={() => undefined}
        onReceipt={onReceipt}
        onOpenAttachment={onOpenAttachment}
        onOpenPath={onOpenPath}
        getRuntimeKind={getRuntimeKind}
        homeDirectory={homeDirectory}
        onPillPress={null}
        nested
      />
    </TeamWorkthread>
  );
}

/* ── a reading block, drawn on its own ───────────────────────────────────
 *
 * One arriving row must cost the blocks it changed, not the document. So each
 * reading block is a memoised component whose props are the block itself (kept
 * as the same object while its rows are, `reading-identity.ts`), primitives
 * scoped to that block, and handlers that never change within a session. A
 * sitting is memoised the same way on its entry. */

/** What a block calls rather than holds. One object per session; each member
 * reads the document's latest value through a ref, so a memoised block never
 * calls a stale handler and a new handler from the host renders no block. */
interface ReadingActions {
  readonly sessionId: string;
  readonly domIdOf: (timelineId: string) => string;
  readonly onReceipt: (text: string) => void;
  readonly onOpenAttachment: (fact: AttachmentFact, row?: readonly AttachmentFact[]) => void;
  readonly onOpenPath: (path: PathFact) => void;
  readonly getRuntimeKind: (runtimeId: string) => string;
  readonly onFocusConsumed: () => void;
  readonly onLoadEarlier: () => void;
  readonly onRetryTeam: () => void;
  readonly onOpenLinkedChild: (childId: string) => void;
  readonly onPillPress: (element: HTMLElement, dayKey: string | null) => void;
}
type LatestReading = Omit<ReadingActions, "sessionId">;

/** The document's facts a block draws only when it holds team traffic, a
 * worker's thread or a workflow run. Any other block gets none of it, so a
 * new index or roster renders only the blocks that show them. */
interface ReadingScope {
  readonly index: ThreadIndex;
  readonly focus: ThreadFocus | null;
  readonly revealedChildId: string | null;
  /** Which request revealed it: each request is a force of its own. */
  readonly revealRequest: number;
  readonly duringBackfill: boolean;
  readonly homeDirectory: string | null;
  readonly workerLinks: WorkerThreadLinks;
  readonly workflowAttempts: WorkflowAttemptIndex;
  readonly teamMembers: ReadonlyMap<string, TeamMemberPresentation>;
  readonly participants: ReadonlyMap<string, TeamParticipantPresentation>;
  readonly teamIdSet: ReadonlySet<string>;
  readonly responseRuntimesBySession: ReturnType<typeof useTeamTimelines>["responseRuntimesBySession"];
}

const EMPTY_SCOPE: ReadingScope = {
  index: { byId: new Map(), childrenByParent: new Map() },
  focus: null,
  revealedChildId: null,
  revealRequest: 0,
  duringBackfill: false,
  homeDirectory: null,
  workerLinks: { anchorRowByChild: new Map(), childrenByRow: new Map(), referencedChildIdsByRow: new Map() },
  workflowAttempts: { byRunId: new Map(), byTimelineId: new Map() },
  teamMembers: new Map(),
  participants: new Map(),
  teamIdSet: new Set(),
  responseRuntimesBySession: new Map(),
};

/** The document's own state every block reads a part of: primitives only, so
 * an arrival that changes none of them renders no sitting it did not change. */
interface ReadingView {
  readonly sessionId: string;
  readonly runtimeKind: string;
  readonly recentActivity: boolean;
  readonly watermark: number | null;
  readonly highlightedTimelineId: string | null;
  readonly focusTimelineId: string | null;
  readonly earlier: EarlierState["kind"];
  readonly teamLoading: boolean;
  readonly teamError: string | null;
}

/** Whether a row draws from the scope: team traffic, a workflow run, a team
 * member's start, or a line that owns or names a worker's thread. */
function drawsFromScope(row: TimelineEntry, scope: ReadingScope): boolean {
  return row.body.type === "collaboration"
    || (row.body.type === "tool_use" && row.body.tool.action.type === "workflow")
    || scope.teamMembers.has(row.timeline_id)
    || scope.workerLinks.childrenByRow.has(row.timeline_id)
    || scope.workerLinks.referencedChildIdsByRow.has(row.timeline_id);
}

/** A value kept as the previous object while it is equal: what a block draws
 * from is re-derived on every arrival, and an equal one must not render it. */
function useRetained<T>(value: T): T {
  const held = useRef(value);
  if (held.current !== value && !sameValue(held.current, value)) held.current = value;
  return held.current;
}

interface BlockDrawing {
  readonly hit: string | null;
  readonly focusId: string | null;
  readonly aliveAfter: number | null;
  readonly scope: ReadingScope;
  readonly actions: ReadingActions;
}

function aliveIn(d: BlockDrawing, row: TimelineEntry): boolean {
  return d.aliveAfter !== null && row.session_id === d.actions.sessionId && row.ordinal > d.aliveAfter;
}

function drawChild(scope: ReadingScope, actions: ReadingActions, child: SessionRow, anchored: boolean): ReactNode {
  return (
    <Subthread
      key={child.id}
      session={child}
      anchored={anchored}
      duringBackfill={scope.duringBackfill}
      index={scope.index}
      focus={scope.focus}
      onFocusConsumed={actions.onFocusConsumed}
      onReceipt={actions.onReceipt}
      onOpenAttachment={actions.onOpenAttachment}
      onOpenPath={actions.onOpenPath}
      getRuntimeKind={actions.getRuntimeKind}
      homeDirectory={scope.homeDirectory}
    />
  );
}

function childrenOf(scope: ReadingScope, line: LedgerLine): readonly SessionRow[] {
  return scope.workerLinks.childrenByRow.get(line.rows[0]!.timeline_id) ?? [];
}

/** A search hit landed inside a worker this line owns, or the reader asked for it. */
function childFocused(scope: ReadingScope, line: LedgerLine): boolean {
  const focus = scope.focus;
  return childrenOf(scope, line).some((child) =>
    (focus !== null && sessionContains(child.id, focus.sessionId, scope.index.byId))
    || child.id === scope.revealedChildId);
}

/** The same two forces, each named, so that a run can tell a new one from the
 * one it was pressed under: a search hit inside a worker is named by its row,
 * and a reveal by its request, so revealing a worker again is a new force. */
function childForces(scope: ReadingScope, line: LedgerLine): string[] {
  const focus = scope.focus;
  return childrenOf(scope, line).flatMap((child) => [
    ...(focus !== null && sessionContains(child.id, focus.sessionId, scope.index.byId)
      ? [`focus:${focus.sessionId}:${focus.timelineId}`] : []),
    ...(child.id === scope.revealedChildId ? [`worker:${child.id}:${scope.revealRequest}`] : []),
  ]);
}

function reportWorkFor(d: BlockDrawing, row: TimelineEntry): TeamReportWorkPresentation | null {
  if (row.body.type !== "collaboration") return null;
  const event = row.body.event;
  if (event.kind !== "report" || event.source_session_id === null || event.source_response_id === null
      || event.work_start_timeline_id === null || event.work_end_timeline_id === null) return null;
  const { scope, actions } = d;
  const memberSession = scope.index.byId.get(event.source_session_id);
  if (memberSession === undefined || !scope.teamIdSet.has(memberSession.id)) return null;
  const participant = participantPresentation(scope.participants, event.sender, event.team);
  return {
    actionCount: null,
    startedAt: null,
    endedAt: null,
    content: <LazyReportWork key={`${row.session_id}:${row.timeline_id}`} report={row} session={memberSession}
      name={event.sender} color={event.color ?? participant?.color ?? null}
      runtime={participant?.runtime ?? runtimeProfile([], memberSession.delegation?.configured_model ?? null,
        scope.responseRuntimesBySession.get(memberSession.id) ?? [])}
      index={scope.index} onReceipt={actions.onReceipt} onOpenAttachment={actions.onOpenAttachment}
      onOpenPath={actions.onOpenPath} getRuntimeKind={actions.getRuntimeKind} homeDirectory={scope.homeDirectory} />,
  };
}

function drawSegment(d: BlockDrawing, segment: Segment, embedded = false): ReactNode {
  const { scope, actions } = d;
  const rowId = segment.kind === "ledger" ? segment.rows[0]!.timeline_id : segment.row.timeline_id;
  const hit = d.hit === rowId;
  switch (segment.kind) {
    case "ledger":
      return (
        <Ledger
          key={segment.key}
          embedded={embedded}
          members={segment.members}
          summary={segment.summary}
          anchor={
            !embedded && segment.summary.closedByDefault ? (
              <Anchor
                at={segment.at}
                sessionId={segment.rows[0]!.session_id}
                timelineId={rowId}
                onReceipt={actions.onReceipt}
              />
            ) : null
          }
          domIdOf={actions.domIdOf}
          highlightedTimelineId={d.hit}
          focusTimelineId={d.focusId}
          alive={(line) => aliveIn(d, line.rows[0]!)}
          hasChildren={(line) => childrenOf(scope, line).length > 0}
          childFocused={(line) => childFocused(scope, line)}
          subthreadsFor={(line: LedgerLine) =>
            childrenOf(scope, line).map((child) =>
              ({ childSessionId: child.id, node: drawChild(scope, actions, child, true) }),
            )
          }
          workflowAttemptsFor={(line) => workflowAttemptsFor(scope.workflowAttempts, line.rows[0]!)}
          linkedChildId={(line) =>
            scope.workerLinks.referencedChildIdsByRow.get(line.rows[0]!.timeline_id)?.[0] ?? null
          }
          onOpenLinkedChild={actions.onOpenLinkedChild}
          teamMemberFor={(line) =>
            line.rows
              .map((row) => scope.teamMembers.get(row.timeline_id) ?? null)
              .find((member) => member !== null) ?? null
          }
          onOpenPath={actions.onOpenPath}
          onOpenAttachment={actions.onOpenAttachment}
        />
      );
    case "thinking":
      // A thought alone is a run of one, drawn as its line (Q10 A).
      return (
        <ThoughtLine
          key={segment.key}
          text={segment.text}
          embedded={embedded}
          spanMs={segment.spanMs}
          domId={actions.domIdOf(rowId)}
          timelineId={rowId}
          hit={hit}
          forceOpen={d.focusId === rowId}
          anchor={
            <Anchor
              at={segment.at}
              sessionId={segment.row.session_id}
              timelineId={rowId}
              onReceipt={actions.onReceipt}
            />
          }
        />
      );
    case "marker":
      if (segment.notice.type === "permission_requested") return <Marker key={segment.key}
        text={segment.text} tone={segment.tone} domId={actions.domIdOf(rowId)} timelineId={rowId} hit={hit} />;
      return <ContextEvent key={segment.key} segment={segment} domId={actions.domIdOf(rowId)} hit={hit}
        forceOpen={d.focusId === rowId} onReceipt={actions.onReceipt} />;
    case "summary":
      return <ContextEvent key={segment.key} segment={segment} domId={actions.domIdOf(rowId)} hit={hit}
        forceOpen={d.focusId === rowId} onReceipt={actions.onReceipt} />;
    case "compaction":
      return (
        <Compaction
          key={segment.key}
          text={segment.text}
          domId={actions.domIdOf(rowId)}
          timelineId={rowId}
          hit={segment.rows.some((row) => row.timeline_id === d.hit)}
          forceOpen={segment.rows.some((row) => row.timeline_id === d.focusId)}
          onReceipt={actions.onReceipt}
        />
      );
    case "prose":
      return (
        <div
          className="tr-seg tr-prose ah-syntax"
          key={segment.key}
          id={actions.domIdOf(rowId)}
          data-timeline-id={rowId}
          data-hit={hit || undefined}
        >
          <Anchor
            at={segment.at}
            sessionId={segment.row.session_id}
            timelineId={rowId}
            onReceipt={actions.onReceipt}
          />
          <AuthoredMessage text={segment.text} attachments={segment.attachments}
            recordedText={segment.row.body.type === "agent" ? segment.row.body.text : null}
            messageKey={`${segment.row.session_id}:${rowId}`} role="agent"
            onReceipt={actions.onReceipt} onOpenAttachment={actions.onOpenAttachment} />
          {segment.citationLabels.length > 0 && (
            <p className="tr-cites">
              {segment.citationLabels.map((label, at) => (
                <span key={at}>{label}</span>
              ))}
            </p>
          )}
          <SegmentActs text={segment.text ?? ""} onReceipt={actions.onReceipt} />
        </div>
      );
    case "collaboration": {
      const sourceMember = scope.teamIdSet.has(segment.row.session_id)
        ? scope.index.byId.get(segment.row.session_id)
        : undefined;
      const inferredRecipient =
        segment.event.channel === "coordinator" && segment.event.recipient === null
          ? (sourceMember?.title ?? sourceMember?.native_session_id ?? null)
          : segment.event.recipient;
      const event =
        inferredRecipient === segment.event.recipient
          ? segment.event
          : { ...segment.event, recipient: inferredRecipient };
      const participant = participantPresentation(
        scope.participants,
        event.sender,
        event.team,
      );
      const recipientParticipant = participantPresentation(
        scope.participants,
        event.recipient,
        event.team,
      );
      const stamp = collaborationStamp(segment.row);
      return (
        <TeamEvent
          key={segment.key}
          event={event}
          attachments={messageAttachments(segment.row)}
          onOpenAttachment={actions.onOpenAttachment}
          at={stamp.at}
          timeBasis={stamp.basis}
          domId={actions.domIdOf(rowId)}
          timelineId={rowId}
          participant={participant}
          recipientParticipant={recipientParticipant}
          hit={hit}
          forceOpen={d.focusId === rowId}
          reportWork={reportWorkFor(d, segment.row)}
          onReceipt={actions.onReceipt}
        />
      );
    }
  }
}

function drawTools(d: BlockDrawing, items: readonly Extract<ActivityItem, { kind: "tool" }>[], embedded: boolean): ReactNode {
  const lines = items.map(item => item.line);
  const rows = lines.flatMap(line => line.rows);
  return drawSegment(d, { kind: "ledger", key: items[0]!.key, at: rows[0]!.at, rows, lines,
    members: lines.map(line => ({ kind: "line", key: line.key, line })), summary: runSummary(lines) }, embedded);
}

function drawItem(d: BlockDrawing, item: ActivityItem): ReactNode {
  if (item.kind === "tool") return drawTools(d, [item], false);
  if (item.kind !== "prompt") return drawSegment(d, item, true);
  const row = item.prompt.row;
  if (row.body.type === "collaboration") return drawSegment(d, { kind: "collaboration", key: item.key,
    row, at: row.at, event: row.body.event }, true);
  return <Prompt key={item.key} prompts={[item.prompt]} domIdOf={d.actions.domIdOf}
    landedTimelineId={d.hit} focusTimelineId={d.focusId}
    onReceipt={d.actions.onReceipt} onOpenAttachment={d.actions.onOpenAttachment} />;
}

function drawItems(d: BlockDrawing, items: readonly ActivityItem[]): ReactNode[] {
  const nodes: ReactNode[] = [];
  let tools: Extract<ActivityItem, { kind: "tool" }>[] = [];
  const flush = () => { if (tools.length > 0) nodes.push(drawTools(d, tools, true)); tools = []; };
  for (const item of items) {
    if (item.kind === "tool") tools.push(item);
    else { flush(); nodes.push(drawItem(d, item)); }
  }
  flush();
  return nodes;
}

interface ReadingBlockProps {
  readonly block: ReadingBlock;
  /** The highlighted row, when this block holds it. */
  readonly hit: string | null;
  /** The row a search lands on, when this block holds it. */
  readonly focusId: string | null;
  /** The forces standing on a run, named (see `ActivityGroup`); null when none
   * stands or the block is not a run. */
  readonly force: string | null;
  /** The live watermark, when this block holds a row past it in a session
   * still active; a row past it draws as running. */
  readonly aliveAfter: number | null;
  readonly headOpen: boolean;
  readonly runtimeKind: string;
  readonly earlier: EarlierState["kind"];
  readonly teamLoading: boolean;
  readonly teamError: string | null;
  readonly scope: ReadingScope | null;
  readonly actions: ReadingActions;
}

const ReadingBlockView = memo(function ReadingBlockView({
  block, hit, focusId, force, aliveAfter, headOpen, runtimeKind, earlier, teamLoading, teamError, scope, actions,
}: ReadingBlockProps) {
  const d: BlockDrawing = { hit, focusId, aliveAfter, scope: scope ?? EMPTY_SCOPE, actions };
  switch (block.kind) {
    case "gap": return <GapMarker count={block.count} onPress={() => actions.onReceipt(
      `${block.count} ${block.count === 1 ? "message is" : "messages are"} in the session but not in this page`)} />;
    case "watermark": return <Watermark text="received since opening" />;
    case "prompt": return <div className="tr-turn tr-reading-prompt">
      <Prompt prompts={block.prompts} domIdOf={actions.domIdOf} landedTimelineId={hit}
        onReceipt={actions.onReceipt} onOpenAttachment={actions.onOpenAttachment} />
    </div>;
    case "reply": return <div className={block.head === null ? "tr-reading-reply" : "tr-resp tr-reading-reply"}>
      {block.head !== null && <ResponseHead head={block.head} runtimeKind={runtimeKind} open={headOpen} />}
      {drawSegment(d, block.segment)}
    </div>;
    case "request": return drawItem(d, block.item);
    case "activity":
      return <ActivityGroup items={block.items} rows={block.rows} partial={block.partial} force={force}
        earlier={earlier} onLoadEarlier={actions.onLoadEarlier}
        teamLoading={teamLoading} teamError={teamError} onRetryTeam={actions.onRetryTeam}
        onOpenAttachment={actions.onOpenAttachment} onReceipt={actions.onReceipt}
        highlightedId={hit} alive={row => aliveIn(d, row)}>
        {() => drawItems(d, block.items)}
      </ActivityGroup>;
  }
});

/** The block's element, with every prop scoped to what that block holds. */
function readingBlock(block: ReadingBlock, view: ReadingView, scope: ReadingScope | null,
  actions: ReadingActions): ReactNode {
  const rows = readingBlockRows(block);
  const holds = (id: string | null) => id !== null && rows.some((row) => row.timeline_id === id);
  const blockScope = scope !== null && rows.some((row) => drawsFromScope(row, scope)) ? scope : null;
  const focusId = holds(view.focusTimelineId) ? view.focusTimelineId : null;
  const activity = block.kind === "activity";
  const forces = !activity ? [] : [
    ...(focusId === null ? [] : [`focus:${focusId}`]),
    ...(blockScope === null ? [] : block.items.flatMap((item) => item.kind === "tool" ? childForces(blockScope, item.line) : [])),
  ];
  const watermark = view.watermark;
  const aliveAfter = (activity || block.kind === "request") && view.recentActivity && watermark !== null
    && rows.some((row) => row.session_id === view.sessionId && row.ordinal > watermark) ? watermark : null;
  const head = block.kind === "reply" ? block.head : null;
  return <ReadingBlockView block={block} hit={holds(view.highlightedTimelineId) ? view.highlightedTimelineId : null}
    focusId={focusId} force={forces.length === 0 ? null : forces.join(" ")} aliveAfter={aliveAfter}
    headOpen={head !== null && view.recentActivity && head.endedAt === null}
    runtimeKind={head !== null ? view.runtimeKind : ""}
    earlier={activity && block.partial ? view.earlier : "none"}
    teamLoading={activity && view.teamLoading} teamError={activity ? view.teamError : null}
    scope={blockScope} actions={actions} />;
}

const ReadingSittingView = memo(function ReadingSittingView({ entry, showPills, view, scope, floating, actions }: {
  readonly entry: ReadingSitting;
  readonly showPills: boolean;
  readonly view: ReadingView;
  /** Given only when one of its blocks draws from it, or a worker is placed here. */
  readonly scope: ReadingScope | null;
  /** Workers with no anchoring line, placed before the block they precede. */
  readonly floating: ReadonlyMap<string, readonly SessionRow[]> | null;
  readonly actions: ReadingActions;
}) {
  const { sitting, blocks } = entry;
  return (
    <Sitting sitting={sitting}>
      {showPills && (
        <DayPill
          sitting={sitting}
          onPress={(event) => actions.onPillPress(event.currentTarget, sitting.dayKey)}
        />
      )}
      {blocks.map(block => <Fragment key={block.key}>
        {floating?.get(block.key)?.map((child) => drawChild(scope ?? EMPTY_SCOPE, actions, child, false))}
        {readingBlock(block, view, scope, actions)}
      </Fragment>)}
    </Sitting>
  );
});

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
  const reading = useMemo(() => retainReadingIdentity(
    previousReading.current?.sessionId === session.id ? previousReading.current.reading : [], activityPlan(model.plan, {
    gaps: cuts.gaps, watermarkId: cuts.watermarkId, partial: !feed.snapshotReady || feed.earlier.kind !== "none",
  })), [session.id, model.plan, cuts, feed.snapshotReady, feed.earlier.kind]);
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
  const sessionByTimelineId = useMemo(
    () => new Map(displayedRows.map((row) => [row.timeline_id, row.session_id])),
    [displayedRows],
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
  const ledgerLines = useMemo(
    () =>
      model.turns.flatMap((turn) =>
        turn.segments.flatMap((segment) => (segment.kind === "ledger" ? segment.lines : [])),
      ),
    [model],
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
  const floating = standaloneWorkerSessions(
    workerChildren,
    workerLinks,
    indexedWorkflowChildren,
  ).filter(child => feed.snapshotReady &&
    (!hasEarlier || child.delegation?.parent_tool_native_id == null) &&
    withinHistoryWindow(child.activity?.first_at ?? child.started_at, feed.rows, hasEarlier));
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
  // sitting entry for as long as the scope is the same object.
  const [drawsScope] = useState(() => new WeakMap<ReadingSitting, { readonly scope: ReadingScope; readonly draws: boolean }>());
  const sittingDrawsScope = (entry: ReadingSitting): boolean => {
    const known = drawsScope.get(entry);
    if (known !== undefined && known.scope === scope) return known.draws;
    const draws = entry.blocks.some((block) => readingBlockRows(block).some((row) => drawsFromScope(row, scope)));
    drawsScope.set(entry, { scope, draws });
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
