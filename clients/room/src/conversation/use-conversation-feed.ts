// The conversation view's feed, held by a component: made when the component
// mounts over a lease set and let go when it unmounts (or the lease set
// changes), told each new chain, and read as one external store, so every
// change the feed makes is one render of the view.
//
// The feed is made in an effect, never during render: a server render, or a
// render React throws away, opens no session.
import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import type { SessionLeases } from "../lib/session-leases";
import { createConversationFeed } from "./feed";
import type { ConversationFeed, ConversationFeedState, ConversationFeedTimers } from "./feed";
import type { ConversationSessionClient } from "./ports";

/** What the view draws before its feed is made: nothing held yet. */
export const READING_FEED_STATE: ConversationFeedState = Object.freeze({
  phase: "reading", unavailable: null, sessions: Object.freeze([]), latest: null, atTop: false, version: 0,
});

const noStore = () => () => {};
const readingState = () => READING_FEED_STATE;

export interface ConversationFeedHold {
  /** Null until the component mounted. */
  readonly feed: ConversationFeed | null;
  readonly state: ConversationFeedState;
}

/**
 * The feed over `sessions` for `chain`. A chain with the same ids (a new
 * array, the same sessions) changes nothing; a new lease set makes a new feed
 * and lets the old one go.
 */
export function useConversationFeed(
  sessions: SessionLeases<ConversationSessionClient>,
  chain: readonly string[],
  timers?: ConversationFeedTimers,
): ConversationFeedHold {
  const [feed, setFeed] = useState<ConversationFeed | null>(null);
  const chainNow = useRef(chain);
  chainNow.current = chain;
  const timersNow = useRef(timers);
  timersNow.current = timers;

  useEffect(() => {
    const made = createConversationFeed(
      timersNow.current === undefined ? { sessions } : { sessions, timers: timersNow.current },
    );
    made.setChain(chainNow.current);
    setFeed(made);
    return () => made.dispose();
  }, [sessions]);

  // The chain's ids, not its array: a host that passes a new array of the
  // same sessions on every render asks for nothing.
  const chainKey = chain.join("\u0000");
  useEffect(() => {
    feed?.setChain(chainNow.current);
  }, [feed, chainKey]);

  const state = useSyncExternalStore(feed?.subscribe ?? noStore, feed?.state ?? readingState, readingState);
  return { feed, state };
}
