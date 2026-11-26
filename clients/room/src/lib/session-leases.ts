// The room's half of the session port: one open per session, however many
// parts of the room read it, and one close when the last of them lets go. A
// host whose port mints a credential per open therefore mints one per session
// the reader is actually looking at, not one per component.
//
// The leases are generic over the client they hand out: the room leases its
// whole `SessionClient`; the transcript's shared parts lease only the reads
// they make (`PartsClient`), so a view with no room around it hands them a
// port of its own.
import type { SessionClient } from "../ports";

export interface SessionLease<C = SessionClient> {
  /** The client, once the port has answered; null while it opens. */
  readonly client: C | null;
  /** Settles with the client, or rejects with the port's refusal. */
  readonly ready: Promise<C>;
  /** Give the session back. Idempotent; the last holder's release closes it. */
  release(): void;
}

export interface SessionLeases<C = SessionClient> {
  acquire(sessionId: string): SessionLease<C>;
  /** One read through a session's client, held only for the read. */
  run<T>(sessionId: string, read: (client: C) => Promise<T>): Promise<T>;
}

interface OpenSession<C> {
  holders: number;
  client: C | null;
  readonly ready: Promise<C>;
}

function isPromiseLike<T>(value: T | PromiseLike<T>): value is PromiseLike<T> {
  return typeof (value as { then?: unknown } | null)?.then === "function";
}

export function createSessionLeases<C>(port: {
  open(sessionId: string): C | PromiseLike<C>;
  close(sessionId: string): void;
}): SessionLeases<C> {
  const open = new Map<string, OpenSession<C>>();

  function openSession(sessionId: string): OpenSession<C> {
    let answered: C | PromiseLike<C>;
    try {
      answered = port.open(sessionId);
    } catch (error) {
      answered = Promise.reject(error);
    }
    if (!isPromiseLike(answered)) {
      return { holders: 0, client: answered, ready: Promise.resolve(answered) };
    }
    const session: OpenSession<C> = { holders: 0, client: null, ready: Promise.resolve(answered) };
    session.ready.then(
      (client) => {
        session.client = client;
      },
      // A refusal is the reader's to see through `ready`; nothing to keep here.
      () => {},
    );
    return session;
  }

  function acquire(sessionId: string): SessionLease<C> {
    let session = open.get(sessionId);
    if (session === undefined) {
      session = openSession(sessionId);
      open.set(sessionId, session);
    }
    session.holders += 1;
    const held = session;
    let released = false;
    return {
      get client() {
        return held.client;
      },
      ready: held.ready,
      release() {
        if (released) return;
        released = true;
        held.holders -= 1;
        if (held.holders === 0 && open.get(sessionId) === held) {
          open.delete(sessionId);
          port.close(sessionId);
        }
      },
    };
  }

  async function run<T>(sessionId: string, read: (client: C) => Promise<T>): Promise<T> {
    const lease = acquire(sessionId);
    try {
      return await read(lease.client ?? (await lease.ready));
    } finally {
      lease.release();
    }
  }

  return { acquire, run };
}
