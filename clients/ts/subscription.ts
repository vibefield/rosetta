// A live subscription's socket: connect with the credential's subprotocols,
// greet by the protocol handshake, reconnect with backoff, and resume from the
// last acknowledged stamp. Each kind of subscription extends it with its own
// frames; this module imports nothing of theirs, so any of them can import it.

import { PROTOCOL_VERSION } from "./protocol-version.mjs";
import type { ApiError } from "./generated/ApiError";
import type { ServerFrame } from "./generated/ServerFrame";
import type { Stamp } from "./generated/Stamp";
import type { SubscriptionStatus } from "./client";

const RECONNECT_BASE_MS = 500;
const RECONNECT_MAX_MS = 10_000;

export interface SubscriptionTransport {
  url: () => string;
  /** The credential's subprotocol pair, read at every (re)connect. */
  protocols: () => string[] | undefined;
  socket: typeof WebSocket;
  interval: number;
  onClose: (sub: BaseSubscription) => void;
}

export abstract class BaseSubscription {
  protected stamp: Stamp | null = null;
  protected closed = false;
  private readonly transport: SubscriptionTransport;
  private socket: WebSocket | null = null;
  private attempts = 0;
  private status: SubscriptionStatus | null = null;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private deadline: ReturnType<typeof setTimeout> | null = null;
  private changeTimer: ReturnType<typeof setTimeout> | null = null;

  constructor(transport: SubscriptionTransport) {
    this.transport = transport;
  }
  protected start(): void {
    this.connect();
  }

  private connect(): void {
    if (this.closed) return;
    this.reconnectTimer = null;
    const resume = this.stamp === null ? "" : `epoch=${this.stamp.epoch}&seq=${this.stamp.seq}`;
    this.setStatus("connecting");
    // A reader that closed it on `connecting` (a restart's) is dialled no socket.
    if (this.closed) return;
    let socket: WebSocket;
    try {
      // The resume pair joins a URL that already asks something with `&`.
      const base = this.transport.url();
      const url = resume === "" ? base : `${base}${base.includes("?") ? "&" : "?"}${resume}`;
      const protocols = this.transport.protocols();
      socket =
        protocols === undefined
          ? new this.transport.socket(url)
          : new this.transport.socket(url, protocols);
    } catch {
      this.retry();
      return;
    }
    this.socket = socket;
    let greeted = false;
    // Opening TCP is not successful synchronization. Keep backoff until live.
    this.deadline = setTimeout(() => socket.close(), 15_000);
    socket.onopen = () => {
      if (this.socket === socket && !this.closed) this.setStatus("syncing");
    };
    socket.onmessage = (event: MessageEvent) => {
      if (this.socket !== socket || this.closed) return;
      try {
        const frame = JSON.parse(String(event.data)) as ServerFrame;
        if (frame.frame === "hello") {
          if (frame.protocol_version !== PROTOCOL_VERSION) {
            this.onError({
              code: "incompatible_protocol",
              message: `Daemon protocol ${frame.protocol_version} is incompatible with this app (expected ${PROTOCOL_VERSION}). Restart with the matching daemon.`,
            });
            this.close();
            return;
          }
          greeted = true;
          // Hello advertises a target. It never acknowledges data we received.
          return;
        }
        if (!greeted) throw new Error("The daemon sent data before its protocol handshake.");
        if (frame.frame === "error") this.onError(frame.error);
        else this.handleFrame(frame);
      } catch (error) {
        this.onError({
          code: "internal",
          message: error instanceof Error ? error.message : "Invalid daemon frame",
        });
        // A reader that closed in its onError hears no reset after `closed`.
        if (this.closed) return;
        this.stamp = null;
        this.invalidate();
        socket.close();
      }
    };
    socket.onclose = () => {
      if (this.socket !== socket) return;
      this.socket = null;
      this.clearDeadline();
      this.disconnected();
      if (!this.closed) this.retry();
    };
    socket.onerror = () => {
      /* close owns reconnect */
    };
  }

  private retry(): void {
    if (this.closed) return;
    this.setStatus("connecting");
    const delay = Math.min(RECONNECT_MAX_MS, RECONNECT_BASE_MS * 2 ** this.attempts++);
    this.reconnectTimer = setTimeout(() => this.connect(), delay);
  }

  private clearDeadline(): void {
    if (this.deadline !== null) clearTimeout(this.deadline);
    this.deadline = null;
  }

  protected live(): void {
    this.attempts = 0;
    this.clearDeadline();
    this.setStatus("live");
  }

  protected setStatus(status: SubscriptionStatus): void {
    if (this.status === status) return;
    this.status = status;
    if (status === "resyncing" && this.socket !== null) {
      this.clearDeadline();
      const socket = this.socket;
      this.deadline = setTimeout(() => socket.close(), 15_000);
    }
    this.onStatus(status);
  }

  protected changed(immediate = false): void {
    if (this.closed) return;
    if (immediate || this.transport.interval === 0) {
      this.cancelChange();
      this.flushChanges();
    } else if (this.changeTimer === null) {
      this.changeTimer = setTimeout(() => {
        this.changeTimer = null;
        if (!this.closed) this.flushChanges();
      }, this.transport.interval);
    }
  }

  protected cancelChange(): void {
    if (this.changeTimer !== null) clearTimeout(this.changeTimer);
    this.changeTimer = null;
  }

  /** Close this connection and connect again after the usual backoff. The
   * stamp decides what the next connection asks: a resume, or (null) a fresh
   * snapshot. For work a subclass finishes after its frame was handled. */
  protected reconnect(): void {
    this.socket?.close();
  }

  /** Drop a generation and request an authoritative snapshot. */
  restart(): void {
    if (this.closed) return;
    this.stamp = null;
    this.invalidate();
    const socket = this.socket;
    this.socket = null;
    this.clearDeadline();
    if (this.reconnectTimer !== null) clearTimeout(this.reconnectTimer);
    this.reconnectTimer = null;
    socket?.close();
    this.connect();
  }

  close(): void {
    if (this.closed) return;
    this.closed = true;
    this.clearDeadline();
    this.cancelChange();
    if (this.reconnectTimer !== null) clearTimeout(this.reconnectTimer);
    this.reconnectTimer = null;
    const socket = this.socket;
    this.socket = null;
    socket?.close();
    this.dispose();
    this.setStatus("closed");
    this.transport.onClose(this);
  }

  protected abstract invalidate(): void;
  protected abstract handleFrame(frame: ServerFrame): void;
  protected abstract flushChanges(): void;
  protected abstract onStatus(status: SubscriptionStatus): void;
  protected abstract onError(error: ApiError): void;
  protected dispose(): void {}
  /** The current socket closed and the backoff will connect again. Work a
   * subclass started for that socket ends here, so nothing it finishes later
   * is said on, or acts on, the next connection. */
  protected disconnected(): void {}
}
