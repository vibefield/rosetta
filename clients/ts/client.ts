// Hand-written client over the generated protocol types. This is the ONE
// place the subscribe state machine lives outside Rust: snapshot at a
// stamp, apply mutations keyed by timeline_id (including patches into
// earlier rows), obey Resync barriers, and reconnect with a resume stamp.
// Consumers render; they never re-implement protocol semantics.

import { utf8Base64UrlEncode } from "./base64url.js";
import { OrderedCache } from "./ordered-cache.js";
import { PROTOCOL_VERSION } from "./protocol-version.mjs";
import { BaseSubscription, type SubscriptionTransport } from "./subscription.js";
import { TurnsSubscription, TurnsUnsupportedError, type TurnsSubscriptionHandlers } from "./turns.js";
import { MAX_RANGE_BYTES, parseContentRange, type AssetRange } from "./ranges.js";
export { PROTOCOL_VERSION } from "./protocol-version.mjs";
import type { TimelineEntryResponse } from "./generated/TimelineEntryResponse";
import type { ResponseRuntime } from "./generated/ResponseRuntime";
import type { Ingestion } from "./generated/Ingestion";
import type { IngestionConflict } from "./generated/IngestionConflict";
import type { IngestionControlRequest } from "./generated/IngestionControlRequest";
import type { ApiError } from "./generated/ApiError";
import type { ImageVariant } from "./generated/ImageVariant";
import type { AssetRef } from "./generated/AssetRef";
import type { ArtifactExportRequest } from "./generated/ArtifactExportRequest";
import type { ArtifactExportResponse } from "./generated/ArtifactExportResponse";
import type { ArtifactListRequest } from "./generated/ArtifactListRequest";
import type { ArtifactPage } from "./generated/ArtifactPage";
import type { BoostResponse } from "./generated/BoostResponse";
import type { ContributionResponse } from "./generated/ContributionResponse";
import type { CommandResponse } from "./generated/CommandResponse";
import type { CollaborationTimeline } from "./generated/CollaborationTimeline";
import type { DiscoveriesResponse } from "./generated/DiscoveriesResponse";
import type { EnableResponse } from "./generated/EnableResponse";
import type { ErrorCode } from "./generated/ErrorCode";
import type { HeatmapResponse } from "./generated/HeatmapResponse";
import type { Mutation } from "./generated/Mutation";
import type { ProjectRow } from "./generated/ProjectRow";
import type { ProjectsResponse } from "./generated/ProjectsResponse";
import type { RuntimeRow } from "./generated/RuntimeRow";
import type { RuntimesResponse } from "./generated/RuntimesResponse";
import type { SearchRequest } from "./generated/SearchRequest";
import type { SearchResponse } from "./generated/SearchResponse";
import type { ServerFrame } from "./generated/ServerFrame";
import type { SessionContextResponse } from "./generated/SessionContextResponse";
import type { SessionResponse } from "./generated/SessionResponse";
import type { SessionRow } from "./generated/SessionRow";
import type { SessionSourcesResponse } from "./generated/SessionSourcesResponse";
import type { SessionsResponse } from "./generated/SessionsResponse";
import type { StatusResponse } from "./generated/StatusResponse";
import type { TimelinePage } from "./generated/TimelinePage";
import type { TimelineEntry } from "./generated/TimelineEntry";
import type { TimelineMeta } from "./generated/TimelineMeta";
import type { TimelineMetaPlanSource } from "./generated/TimelineMetaPlanSource";
import type { TurnOutline } from "./generated/TurnOutline";
import type { TurnPage } from "./generated/TurnPage";
import type { DeleteStoreResponse } from "./generated/DeleteStoreResponse";
import type { ReloadResponse } from "./generated/ReloadResponse";
import type { StoreSessionsResponse } from "./generated/StoreSessionsResponse";
import type { StoresResponse } from "./generated/StoresResponse";
import type { ToolInteraction } from "./generated/ToolInteraction";
import type { PriceBook } from "./generated/PriceBook";
import type { PricingResponse } from "./generated/PricingResponse";
import type { UsageResponse } from "./generated/UsageResponse";
import type { ActivityResponse } from "./generated/ActivityResponse";
import type { SpendResponse } from "./generated/SpendResponse";
import type { DayUsageResponse } from "./generated/DayUsageResponse";

export const DEFAULT_BASE_URL = "http://127.0.0.1:4640";

/** Sessions one {@link RosettaClient.sessionSources} call may ask about: the
 * daemon refuses a longer list. */
export const MAX_SESSION_SOURCES = 256;

/**
 * How a client proves itself to a daemon started with `--token-file`
 * (docs/AUTH.md). A bearer opens every route; a grant opens one session's
 * recorded history until its `exp`. The client only carries a grant, as an
 * opaque string: minting needs the key (`@vibefield/rosetta-protocol/grants`).
 */
export type RosettaCredential =
  | { readonly kind: "bearer"; readonly token: string }
  | { readonly kind: "grant"; readonly grant: string };

/** Why a daemon refused a request: the `x-rosetta-auth` header of its 401. */
export type AuthRefusal =
  | "missing"
  | "bad-token"
  | "malformed"
  | "bad-signature"
  | "expired"
  | "wrong-session"
  | "wrong-scope"
  | "wrong-route"
  | "grants-disabled";

export const AUTH_REFUSALS: readonly AuthRefusal[] = [
  "missing",
  "bad-token",
  "malformed",
  "bad-signature",
  "expired",
  "wrong-session",
  "wrong-scope",
  "wrong-route",
  "grants-disabled",
];

export const AUTH_REASON_HEADER = "x-rosetta-auth";

/** The subprotocol a daemon selects for a credentialed WebSocket upgrade. */
export const AUTH_WS_PROTOCOL = "rosetta";

/** The `Authorization` value that presents `credential`. */
export function authorizationHeader(credential: RosettaCredential): string {
  return credential.kind === "bearer"
    ? `Bearer ${credential.token}`
    : `Rosetta-Grant ${credential.grant}`;
}

/**
 * A browser's WebSocket cannot set `Authorization`, so the credential rides
 * the subprotocol list beside the marker the daemon selects. The daemon
 * never echoes the credential entry.
 */
export function webSocketProtocols(credential: RosettaCredential): string[] {
  return [
    AUTH_WS_PROTOCOL,
    credential.kind === "bearer"
      ? `rosetta.bearer.${utf8Base64UrlEncode(credential.token)}`
      : `rosetta.grant.${credential.grant}`,
  ];
}

export interface RosettaClientOptions {
  baseUrl?: string;
  /** Injectable for Node or test environments. */
  fetchFn?: typeof fetch;
  WebSocketImpl?: typeof WebSocket;
  requestTimeoutMs?: number;
  notificationIntervalMs?: number;
  /** Presented on every request and upgrade; see {@link RosettaCredential}. */
  credential?: RosettaCredential;
}

/** Pin these values for the lifetime of one user intent, including retries. */
export interface IngestionCommand extends IngestionControlRequest {
  readonly indexId: string;
  readonly idempotencyKey: string;
}

export class ApiRequestError extends Error {
  readonly status: number;
  readonly code: ErrorCode | null;
  readonly details: IngestionConflict | null;

  constructor(status: number, code: ErrorCode | null, message: string, details: IngestionConflict | null = null) {
    super(message);
    this.name = "ApiRequestError";
    this.status = status;
    this.code = code;
    this.details = details;
  }
}

/** The bound watermark no longer matches: refetch from the head. */
export class CursorExpiredError extends ApiRequestError {
  constructor(message: string) {
    super(410, "cursor_expired", message);
    this.name = "CursorExpiredError";
  }
}

/** A 401: the daemon wants a credential this client did not present, or
 * refused the one it did. `reason` is null only from a daemon that named
 * none. */
export class UnauthorizedError extends ApiRequestError {
  readonly reason: AuthRefusal | null;

  constructor(reason: AuthRefusal | null, message: string) {
    super(401, null, message);
    this.name = "UnauthorizedError";
    this.reason = reason;
  }
}

// `RequestInit["headers"]`, not `HeadersInit`: a Node consumer compiled without the DOM lib
// (VibeField's fieldd, `lib: ["ES2022"]` + `@types/node`) has `RequestInit` as a global but no
// `HeadersInit`; the indexed type is the same bag under both libs.
function withAuthorization(init: RequestInit["headers"], credential: RosettaCredential): Headers {
  const headers = new Headers(init);
  headers.set("authorization", authorizationHeader(credential));
  return headers;
}

export type SubscriptionStatus = "connecting" | "syncing" | "live" | "resyncing" | "closed";

/** Any handler may call `close()`: from then on `closed` is the last status
 * said, no further snapshot, change, reset or error is handed over, and no
 * socket is dialled. */
export interface SessionSubscriptionHandlers {
  /** Every replacement invalidates all loaded history, anchors, and in-flight reads. */
  onReset?: () => void;
  onSnapshot?: (page: TimelinePage) => void;
  /** The full ordered visible timeline after each coalesced change. */
  onChange?: (entries: TimelineEntry[]) => void;
  /** The complete light work index. Bodies remain behind lazy references. */
  onTimelineMetaChange?: (timelineMeta: TimelineMeta) => void;
  onStatus?: (status: SubscriptionStatus) => void;
  onError?: (error: ApiError) => void;
}

export interface MetaState {
  runtimes: RuntimeRow[];
  projects: ProjectRow[];
  sessions: SessionRow[];
}

export interface MetaSubscriptionHandlers {
  /** Snapshots establish a baseline; only mutations describe subsequent changes. */
  onChange?: (state: MetaState, source: "snapshot" | "mutation") => void;
  onStatus?: (status: SubscriptionStatus) => void;
  onError?: (error: ApiError) => void;
}

interface QueryParams {
  [key: string]: string | number | boolean | null | undefined;
}

function queryString(params: QueryParams): string {
  const search = new URLSearchParams();
  for (const [key, value] of Object.entries(params)) {
    if (value !== null && value !== undefined) {
      search.set(key, String(value));
    }
  }
  const text = search.toString();
  return text === "" ? "" : `?${text}`;
}

/** `RequestInit.signal` is exactly optional: an absent signal omits the key
 * rather than setting it to `undefined`. */
function withSignal(signal: AbortSignal | undefined): { signal?: AbortSignal } {
  return signal === undefined ? {} : { signal };
}

/** The members a player streams by address (`mediaAssetUrl`). */
const PLAYABLE_MEDIA_TYPES: ReadonlySet<string> = new Set(["video/mp4", "video/quicktime"]);

/** Keep additive timeline-meta fields safe across a daemon/client rolling
 * restart. The protocol handshake still owns incompatible changes; a missing
 * newly-added collection is the one backwards-compatible case we accept. */
function normalizeTimelineMeta(meta: TimelineMeta): TimelineMeta {
  return {
    tasks: meta.tasks ?? [],
    workflows: meta.workflows ?? [],
    plans: meta.plans ?? [],
    artifacts: meta.artifacts ?? [],
  };
}

/** `run` is a query-time join and therefore absent from row-level mutations.
 * Keep it only while both canonical actions still identify the same run. A
 * replacement snapshot starts from an empty map and remains authoritative. */
function retainHydratedWorkflowRun(
  current: ToolInteraction,
  incoming: ToolInteraction,
): ToolInteraction {
  const before = current.action;
  const after = incoming.action;
  return before.type === "workflow" &&
    after.type === "workflow" &&
    before.run !== null &&
    after.run === null &&
    before.run_id !== null &&
    after.run_id === before.run_id
    ? { ...incoming, action: { ...after, run: before.run } }
    : incoming;
}

export class RosettaClient {
  private origin: string;
  get baseUrl(): string {
    return this.origin;
  }
  private connection = new AbortController();
  private readonly connectionListeners = new Set<() => void>();
  private readonly subscriptions = new Set<BaseSubscription>();
  private readonly requestTimeoutMs: number;
  private readonly notificationIntervalMs: number;
  private readonly fetchFn: typeof fetch;
  private readonly WebSocketImpl: typeof WebSocket;
  private credential: RosettaCredential | null;

  constructor(options: RosettaClientOptions = {}) {
    this.origin = (options.baseUrl ?? DEFAULT_BASE_URL).replace(/\/$/, "");
    this.fetchFn = options.fetchFn ?? fetch.bind(globalThis);
    this.WebSocketImpl = options.WebSocketImpl ?? WebSocket;
    this.requestTimeoutMs = options.requestTimeoutMs ?? 30_000;
    this.notificationIntervalMs = options.notificationIntervalMs ?? 16;
    this.credential = options.credential ?? null;
  }

  /**
   * Replace the credential (a refreshed grant, a rotated bearer), or drop
   * it. Later requests and every later (re)connect present it. An open
   * socket is left alone: the daemon checks a credential at the upgrade, so
   * a grant that expires under a live subscription ends only with its
   * socket, and the reconnect then needs a fresh one.
   */
  setCredential(credential: RosettaCredential | null): void {
    this.credential = credential;
  }

  private async response(path: string, init?: RequestInit): Promise<Response> {
    const signal = AbortSignal.any([
      AbortSignal.timeout(this.requestTimeoutMs),
      this.connection.signal,
      ...(init?.signal ? [init.signal] : []),
    ]);
    const headers =
      this.credential === null ? init?.headers : withAuthorization(init?.headers, this.credential);
    const response = await this.fetchFn(`${this.baseUrl}${path}`, {
      ...init,
      ...(headers === undefined ? {} : { headers }),
      signal,
      redirect: "error",
    });
    signal.throwIfAborted();
    const version = response.headers.get("x-rosetta-protocol-version");
    if (version !== String(PROTOCOL_VERSION)) {
      throw new ApiRequestError(
        response.status,
        "incompatible_protocol",
        `Daemon protocol ${version ?? "unknown"} is incompatible with this app (expected ${PROTOCOL_VERSION}). Restart with the matching daemon.`,
      );
    }
    if (response.status === 401) {
      const reason = response.headers.get(AUTH_REASON_HEADER);
      throw new UnauthorizedError(
        AUTH_REFUSALS.find((refusal) => refusal === reason) ?? null,
        `The daemon refused ${path} (${reason ?? "unauthorized"}).`,
      );
    }
    if (!response.ok) {
      let code: ErrorCode | null = null;
      let details: IngestionConflict | null = null;
      let message = `${response.status} on ${path}`;
      try {
        const body = (await response.json()) as { error?: ApiError };
        if (body.error) {
          code = body.error.code;
          details = body.error.details ?? null;
          message = body.error.message;
        }
      } catch {
        // Non-JSON error body; keep the status-line message.
      }
      if (code === "cursor_expired") {
        throw new CursorExpiredError(message);
      }
      throw new ApiRequestError(response.status, code, message, details);
    }
    return response;
  }

  private async request<T>(path: string, init?: RequestInit): Promise<T> {
    return (await (await this.response(path, init)).json()) as T;
  }

  status(signal?: AbortSignal): Promise<StatusResponse> {
    return this.request("/api/status", withSignal(signal));
  }

  /** Finite cold runs; live-watcher controls are a separate capability. */
  readonly ingestions = {
    get: (id: string, signal?: AbortSignal): Promise<Ingestion> =>
      this.request(`/api/ingestions/${encodeURIComponent(id)}`, withSignal(signal)),
    pause: (id: string, command: IngestionCommand, signal?: AbortSignal): Promise<Ingestion> =>
      this.ingestionCommand(id, "pause", command, signal),
    resume: (id: string, command: IngestionCommand, signal?: AbortSignal): Promise<Ingestion> =>
      this.ingestionCommand(id, "resume", command, signal),
  };

  private ingestionCommand(id: string, action: "pause" | "resume", command: IngestionCommand, signal?: AbortSignal): Promise<Ingestion> {
    return this.request(`/api/ingestions/${encodeURIComponent(id)}/${action}`, {
      method: "POST", ...withSignal(signal),
      headers: { "content-type": "application/json", "x-rosetta-index-id": command.indexId,
        "idempotency-key": command.idempotencyKey },
      body: JSON.stringify({ expected_revision: command.expected_revision }),
    });
  }

  /** The roll call's census — what discovery found, content-free. */
  discoveries(signal?: AbortSignal): Promise<DiscoveriesResponse> {
    return this.request("/api/discoveries", withSignal(signal));
  }

  /** Consent: enroll the chosen agent kinds. Grantable exactly once, while
   * the daemon is awaiting consent. */
  enableRuntimes(kinds: string[], signal?: AbortSignal): Promise<EnableResponse> {
    return this.request("/api/runtimes/enable", {
      method: "POST",
      ...withSignal(signal),
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ kinds }),
    });
  }

  /** Attention-directed ingestion: the reader opened a still-queued
   * session — ask the daemon to read it next. Advisory; safe to fire on
   * every selection of a pending session. */
  boost(sessionId: string, signal?: AbortSignal): Promise<BoostResponse> {
    return this.request("/api/ingest/boost", {
      method: "POST",
      ...withSignal(signal),
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ session_id: sessionId }),
    });
  }

  runtimes(signal?: AbortSignal): Promise<RuntimesResponse> {
    return this.request("/api/runtimes", withSignal(signal));
  }

  projects(signal?: AbortSignal): Promise<ProjectsResponse> {
    return this.request("/api/projects", withSignal(signal));
  }

  sessions(
    options: { project?: string; limit?: number; native_session_id?: string } = {},
    signal?: AbortSignal,
  ): Promise<SessionsResponse> {
    return this.request(`/api/sessions${queryString(options)}`, withSignal(signal));
  }

  /** Resolve canonical rows for provider-native session ids; children come
   * back too, and `root_session_id` names the navigable thread. */
  sessionsByNativeId(nativeSessionIds: readonly string[], signal?: AbortSignal): Promise<SessionsResponse> {
    return this.sessions({ native_session_id: nativeSessionIds.join(","), limit: 1000 }, signal);
  }

  /** Whether each session's agent still holds its own transcript on this
   * machine: `present` is `true`, `false`, or `null` when the daemon cannot
   * say (never read `null` as absent). Sessions the daemon does not hold are
   * left out. At most {@link MAX_SESSION_SOURCES} ids a call; `fresh` has
   * the daemon look at the agents' roots again first. Bearer only. */
  sessionSources(
    sessionIds: readonly string[],
    options: { fresh?: boolean } = {},
    signal?: AbortSignal,
  ): Promise<SessionSourcesResponse> {
    if (sessionIds.length > MAX_SESSION_SOURCES) {
      throw new RangeError(`a call asks about at most ${MAX_SESSION_SOURCES} sessions, not ${sessionIds.length}`);
    }
    if (sessionIds.length === 0) return Promise.resolve({ sources: [] });
    return this.request(
      `/api/session-sources${queryString({
        session_id: sessionIds.join(","),
        fresh: options.fresh === true ? 1 : undefined,
      })}`,
      withSignal(signal),
    );
  }

  session(id: string, signal?: AbortSignal): Promise<SessionResponse> {
    return this.request(`/api/sessions/${encodeURIComponent(id)}`, withSignal(signal));
  }

  /** What the session's context window held at its model's last request, part
   * by part, in names, paths and numbers. The daemon reads it from the agent's
   * own record when it is asked. `unavailable` says why in one word, and
   * `retryable` whether a later call may be answered. */
  sessionContext(sessionId: string, signal?: AbortSignal): Promise<SessionContextResponse> {
    return this.request(`/api/sessions/${encodeURIComponent(sessionId)}/context`, withSignal(signal));
  }

  /**
   * One backward page. Pass the previous page's `cursor` to continue; a
   * rewrite underneath throws {@link CursorExpiredError} — refetch from the
   * head (no cursor).
   */
  timeline(
    sessionId: string,
    options: { limit?: number; cursor?: string } = {},
    signal?: AbortSignal,
  ): Promise<TimelinePage> {
    return this.request(
      `/api/sessions/${encodeURIComponent(sessionId)}/timeline${queryString(options)}`,
      withSignal(signal),
    );
  }

  /**
   * The newest `limit` turns (20 unless asked) whose prompt ordinal is below
   * `before` and at or above `since`, oldest first. The next older page passes
   * `before = turns[0].first_ordinal` with the first page's `watermark`; a
   * session read again since throws {@link CursorExpiredError}. A daemon
   * without turn reads throws {@link TurnsUnsupportedError}.
   */
  turns(
    sessionId: string,
    options: { limit?: number; before?: number; since?: number; watermark?: string } = {},
    signal?: AbortSignal,
  ): Promise<TurnPage> {
    return this.turnRead(
      `/api/sessions/${encodeURIComponent(sessionId)}/turns${queryString({
        limit: options.limit,
        before: options.before,
        since: options.since,
        watermark: options.watermark,
      })}`,
      signal,
    );
  }

  /** Every turn of the session as a mark: range, bounds, prompt preview, state. */
  turnOutline(sessionId: string, signal?: AbortSignal): Promise<TurnOutline> {
    return this.turnRead(`/api/sessions/${encodeURIComponent(sessionId)}/turns/outline`, signal);
  }

  /** One turn's rows, oldest first, the newest `limit` first; `first` and
   * `last` narrow the read to one run's ordinals (clamped to the turn's). */
  turnRows(
    sessionId: string,
    key: string,
    options: { first?: number; last?: number; limit?: number; cursor?: string } = {},
    signal?: AbortSignal,
  ): Promise<TimelinePage> {
    return this.turnRead(
      `/api/sessions/${encodeURIComponent(sessionId)}/turns/${encodeURIComponent(key)}/rows${queryString({
        first: options.first,
        last: options.last,
        limit: options.limit,
        cursor: options.cursor,
      })}`,
      signal,
    );
  }

  /** A turn route answered as a route the daemon does not know (a 401
   * `wrong-route` to a grant, a 404 with no error code) is a daemon that
   * predates turn reads. A 404 `not_found` is a missing session or turn. */
  private async turnRead<T>(path: string, signal: AbortSignal | undefined): Promise<T> {
    try {
      return await this.request<T>(path, withSignal(signal));
    } catch (error) {
      if (
        (error instanceof UnauthorizedError && error.reason === "wrong-route") ||
        (error instanceof ApiRequestError && error.status === 404 && error.code === null)
      ) {
        throw new TurnsUnsupportedError(
          `The daemon does not know ${path.split("?")[0]}: it predates reading sessions by turns.`,
          { cause: error },
        );
      }
      throw error;
    }
  }

  /** Complete delivered collaboration history for one team member. The
   * response deliberately excludes private prose and tool rows. */
  collaborationTimeline(sessionId: string, signal?: AbortSignal): Promise<CollaborationTimeline> {
    return this.request(
      `/api/sessions/${encodeURIComponent(sessionId)}/collaboration`,
      withSignal(signal),
    );
  }

  /** An exact row and the generation it belongs to. */
  timelineEntryResponse(
    sessionId: string,
    timelineId: string,
    signal?: AbortSignal,
  ): Promise<TimelineEntryResponse> {
    return this.request(
      `/api/sessions/${encodeURIComponent(sessionId)}/timeline/${encodeURIComponent(timelineId)}`,
      withSignal(signal),
    );
  }

  async timelineEntry(
    sessionId: string,
    timelineId: string,
    signal?: AbortSignal,
  ): Promise<TimelineEntry> {
    return (await this.timelineEntryResponse(sessionId, timelineId, signal)).entry;
  }

  reportWork(
    sessionId: string,
    timelineId: string,
    signal?: AbortSignal,
  ): Promise<TimelineEntry[]> {
    return this.request(
      `/api/sessions/${encodeURIComponent(sessionId)}/timeline/${encodeURIComponent(timelineId)}/work`,
      withSignal(signal),
    );
  }

  /** Recover one deliberately omitted command body from its raw-ledger
   * record. Nothing is fetched until the reader opens the disclosure. */
  command(sessionId: string, timelineId: string, signal?: AbortSignal): Promise<CommandResponse> {
    return this.request(
      `/api/sessions/${encodeURIComponent(sessionId)}/timeline/${encodeURIComponent(timelineId)}/command`,
      withSignal(signal),
    );
  }

  /** Read the live file named by one canonical file-bearing target. The caller
   * supplies identities and an index, never a path; the daemon resolves the
   * exact path already stored on that timeline row. */
  /** Direct image URLs let the browser share compressed and decoded resources.
   * Recipes are finite, versioned and enforced by the daemon. Every address is
   * a WebP the daemon encoded: a legacy bundle names its own members, and a
   * recorded original (any image member without a WebP bundle) is drawn only
   * through `?image=<variant>&v=1`, `full` included. Its plain URL returns the
   * recorded bytes for opening or saving, never for display. */
  imageAssetUrl(asset: AssetRef, variant: ImageVariant): string {
    const base = new URL(`${this.baseUrl}/`);
    const variants = asset.image_variants;
    const bundled = asset.media_type === "image/webp" && variants != null && Object.keys(variants).length > 0;
    const member = !bundled ? undefined : variant === "full" ? asset : variants?.[variant];
    const rendition = member?.media_type === "image/webp" ? member : undefined;
    const url = new URL((rendition ?? asset).url, base);
    if (url.origin !== base.origin || !["http:", "https:"].includes(url.protocol)) {
      throw new Error("the stored image has an unsupported address");
    }
    // A recorded original, or a bundle missing this rendition: the versioned
    // daemon route encodes it from the member without changing its URL.
    if (!rendition) {
      url.searchParams.set("image", variant);
      url.searchParams.set("v", "1");
    }
    return url.toString();
  }

  imageFileTargetUrl(sessionId: string, timelineId: string, targetIndex: number, variant: ImageVariant): string {
    if (!Number.isSafeInteger(targetIndex) || targetIndex < 0) throw new Error("invalid image target");
    return `${this.baseUrl}/api/sessions/${encodeURIComponent(sessionId)}/timeline/${encodeURIComponent(timelineId)}/read/${targetIndex}?image=${variant}&v=1`;
  }

  async readFileTarget(
    sessionId: string,
    timelineId: string,
    targetIndex: number,
    signal?: AbortSignal,
  ): Promise<Uint8Array> {
    const response = await this.response(
      `/api/sessions/${encodeURIComponent(sessionId)}/timeline/${encodeURIComponent(timelineId)}/read/${targetIndex}`,
      withSignal(signal),
    );
    return new Uint8Array(await response.arrayBuffer());
  }

  /** Resolve a canonical oversized-text member only when its disclosure is
   * opened. Asset references are daemon-owned and may not redirect this
   * authenticated/local client to another origin. */
  async readTextAsset(asset: AssetRef, signal?: AbortSignal): Promise<string> {
    const base = new URL(`${this.baseUrl}/`);
    const url = new URL(asset.url, base);
    if ((url.protocol !== "http:" && url.protocol !== "https:") || url.origin !== base.origin) {
      throw new Error("the stored text has an unsupported address");
    }
    return (await this.response(`${url.pathname}${url.search}`, withSignal(signal))).text();
  }

  async readAsset(asset: AssetRef, signal?: AbortSignal): Promise<Uint8Array> {
    const base = new URL(`${this.baseUrl}/`);
    const url = new URL(asset.url, base);
    if (url.origin !== base.origin || !["http:", "https:"].includes(url.protocol)) {
      throw new Error("the stored asset has an unsupported address");
    }
    return new Uint8Array(
      await (await this.response(`${url.pathname}${url.search}`, withSignal(signal))).arrayBuffer(),
    );
  }

  /** The address a player streams a stored video from: absolute, on this
   * daemon's origin, for a `video/mp4` or `video/quicktime` member alone, else
   * null. It never carries a credential: a host whose daemon needs one adds
   * the `Authorization` header to the player's requests. */
  mediaAssetUrl(asset: AssetRef): string | null {
    if (!PLAYABLE_MEDIA_TYPES.has(asset.media_type)) return null;
    const base = new URL(`${this.baseUrl}/`);
    let url: URL;
    try {
      url = new URL(asset.url, base);
    } catch {
      return null;
    }
    return url.origin === base.origin && ["http:", "https:"].includes(url.protocol) ? url.toString() : null;
  }

  /**
   * One byte range of a stored member, `end` inclusive, at most
   * {@link MAX_RANGE_BYTES}. It requires a 206 whose `Content-Range` covers
   * the ask (an ask past the end is covered by the bytes up to the end). A
   * daemon that answers the whole member does not serve byte ranges: the
   * body is cancelled unread and the read throws, as it does for any answer
   * that does not cover the ask. A range that holds no byte is the daemon's
   * 416.
   */
  async readAssetRange(
    asset: AssetRef,
    range: { start: number; end: number },
    signal?: AbortSignal,
  ): Promise<AssetRange> {
    const { start, end } = range;
    if (!Number.isSafeInteger(start) || !Number.isSafeInteger(end) || start < 0 || end < start) {
      throw new RangeError(`bytes=${start}-${end} is not a byte range`);
    }
    if (end - start + 1 > MAX_RANGE_BYTES) {
      throw new RangeError(`a ranged read asks at most ${MAX_RANGE_BYTES} bytes, not ${end - start + 1}`);
    }
    const base = new URL(`${this.baseUrl}/`);
    const url = new URL(asset.url, base);
    if (url.origin !== base.origin || !["http:", "https:"].includes(url.protocol)) {
      throw new Error("the stored asset has an unsupported address");
    }
    const path = `${url.pathname}${url.search}`;
    const response = await this.response(path, {
      headers: { range: `bytes=${start}-${end}` },
      ...withSignal(signal),
    });
    if (response.status !== 206) {
      await response.body?.cancel();
      throw new ApiRequestError(response.status, null, `${path} answered the whole member: the daemon does not serve byte ranges`);
    }
    const header = response.headers.get("content-range");
    const sent = header === null ? null : parseContentRange(header);
    if (sent === null || "unsatisfied" in sent || sent.start !== start || sent.end !== Math.min(end, sent.total - 1)) {
      await response.body?.cancel();
      throw new ApiRequestError(206, null, `${path} answered bytes=${start}-${end} with ${header ?? "no Content-Range"}`);
    }
    const bytes = new Uint8Array(await response.arrayBuffer());
    if (bytes.length !== sent.end - sent.start + 1) {
      throw new ApiRequestError(206, null, `${path} sent ${bytes.length} bytes for ${header}`);
    }
    return {
      bytes,
      start: sent.start,
      end: sent.end,
      total: sent.total,
      mediaType: response.headers.get("content-type") ?? asset.media_type,
      etag: response.headers.get("etag"),
    };
  }

  /** Read one exact plan document selected from timeline_meta. */
  async readPlan(
    sessionId: string,
    source: TimelineMetaPlanSource,
    signal?: AbortSignal,
  ): Promise<Uint8Array> {
    const path =
      source.type === "revision"
        ? `/api/sessions/${encodeURIComponent(sessionId)}/plans/revisions/${source.revision}`
        : `/api/sessions/${encodeURIComponent(sessionId)}/timeline/${encodeURIComponent(source.timeline_id)}/plan`;
    const response = await this.response(path, withSignal(signal));
    return new Uint8Array(await response.arrayBuffer());
  }

  artifacts(request: ArtifactListRequest, signal?: AbortSignal): Promise<ArtifactPage> {
    return this.request(`/api/artifacts${queryString({ ...request })}`, withSignal(signal));
  }

  /** Exact captured bytes, authorized through the publication's session. */
  async readArtifact(sessionId: string, publicationId: string, signal?: AbortSignal): Promise<Uint8Array> {
    const response = await this.response(
      `/api/sessions/${encodeURIComponent(sessionId)}/artifacts/${encodeURIComponent(publicationId)}/content`,
      withSignal(signal),
    );
    return new Uint8Array(await response.arrayBuffer());
  }

  /**
   * Place one captured page by its digest as `index.html` in the directory
   * `request.into`, below the daemon's `--export-root` (RO-32): a hard link
   * from rosetta's asset store when both share a volume, else a verified
   * copy. `shell: "room"` writes the room's shell around the page instead.
   * Bearer only. The same page already there answers the same; a different
   * file there is `export_conflict`. Every answer carries the room's
   * `environment` (hosts per CSP directive, theme variables).
   */
  exportArtifact(
    sessionId: string,
    publicationId: string,
    request: ArtifactExportRequest,
    signal?: AbortSignal,
  ): Promise<ArtifactExportResponse> {
    return this.request(
      `/api/sessions/${encodeURIComponent(sessionId)}/artifacts/${encodeURIComponent(publicationId)}/export`,
      {
        method: "POST",
        ...withSignal(signal),
        headers: { "content-type": "application/json" },
        body: JSON.stringify(request),
      },
    );
  }

  // @atlas step search-query.client
  search(request: SearchRequest, signal?: AbortSignal): Promise<SearchResponse> {
    return this.request(
      `/api/search${queryString({
        q: request.q,
        limit: request.limit,
        session: request.session,
        sessions: request.sessions,
        prefix: request.prefix,
        runtime: request.runtime,
        agent: request.agent,
        project: request.project,
        kind: request.kind,
        is_error: request.is_error,
        after_ts: request.after_ts,
        before_ts: request.before_ts,
      })}`,
      withSignal(signal),
    );
  }

  heatmap(
    projectId: string,
    options: { sinceMs?: number; offsetMinutes?: number } = {},
    signal?: AbortSignal,
  ): Promise<HeatmapResponse> {
    return this.request(
      `/api/projects/${encodeURIComponent(projectId)}/heatmap${queryString({
        since_ms: options.sinceMs,
        offset_minutes: options.offsetMinutes,
      })}`,
      withSignal(signal),
    );
  }

  contribution(projectId: string, signal?: AbortSignal): Promise<ContributionResponse> {
    return this.request(
      `/api/projects/${encodeURIComponent(projectId)}/contribution`,
      withSignal(signal),
    );
  }

  /** The heatmap figure's decomposition over the same window: per-model days
   * (they sum back to the heatmap exactly) plus an hour-of-day profile. */
  usage(
    projectId: string,
    options: { sinceMs?: number; offsetMinutes?: number } = {},
    signal?: AbortSignal,
  ): Promise<UsageResponse> {
    return this.request(
      `/api/projects/${encodeURIComponent(projectId)}/usage${queryString({
        since_ms: options.sinceMs,
        offset_minutes: options.offsetMinutes,
      })}`,
      withSignal(signal),
    );
  }

  /** Hourly model tokens for one date, using the heatmap's timezone offset. */
  dayUsage(
    projectId: string,
    day: string,
    offsetMinutes = 0,
    signal?: AbortSignal,
  ): Promise<DayUsageResponse> {
    return this.request(
      `/api/projects/${encodeURIComponent(projectId)}/usage/day${queryString({
        day, offset_minutes: offsetMinutes,
      })}`,
      withSignal(signal),
    );
  }

  /** Which top-level sessions were active in a window of at most seven days,
   * newest recorded activity first, each with its tree's turns and the gaps
   * inside them longer than `gapMs` (15 minutes unless asked). It spans
   * sessions, so it needs the bearer. */
  activity(
    window: {
      sinceMs: number;
      untilMs?: number;
      sessions?: readonly string[];
      gapMs?: number;
      limit?: number;
    },
    signal?: AbortSignal,
  ): Promise<ActivityResponse> {
    return this.request(
      `/api/activity${queryString({
        since_ms: window.sinceMs,
        until_ms: window.untilMs,
        sessions: window.sessions === undefined ? undefined : window.sessions.join(","),
        gap_ms: window.gapMs,
        limit: window.limit,
      })}`,
      withSignal(signal),
    );
  }

  /** What root sessions and their subagents used, and what it cost at list
   * prices: each one's whole life and its part of the window, with that part
   * by model and, when asked, in steps, by member, by kind and with its
   * working time. Without `sessions`: every one with activity or spend in the
   * window. A cost that is absent is unknown, never $0. It spans sessions, so
   * it needs the bearer. */
  spend(
    ask: {
      sinceMs: number;
      untilMs?: number;
      stepMs?: number;
      sessions?: readonly string[];
      split?: "kind";
      members?: boolean;
      worked?: boolean;
    },
    signal?: AbortSignal,
  ): Promise<SpendResponse> {
    return this.request(
      `/api/spend${queryString({
        since_ms: ask.sinceMs,
        until_ms: ask.untilMs,
        step_ms: ask.stepMs,
        sessions: ask.sessions === undefined ? undefined : ask.sessions.join(","),
        split: ask.split,
        members: ask.members,
        worked: ask.worked,
      })}`,
      withSignal(signal),
    );
  }

  /** The price book behind every cost figure: its basis (list-price
   * equivalent), version, sources, and the book the projection's rollup was
   * priced with. */
  pricing(signal?: AbortSignal): Promise<PricingResponse> {
    return this.request("/api/pricing", withSignal(signal));
  }

  /** Put a newer price file in use, by its exact text: its hash covers that
   * text. The daemon keeps it for its next start and prices the stored usage
   * again; a file it refuses changes nothing, and the error says why. Bearer
   * only. */
  adoptPrices(file: string, signal?: AbortSignal): Promise<PriceBook> {
    return this.request("/api/pricing", {
      method: "POST",
      ...withSignal(signal),
      headers: { "content-type": "application/json" },
      body: file,
    });
  }

  /** Every store the daemon holds, named by its enrollment record or not:
   * state, sources, owned sessions, size and readiness. Bearer only. */
  stores(signal?: AbortSignal): Promise<StoresResponse> {
    return this.request("/api/stores", withSignal(signal));
  }

  /** One page of the top-level sessions a store owns, ordered by session id;
   * follow `next` until it is null. Bearer only. */
  storeSessions(
    name: string,
    options: { limit?: number; cursor?: string } = {},
    signal?: AbortSignal,
  ): Promise<StoreSessionsResponse> {
    return this.request(
      `/api/stores/${encodeURIComponent(name)}/sessions${queryString({
        limit: options.limit,
        cursor: options.cursor,
      })}`,
      withSignal(signal),
    );
  }

  /** Have the daemon read its enrollment record again and apply what changed
   * while running. It answers once every newly named session is listed, or
   * when `waitMs` (the daemon's own default unless asked) runs out. A record
   * it refuses changes nothing. Bearer only. */
  reloadEnrollment(options: { waitMs?: number } = {}, signal?: AbortSignal): Promise<ReloadResponse> {
    return this.request(`/api/enrollment/reload${queryString({ wait_ms: options.waitMs })}`, {
      method: "POST",
      ...withSignal(signal),
    });
  }

  /** Delete one store the record no longer names in its stores: its folder
   * leaves every list at once, then the disk. Bearer only. */
  deleteStore(name: string, signal?: AbortSignal): Promise<DeleteStoreResponse> {
    return this.request(`/api/stores/${encodeURIComponent(name)}/delete`, {
      method: "POST",
      ...withSignal(signal),
    });
  }

  /** A restarted app-owned daemon may bind another port. Abort old requests
   * and reconnect existing consumers without losing the reader's selection. */
  setBaseUrl(baseUrl: string): void {
    const origin = baseUrl.replace(/\/$/, "");
    if (origin === this.origin) return;
    this.origin = origin;
    this.connection.abort();
    this.connection = new AbortController();
    for (const subscription of this.subscriptions) subscription.restart();
    for (const listener of this.connectionListeners) listener();
  }

  onConnectionChange(listener: () => void): () => void {
    this.connectionListeners.add(listener);
    return () => {
      this.connectionListeners.delete(listener);
    };
  }

  private transport(path: string, query: QueryParams = {}): SubscriptionTransport {
    return {
      url: () => `${this.baseUrl.replace(/^http/, "ws")}${path}${queryString(query)}`,
      protocols: () => (this.credential === null ? undefined : webSocketProtocols(this.credential)),
      socket: this.WebSocketImpl,
      interval: this.notificationIntervalMs,
      onClose: (sub) => this.subscriptions.delete(sub),
    };
  }

  subscribeSession(sessionId: string, handlers: SessionSubscriptionHandlers): SessionSubscription {
    const sub = new SessionSubscription(
      this.transport(`/ws/sessions/${encodeURIComponent(sessionId)}`),
      handlers,
      this,
      sessionId,
    );
    this.subscriptions.add(sub);
    return sub;
  }

  /**
   * One session read by turns, live: `onSnapshot` with the newest `limit`
   * turns (20 unless asked), then `onTurn` with each turn that changed or
   * arrived. A reset keeps the held turns until the next snapshot. With
   * `outline`, each snapshot reads the session's outline first and hands it
   * over with the turns. A daemon without the turns view is told by
   * `onError` with a {@link TurnsUnsupportedError}, and the subscription
   * closes for good.
   */
  subscribeTurns(
    sessionId: string,
    handlers: TurnsSubscriptionHandlers,
    options: { limit?: number; outline?: boolean } = {},
  ): TurnsSubscription {
    const sub = new TurnsSubscription(
      this.transport(`/ws/sessions/${encodeURIComponent(sessionId)}`, {
        view: "turns",
        limit: options.limit ?? 20,
      }),
      handlers,
      this,
      sessionId,
      options.outline ?? false,
    );
    this.subscriptions.add(sub);
    return sub;
  }

  subscribeMeta(handlers: MetaSubscriptionHandlers): MetaSubscription {
    const sub = new MetaSubscription(this.transport("/ws/meta"), handlers);
    this.subscriptions.add(sub);
    return sub;
  }

  subscribeCollaboration(
    sessionId: string,
    handlers: CollaborationSubscriptionHandlers,
  ): CollaborationSubscription {
    const sub = new CollaborationSubscription(
      this.transport(`/ws/collaboration/${encodeURIComponent(sessionId)}`),
      handlers,
    );
    this.subscriptions.add(sub);
    return sub;
  }
}

const timelineOrder = (a: TimelineEntry, b: TimelineEntry) =>
  a.ordinal - b.ordinal || a.timeline_id.localeCompare(b.timeline_id);

/** Apply the same canonical patch to visible rows, held pages, and anchors. */
function patchRow(row: TimelineEntry | undefined, mutation: Mutation): TimelineEntry | undefined {
  switch (mutation.type) {
    case "message": {
      const { type: _tag, ...incoming } = mutation;
      return row?.body.type === "tool_use" && incoming.body.type === "tool_use"
        ? {
            ...incoming,
            body: {
              ...incoming.body,
              tool: retainHydratedWorkflowRun(row.body.tool, incoming.body.tool),
            },
          }
        : incoming;
    }
    case "tool_updated":
      return row?.body.type === "tool_use"
        ? {
            ...row,
            body: { ...row.body, tool: retainHydratedWorkflowRun(row.body.tool, mutation.tool) },
          }
        : row;
    case "usage": {
      if (!row) return row;
      // The read-time cost belongs to the replaced usage: never keep the old.
      const { cost: _replaced, ...rest } = row;
      const next = { ...rest, usage: mutation.tokens, model: mutation.model, at: mutation.ts };
      return mutation.cost === null ? next : { ...next, cost: mutation.cost };
    }
    default:
      return row;
  }
}

interface PendingRead {
  controller: AbortController;
  mutations: Mutation[];
}

export class SessionSubscription extends BaseSubscription {
  private readonly handlers: SessionSubscriptionHandlers;
  private readonly client: RosettaClient;
  private readonly sessionId: string;
  private readonly rows = new Map<string, TimelineEntry>();
  private readonly visible = new OrderedCache<TimelineEntry>(
    (row) => row.timeline_id,
    timelineOrder,
  );
  private timelineMeta: TimelineMeta = { tasks: [], workflows: [], plans: [], artifacts: [] };
  private generation = 0;
  private watermark: string | null = null;
  private readonly pending = new Set<PendingRead>();
  private rowsDirty = false;
  private metaDirty = false;

  constructor(
    transport: SubscriptionTransport,
    handlers: SessionSubscriptionHandlers,
    client: RosettaClient,
    sessionId: string,
  ) {
    super(transport);
    this.handlers = handlers;
    this.client = client;
    this.sessionId = sessionId;
    this.start();
  }

  entries(): TimelineEntry[] {
    return this.visible.values();
  }

  protected dispose(): void {
    for (const read of this.pending) read.controller.abort();
    this.pending.clear();
  }

  protected invalidate(): void {
    const hadSnapshot = this.watermark !== null;
    this.cancelChange();
    this.generation++;
    this.watermark = null;
    this.dispose();
    this.rows.clear();
    this.visible.replace([]);
    this.timelineMeta = { tasks: [], workflows: [], plans: [], artifacts: [] };
    this.rowsDirty = this.metaDirty = false;
    if (hadSnapshot) this.handlers.onReset?.();
  }

  protected handleFrame(frame: ServerFrame): void {
    switch (frame.frame) {
      case "timeline_snapshot":
        this.invalidate();
        // A reader that closed in its onReset is handed nothing more.
        if (this.closed) break;
        this.watermark = frame.watermark;
        for (const row of frame.entries) this.rows.set(row.timeline_id, row);
        this.visible.replace(frame.entries);
        this.timelineMeta = normalizeTimelineMeta(frame.timeline_meta);
        this.stamp = frame.stamp;
        this.handlers.onSnapshot?.({
          entries: frame.entries,
          cursor: frame.cursor,
          watermark: frame.watermark,
        });
        // Nor after its onSnapshot: no `live` after `closed`.
        if (this.closed) break;
        this.rowsDirty = this.metaDirty = true;
        this.live();
        this.changed(true);
        break;
      case "caught_up":
        // A partial replay leaves stamp unchanged and is replayed again.
        this.stamp = frame.stamp;
        this.live();
        this.changed(true);
        break;
      case "timeline_meta_snapshot":
        this.timelineMeta = normalizeTimelineMeta(frame.timeline_meta);
        this.metaDirty = true;
        if (frame.stamp !== null) {
          this.stamp = frame.stamp;
          this.live();
        }
        this.changed();
        break;
      case "mutation":
        if (frame.mutation.type === "session_swept") {
          this.restart();
          return;
        }
        this.apply(frame.mutation);
        if (frame.stamp !== null) {
          this.stamp = frame.stamp;
          this.live();
        }
        this.changed();
        break;
      case "resync":
        this.stamp = null;
        this.invalidate();
        if (!this.closed) this.setStatus("resyncing");
        break;
      default:
        break;
    }
  }

  private apply(mutation: Mutation): void {
    if (
      mutation.type !== "message" &&
      mutation.type !== "tool_updated" &&
      mutation.type !== "usage"
    )
      return;
    for (const read of this.pending) {
      // An overwhelmed read retries instead of silently dropping a late patch.
      if (read.mutations.length >= 4096) read.controller.abort();
      else read.mutations.push(mutation);
    }
    const current = this.rows.get(mutation.timeline_id);
    const row = patchRow(current, mutation);
    if (row === undefined || row === current) return;
    this.rows.set(row.timeline_id, row);
    if (
      this.visible.get(row.timeline_id) !== undefined ||
      (current === undefined && mutation.type === "message")
    ) {
      this.visible.set(row);
      this.rowsDirty = true;
    }
  }

  /** Hold a page in this cache without displaying it until the reader pulls. */
  async fetchPage(cursor: string, limit = 200, signal?: AbortSignal): Promise<TimelinePage> {
    return this.read(
      async (signal) => this.client.timeline(this.sessionId, { cursor, limit }, signal),
      false,
      signal,
    );
  }

  /** Reveal cached identities using their latest patched values. */
  reveal(entries: readonly TimelineEntry[]): void {
    for (const entry of entries) {
      const row = this.rows.get(entry.timeline_id);
      if (row !== undefined) this.visible.set(row);
    }
    this.rowsDirty = true;
    this.changed(true);
  }

  async loadEntry(timelineId: string, signal?: AbortSignal): Promise<boolean> {
    await this.read(
      async (signal) => {
        const result = await this.client.timelineEntryResponse(this.sessionId, timelineId, signal);
        return { entries: [result.entry], watermark: result.watermark, cursor: null };
      },
      true,
      signal,
    );
    return true;
  }

  private async read(
    load: (signal: AbortSignal) => Promise<TimelinePage>,
    show: boolean,
    signal?: AbortSignal,
  ): Promise<TimelinePage> {
    if (this.closed || this.watermark === null)
      throw new DOMException("The session is synchronizing", "AbortError");
    const generation = this.generation;
    const read: PendingRead = { controller: new AbortController(), mutations: [] };
    this.pending.add(read);
    const combined = AbortSignal.any([read.controller.signal, ...(signal ? [signal] : [])]);
    try {
      const page = await load(combined);
      combined.throwIfAborted();
      if (generation !== this.generation || this.closed)
        throw new DOMException("The session changed", "AbortError");
      if (page.watermark !== this.watermark)
        throw new CursorExpiredError("The session was rewritten");
      for (const incoming of page.entries) {
        let row: TimelineEntry | undefined = incoming;
        for (const mutation of read.mutations) {
          if (
            (mutation.type === "message" ||
              mutation.type === "tool_updated" ||
              mutation.type === "usage") &&
            mutation.timeline_id === incoming.timeline_id
          )
            row = patchRow(row, mutation);
        }
        if (row === undefined) continue;
        this.rows.set(row.timeline_id, row);
        if (show || this.visible.get(row.timeline_id) !== undefined) {
          this.visible.set(row);
          this.rowsDirty = true;
        }
      }
      this.changed(show);
      return page;
    } catch (error) {
      if (error instanceof CursorExpiredError && generation === this.generation) {
        this.restart();
        // The restart says onReset and connecting; a reader that closed there
        // hears no error after `closed`. The read still throws it.
        if (!this.closed)
          this.handlers.onError?.({ code: "cursor_expired", message: error.message });
      }
      throw error;
    } finally {
      this.pending.delete(read);
    }
  }

  protected flushChanges(): void {
    if (this.rowsDirty) {
      this.rowsDirty = false;
      this.handlers.onChange?.(this.entries());
    }
    // A reader that closed in its onChange is handed no work index.
    if (this.metaDirty && !this.closed) {
      this.metaDirty = false;
      this.handlers.onTimelineMetaChange?.(this.timelineMeta);
    }
  }
  protected onStatus(status: SubscriptionStatus): void {
    this.handlers.onStatus?.(status);
  }
  protected onError(error: ApiError): void {
    this.handlers.onError?.(error);
  }
}

export class MetaSubscription extends BaseSubscription {
  private readonly handlers: MetaSubscriptionHandlers;
  private readonly runtimes = new OrderedCache<RuntimeRow>(
    (r) => r.id,
    (a, b) => a.id.localeCompare(b.id),
  );
  private readonly projects = new OrderedCache<ProjectRow>(
    (r) => r.id,
    (a, b) => a.name.localeCompare(b.name) || a.id.localeCompare(b.id),
  );
  private readonly sessions = new OrderedCache<SessionRow>(
    (r) => r.id,
    (a, b) => b.updated_at - a.updated_at || a.id.localeCompare(b.id),
  );
  private dirty = false;
  private source: "snapshot" | "mutation" = "snapshot";

  constructor(transport: SubscriptionTransport, handlers: MetaSubscriptionHandlers) {
    super(transport);
    this.handlers = handlers;
    this.start();
  }
  state(): MetaState {
    return {
      runtimes: this.runtimes.values(),
      projects: this.projects.values(),
      sessions: this.sessions.values(),
    };
  }
  protected invalidate(): void {
    this.cancelChange();
    this.dirty = false;
  }
  protected handleFrame(frame: ServerFrame): void {
    switch (frame.frame) {
      case "meta_snapshot":
        this.runtimes.replace(frame.runtimes);
        this.projects.replace(frame.projects);
        this.sessions.replace(frame.sessions);
        this.dirty = true;
        this.source = "snapshot";
        this.live();
        this.changed(true);
        break;
      case "mutation": {
        const mutation = frame.mutation;
        if (mutation.type === "runtime") {
          const { type: _tag, ...row } = mutation;
          this.runtimes.set(row);
        } else if (mutation.type === "project") {
          const { type: _tag, ...row } = mutation;
          this.projects.set(row);
        } else if (mutation.type === "session") {
          const { type: _tag, ...row } = mutation;
          this.sessions.set(row);
        } else return;
        this.dirty = true;
        this.source = "mutation";
        this.changed();
        break;
      }
      case "resync":
        this.invalidate();
        this.setStatus("resyncing");
        break;
      default:
        break;
    }
  }
  protected flushChanges(): void {
    if (this.dirty) {
      this.dirty = false;
      this.handlers.onChange?.(this.state(), this.source);
    }
  }
  protected onStatus(status: SubscriptionStatus): void {
    this.handlers.onStatus?.(status);
  }
  protected onError(error: ApiError): void {
    this.handlers.onError?.(error);
  }
}

export interface CollaborationSubscriptionHandlers {
  onChange?: (state: CollaborationTimeline) => void;
  onReset?: () => void;
  onStatus?: (status: SubscriptionStatus) => void;
  onError?: (error: ApiError) => void;
}

export class CollaborationSubscription extends BaseSubscription {
  private readonly handlers: CollaborationSubscriptionHandlers;
  private readonly rows = new OrderedCache<TimelineEntry>((r) => r.timeline_id, timelineOrder);
  private readonly observations = new Map<string, ResponseRuntime>();
  private dirty = false;
  constructor(transport: SubscriptionTransport, handlers: CollaborationSubscriptionHandlers) {
    super(transport);
    this.handlers = handlers;
    this.start();
  }
  private observe(observation: ResponseRuntime): void {
    this.observations.set(
      JSON.stringify([observation.response_id, observation.model, observation.effort]),
      observation,
    );
  }
  protected invalidate(): void {
    this.cancelChange();
    this.rows.replace([]);
    this.observations.clear();
    this.dirty = false;
    this.handlers.onReset?.();
  }
  protected handleFrame(frame: ServerFrame): void {
    switch (frame.frame) {
      case "collaboration_snapshot":
        this.invalidate();
        this.rows.replace(frame.entries);
        for (const observation of frame.response_runtimes) this.observe(observation);
        this.dirty = true;
        this.live();
        this.changed(true);
        break;
      case "response_runtime":
        this.observe(frame.observation);
        this.dirty = true;
        this.changed();
        break;
      case "mutation":
        if (frame.mutation.type === "message" && frame.mutation.body.type === "collaboration") {
          const { type: _tag, ...row } = frame.mutation;
          this.rows.set(row);
          this.dirty = true;
          this.changed();
        }
        break;
      case "resync":
        this.invalidate();
        this.setStatus("resyncing");
        break;
      default:
        break;
    }
  }
  protected flushChanges(): void {
    if (this.dirty) {
      this.dirty = false;
      this.handlers.onChange?.({
        entries: this.rows.values(),
        response_runtimes: [...this.observations.values()],
      });
    }
  }
  protected onStatus(status: SubscriptionStatus): void {
    this.handlers.onStatus?.(status);
  }
  protected onError(error: ApiError): void {
    this.handlers.onError?.(error);
  }
}
