// The reading blocks of History's document, each drawn on its own: a block,
// a sitting, and the drawing they alone use (a report's recorded work
// included). Moved out of `Document.tsx`, which keeps the document's own
// state and hands each sitting its scoped props.
import { Fragment, memo, useEffect, useMemo, useState } from "react";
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
  taskBoundedReportWork,
  workflowAttemptsFor,
} from "../../lib/transcript";
import type { TimelineFeed, useTeamTimelines } from "../../lib/hooks";
import { useRoom } from "../../room-context";
import { useViewerDay } from "./viewer-day";
import { Anchor } from "./Anchor";
import { DayPill, Sitting } from "./DayPill";
import { transcriptModel } from "./document-model";
import type { ActivityItem, ReadingBlock, ReadingSitting } from "./activity-plan";
import { readingBlockRows } from "./reading-identity";
import { ActivityGroup, ContextEvent } from "./Activity";
import { messageAttachments } from "../../lib/transcript/images";
import { Ledger } from "./Ledger";
import { GapMarker, Marker, Watermark } from "./Marker";
import { Compaction } from "./Compaction";
import { Prompt } from "./Prompt";
import { SegmentActs } from "./Prose";
import { AuthoredMessage } from "./AuthoredMessage";
import { ResponseHead } from "./ResponseHead";
import { Subthread } from "./Subthread";
import type { ThreadFocus, ThreadIndex } from "./thread-index";
import { sessionContains } from "./thread-index";
import { ThoughtLine } from "./Thinking";
import type { TeamReportWorkPresentation } from "./Team";
import { TeamEvent, TeamWorkthread } from "./Team";
import { TranscriptDocument } from "./Document";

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
  // A block drawn from the same view, scope and actions, with no worker placed
  // before it, is handed the element it was drawn as before: React passes over
  // it unread, so a sitting drawn again for one arriving row makes the
  // elements of the blocks that row changed and not of every block in it
  // (2026-11-29, the reader's arrival cost).
  const [drawn] = useState(() => new WeakMap<ReadingBlock, {
    readonly view: ReadingView;
    readonly scope: ReadingScope | null;
    readonly actions: ReadingActions;
    readonly element: ReactNode;
  }>());
  const drawBlock = (block: ReadingBlock): ReactNode => {
    const placed = floating?.get(block.key);
    if (placed !== undefined) {
      return <Fragment key={block.key}>
        {placed.map((child) => drawChild(scope ?? EMPTY_SCOPE, actions, child, false))}
        {readingBlock(block, view, scope, actions)}
      </Fragment>;
    }
    const held = drawn.get(block);
    if (held !== undefined && held.view === view && held.scope === scope && held.actions === actions) return held.element;
    const element = <Fragment key={block.key}>{readingBlock(block, view, scope, actions)}</Fragment>;
    drawn.set(block, { view, scope, actions, element });
    return element;
  };
  return (
    <Sitting sitting={sitting}>
      {showPills && (
        <DayPill
          sitting={sitting}
          onPress={(event) => actions.onPillPress(event.currentTarget, sitting.dayKey)}
        />
      )}
      {blocks.map(drawBlock)}
    </Sitting>
  );
});

export { drawChild, drawsFromScope, ReadingSittingView };
export type { LatestReading, ReadingActions, ReadingScope, ReadingView };
