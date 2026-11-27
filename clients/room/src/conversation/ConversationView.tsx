// The conversation view: one conversation, read by turns over a chain of
// sessions, windowed, with the host's own drawings in its slots.
//
// It opens the chain's sessions through ONE lease set over the host's session
// port: the feed's turn reads and every part a turn draws (an attachment's
// bytes, a summary's text) share it, so a session is opened once. It provides
// the parts' context alone, with no room around it.
//
// The rows are `conversationRowsOf`'s, in its order; the agent's lead is
// `conversationLeads`'. The root says what the view is doing
// (`data-conv-state`): reading, ready, catching up, or unavailable. Never a
// blank: each state draws its slot, or rosetta's own words.
import { useEffect, useImperativeHandle, useMemo, useRef, useState } from "react";
import type { ReactElement, ReactNode } from "react";
import type { ConversationTurn, TurnMark } from "@vibefield/rosetta-protocol";
import { createRoomStorage } from "../lib/room-storage";
import { createSessionLeases } from "../lib/session-leases";
import { calendarDayKey, sittingDayLabel } from "../lib/transcript/sittings";
import { PartsContext } from "../parts-context";
import type { PartsHost } from "../parts-context";
import { useViewerDay } from "../components/transcript/viewer-day";
import { ConversationGalleryHost } from "./ConversationMedia";
import { ConversationTurnView, turnSlotsOf } from "./ConversationTurnView";
import type { ConversationFeedSession } from "./feed";
import { conversationLeads, conversationRowsOf, estimateRowHeight } from "./model";
import type { ConversationRowRef, ConversationRowSides } from "./model";
import type {
  ConversationHostItem,
  ConversationLatest,
  ConversationSessionClient,
  ConversationUnavailable,
  ConversationViewProps,
} from "./ports";
import { useConversationFeed } from "./use-conversation-feed";
import { useConversationWindow } from "./use-conversation-window";
import { CONVERSATION_WORDS } from "./words";

const RECEIPT_MS = 2400;

function defaultUnavailable(reason: ConversationUnavailable): ReactNode {
  const words = CONVERSATION_WORDS.unavailable[reason.kind];
  return reason.kind === "unsupported" ? <p>{words}</p> : <p>{words}. <span className="tr-conv__why">{reason.message}</span></p>;
}

/** The parts' view of the host's desktop doors, whole, as the parts read them. */
function partsHostOf(host: ConversationViewProps["host"]): PartsHost | null {
  if (host === undefined || host === null) return null;
  return host.copyText === undefined ? { homeDir: host.homeDir ?? null } : { homeDir: host.homeDir ?? null, copyText: host.copyText };
}

/** A turn's sides, from its body when held, else from its mark. */
function turnSides(mark: TurnMark | undefined, body: ConversationTurn | null): ConversationRowSides {
  if (body !== null) {
    const parts = body.parts.length > 0;
    if (body.prompt === null) return parts ? { first: "agent", last: "agent" } : { first: "none", last: "none" };
    return { first: "person", last: parts ? "agent" : "person" };
  }
  return { first: mark?.preview != null ? "person" : "agent", last: "agent" };
}

export function ConversationView<I extends ConversationHostItem = ConversationHostItem>(props: ConversationViewProps<I>): ReactElement {
  const { sessionPort, assets, host, chain, items, renderItem, renderBoundary, dayWords, head, foot, tail, empty,
    reading, catchingUp, unavailable, onLatest, onAway, label, ref } = props;

  // ONE lease set over the host's port: the turn reads and the parts.
  const leases = useMemo(() => createSessionLeases<ConversationSessionClient>(sessionPort), [sessionPort]);
  const partsHost = useMemo(() => partsHostOf(host), [host?.copyText, host?.homeDir]);
  const storage = useMemo(() => createRoomStorage("conversation.", null), []);
  const parts = useMemo(() => ({ assets, sessions: leases, host: partsHost, storage }), [assets, leases, partsHost, storage]);
  const { feed, state } = useConversationFeed(leases, chain);

  const [receipt, setReceipt] = useState<string | null>(null);
  useEffect(() => {
    if (receipt === null) return;
    const timer = setTimeout(() => setReceipt(null), RECEIPT_MS);
    return () => clearTimeout(timer);
  }, [receipt]);

  const slots = useMemo(() => turnSlotsOf(props, {
    readRows: (sessionId, turnKey, o, signal) => leases.run(sessionId, (client) => client.turnRows(sessionId, turnKey, o, signal)),
    ...(feed === null ? {} : { keep: feed.keep }),
    onReceipt: setReceipt,
    homeDir: partsHost?.homeDir ?? null,
  }), [props.renderPrompt, props.renderAfterTurn, props.agentLead, props.runWords, props.runRowWords, props.requestWords,
    props.outcomeWords, props.compactionWords, props.links, props.onOpenMedia, leases, feed, partsHost]);

  // The rows: outlines, the host's items, a tail when the host draws one or
  // the view is catching up.
  const viewerDay = useViewerDay();
  const hostItems = items ?? (NO_ITEMS as readonly I[]);
  const catching = state.phase === "catching-up";
  const hasTail = tail !== undefined || catching;
  const rows = useMemo(() => conversationRowsOf({ sessions: state.sessions, items: hostItems, dayOf: calendarDayKey, tail: hasTail }),
    [state.sessions, hostItems, hasTail]);
  // Each turn's mark and its place in its session's outline, by session and key.
  const placed = useMemo(() => {
    const marks = new Map<string, { mark: TurnMark; index: number }>();
    for (const session of state.sessions) {
      for (const [index, mark] of session.turns.entries()) marks.set(`${session.sessionId}\u0000${mark.key}`, { mark, index });
    }
    return marks;
  }, [state.sessions]);
  const markOf = (sessionId: string | undefined, turnKey: string | undefined) => placed.get(`${sessionId}\u0000${turnKey}`)?.mark;
  const itemOf = useMemo(() => new Map(hostItems.map((item) => [item.key, item])), [hostItems]);
  const sessionOf = useMemo(() => new Map<string, ConversationFeedSession>(state.sessions.map((session) => [session.sessionId, session])), [state.sessions]);
  const bodyOf = (row: ConversationRowRef): ConversationTurn | null =>
    row.kind === "turn" && feed !== null ? feed.body(row.sessionId!, row.turnKey!) : null;
  const sideOf = (row: ConversationRowRef): ConversationRowSides => {
    switch (row.kind) {
      case "turn":
        return turnSides(markOf(row.sessionId, row.turnKey), bodyOf(row));
      case "item": {
        const side = itemOf.get(row.itemKey!)?.side ?? "none";
        return { first: side, last: side };
      }
      case "tail":
        return { first: "agent", last: "agent" };
      default:
        return { first: "none", last: "none" };
    }
  };

  const root = useRef<HTMLDivElement>(null);
  const scroller = useRef<HTMLDivElement>(null);
  const turnRows = rows.some((row) => row.kind === "turn");
  const windowed = useConversationWindow({
    rows,
    estimate: (row) => estimateRowHeight(row, row.kind === "turn" ? (markOf(row.sessionId, row.turnKey)?.preview?.length ?? 0) : 0),
    measured: (row) => row.kind !== "turn" || bodyOf(row) !== null,
    scroller,
    root,
    ready: state.phase !== "reading" && rows.length > 0,
    onRange: (first, last) => {
      if (feed === null) return;
      const turnAt = (from: number, step: number) => {
        for (let i = from; i >= 0 && i < rows.length && (step > 0 ? i <= last : i >= first); i += step) {
          const row = rows[i]!;
          if (row.kind === "turn") return { sessionId: row.sessionId!, turnKey: row.turnKey! };
        }
        return null;
      };
      feed.setViewport({ first: first < 0 ? null : turnAt(first, 1), last: last < 0 ? null : turnAt(last, -1) });
    },
    onAway,
  });

  // The chain's newest turn, told to the host when it changes.
  const latest: ConversationLatest | null = state.latest;
  useEffect(() => {
    onLatest?.(latest);
  }, [latest]);

  const rowsNow = useRef(rows);
  rowsNow.current = rows;
  useImperativeHandle(ref, () => ({
    scrollToLatest: () => windowed.scrollToLatest(),
    async jumpTo(target) {
      if (feed === null) return false;
      const at = await feed.locate(target);
      if (at === null) return false;
      const key = `t:${at.sessionId}:${at.turnKey}`;
      for (let frame = 0; frame < 120; frame += 1) {
        if (rowsNow.current.some((row) => row.key === key)) return windowed.scrollToKey(key);
        await new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));
      }
      return false;
    },
  }), [feed, windowed]);

  const drawRow = (row: ConversationRowRef, index: number): ReactNode => {
    switch (row.kind) {
      case "boundary": {
        const at = chain.indexOf(row.sessionId!);
        const before = at > 0 ? chain[at - 1]! : null;
        const session = sessionOf.get(row.sessionId!);
        const drawn = renderBoundary?.({ before, after: row.sessionId! }) ?? (before === null ? null : <div className="tr-conv__boundary" />);
        return session?.unavailable != null ? <>{drawn}<div className="tr-conv__state">{(unavailable ?? defaultUnavailable)(session.unavailable)}</div></> : drawn;
      }
      case "day": {
        const at = markOf(row.sessionId, row.turnKey)?.first_at ?? null;
        return at === null ? null : <div className="tr-conv__day">{dayWords?.(at) ?? sittingDayLabel(at, viewerDay.now)}</div>;
      }
      case "turn": {
        const body = bodyOf(row);
        const outlineIndex = placed.get(`${row.sessionId}\u0000${row.turnKey}`)?.index ?? -1;
        const lead = conversationLeads(index > 0 ? [rows[index - 1]!, row] : [row], sideOf).has(row.key);
        if (body === null) {
          return <div className="tr-conv__placeholder" aria-busy="true" style={{ height: windowed.virtualizer.options.estimateSize(index) }} />;
        }
        return <ConversationTurnView sessionId={row.sessionId!} turn={body} index={outlineIndex} lead={lead} slots={slots} />;
      }
      case "item": {
        const item = itemOf.get(row.itemKey!);
        if (item === undefined || renderItem === undefined) return null;
        const lead = conversationLeads(index > 0 ? [rows[index - 1]!, row] : [row], sideOf).has(row.key);
        return renderItem(item, { lead, latest });
      }
      case "tail":
        if (catching) return <div className="tr-conv__state" role="status">{catchingUp ?? CONVERSATION_WORDS.catchingUp}</div>;
        return typeof tail === "function" ? tail(latest) : tail;
    }
  };

  const phase = state.phase;
  const showEmpty = phase === "ready" && !turnRows && state.atTop;
  const body = phase === "unavailable" && state.unavailable !== null ? (
    <div className="tr-conv__state">{(unavailable ?? defaultUnavailable)(state.unavailable)}</div>
  ) : phase === "reading" && !turnRows ? (
    <div className="tr-conv__state" role="status">{reading ?? CONVERSATION_WORDS.reading}</div>
  ) : null;

  return (
    <PartsContext.Provider value={parts}>
      <ConversationGalleryHost homeDir={partsHost?.homeDir ?? null} onReceipt={setReceipt}>
        <div ref={root} className="tr-conv" data-conv-state={phase} aria-label={label ?? CONVERSATION_WORDS.label}
          aria-busy={phase === "reading" || phase === "catching-up"}>
          {head}
          <div ref={scroller} className="tr-conv__scroll">
            {body ?? (
              <>
                {showEmpty && <div className="tr-conv__state">{empty ?? CONVERSATION_WORDS.empty}</div>}
                <div className="tr-conv__list" style={{ height: windowed.totalSize }}>
                  {windowed.items.map((item) => {
                    const row = rows[item.index];
                    if (row === undefined) return null;
                    return (
                      <div key={item.key} ref={windowed.measure} data-index={item.index} data-conv-row={row.kind} data-key={row.key}
                        className="tr-conv__row" style={{ transform: `translateY(${item.start}px)`, paddingLeft: windowed.box.left,
                          paddingRight: windowed.box.right }}>
                        <div className="tr-conv__cell">{drawRow(row, item.index)}</div>
                      </div>
                    );
                  })}
                </div>
              </>
            )}
          </div>
          {foot}
          <p className="tr-conv__receipt" role="status" aria-live="polite">{receipt}</p>
        </div>
      </ConversationGalleryHost>
    </PartsContext.Provider>
  );
}

const NO_ITEMS: readonly ConversationHostItem[] = Object.freeze([]);
