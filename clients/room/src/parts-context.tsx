// What the transcript's shared parts read: the host's asset addresses, the
// stored members a session's client reads, the host's copy door and home, the
// host's store, and the session whose words are being read.
//
// The room provides it from its own ports (`RoomProvider`), so History draws
// the parts as it always has. A lighter view with no room around it provides
// it alone. A part that reads only this never needs the room above it, and
// never imports the room's own context.
import { createContext, useCallback, useContext } from "react";
import type { AssetSource, HostPort, SessionClient } from "./ports";
import type { SessionLeases } from "./lib/session-leases";
import type { RoomStorage } from "./lib/room-storage";

/** The reads a part makes through a session: a stored member's bytes or text. */
export type PartsClient = Pick<SessionClient, "readAsset" | "readTextAsset">;

/** What a part asks of a desktop: its copy door and its home directory. */
export type PartsHost = Pick<HostPort, "copyText" | "homeDir">;

export interface PartsContext {
  readonly assets: AssetSource;
  /** One lease per session. Under the room, the room's own leases. */
  readonly sessions: SessionLeases<PartsClient>;
  /** Absent: a browser tab, which copies through the page's own clipboard. */
  readonly host: PartsHost | null;
  /** The host's store under the host's prefix. */
  readonly storage: RoomStorage;
}

export const PartsContext = createContext<PartsContext | null>(null);

export function useParts(): PartsContext {
  const parts = useContext(PartsContext);
  if (parts === null) {
    throw new Error("The transcript's parts read their ports from <PartsContext>, which <HistoryRoom> and <RoomProvider> provide.");
  }
  return parts;
}

/** The one way a part puts words on the system clipboard: the host's copy
 * door when it has one, else the page's own clipboard. It rejects when either
 * refuses, and the part that asked says so in its receipt. A part mounted
 * outside any provider (a harness) writes the page's clipboard. */
export function useCopyText(): (text: string) => Promise<void> {
  const host = useContext(PartsContext)?.host ?? null;
  return useCallback(
    (text: string) =>
      host?.copyText !== undefined ? host.copyText(text) : navigator.clipboard.writeText(text),
    [host],
  );
}

/** The session whose document is being read here. Reads that name no session
 * of their own — a stored text member, an attachment's bytes — ride its client. */
const ReadingSessionContext = createContext<string | null>(null);
export const ReadingSessionProvider = ReadingSessionContext.Provider;

export function useReadingSession(): string | null {
  return useContext(ReadingSessionContext);
}
