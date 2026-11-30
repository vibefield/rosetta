// The room's doors. The room dials nothing: every list, figure, transcript
// byte and desktop act it draws arrives through a port a HOST hands it.
// rosetta's own app hands it adapters over its one client; another host
// hands it adapters over its own daemon's doors. The room never knows which.
import type {
  AssetRef,
  ArtifactListRequest,
  ArtifactPage,
  CollaborationSubscriptionHandlers,
  CommandResponse,
  DaemonMemory,
  DaemonStorage,
  DayUsageResponse,
  ImageVariant,
  IngestProgress,
  Ingestion,
  IngestionCommand,
  MetaSubscriptionHandlers,
  RosettaClient,
  RuntimeIngestStatus,
  SearchBuildProgress,
  SearchReadiness,
  SearchResponse,
  SessionSubscriptionHandlers,
  TimelineEntry,
  TimelineMetaPlanSource,
  TimelinePage,
  UsageResponse,
} from "@vibefield/rosetta-protocol";
import type { ProjectStats } from "./lib/model";

/** A live subscription the room can end. */
export interface Closable {
  close(): void;
}

/** The index's own state, as the room reads it. */
export interface CatalogStatus {
  /** Canonical publication: the cross-session figures are served. */
  readonly canonicalReady: boolean;
  readonly searchReadiness: SearchReadiness;
  readonly searchProgress: SearchBuildProgress | null;
  /** The cold-start board; null from an index that keeps none. */
  readonly ingest: IngestProgress | null;
  readonly startedAt: number | null;
  readonly uptimeMs: number;
  /** What the index keeps on this machine, part by part, and the memory it
   * holds (rosetta 0.1.9): the import sign's space (R11). Absent, or null,
   * from an index that does not say: the sign then says nothing of space. */
  readonly storage?: DaemonStorage | null | undefined;
  readonly memory?: DaemonMemory | null | undefined;
  /** Each watched runtime's live counters since the index started, which
   * the sign reads after the import (when each agent last brought something
   * in). Absent: none. */
  readonly runtimes?: readonly RuntimeIngestStatus[] | undefined;
}

/** The window the figures are folded over: since when, in which timezone. */
export interface FigureWindow {
  readonly sinceMs: number;
  readonly offsetMinutes: number;
}

/** One settled search, as the room's sheet asks it. */
export interface CatalogSearch {
  readonly q: string;
  readonly limit: number;
  readonly project: string | null;
  readonly kind: string | null;
  readonly agent: string | null;
}

/**
 * The index's catalog: who and what exists, the figures a panel draws,
 * search, and the index's own state — never a transcript body.
 *
 * A project's sessions and the unassigned pseudo-project are the room's own
 * reading of the meta rows; a session's facts (tokens, messages, cost) are
 * its row in its project's `contribution`.
 */
export interface CatalogPort {
  /** Runtimes, projects and every session row, live: one snapshot, then
   * mutations. */
  subscribeMeta(handlers: MetaSubscriptionHandlers): Closable;
  /** Liveness, publication, search readiness and the cold-start board.
   * Rejects when the index cannot answer. */
  status(signal?: AbortSignal): Promise<CatalogStatus>;
  /** Fires when the host's route to the index changes; the room re-asks status. */
  onConnectionChange?(listener: () => void): () => void;
  /** The host's own sentence for why the index cannot answer, or null. */
  unavailable?(): string | null;
  /** One project's per-day heat over the window, and its sessions' facts. */
  projectStats(projectId: string, window: FigureWindow, signal?: AbortSignal): Promise<ProjectStats>;
  /** Every listed project's figures in one ask, for a host whose figures
   * fan out per call or that already holds them. Optional: present, the
   * room asks this once per refresh instead of `projectStats` per project;
   * a project missing from the answer counts as failed and is asked again. */
  projectStatsBatch?(
    projectIds: readonly string[],
    window: FigureWindow,
    signal?: AbortSignal,
  ): Promise<ReadonlyMap<string, ProjectStats>>;
  /** The selected project's usage by model and hour over the same window. */
  usage(projectId: string, window: FigureWindow, signal?: AbortSignal): Promise<UsageResponse>;
  /** One day of that project, hour by hour. */
  dayUsage(projectId: string, day: string, offsetMinutes: number, signal?: AbortSignal): Promise<DayUsageResponse>;
  search(request: CatalogSearch, signal?: AbortSignal): Promise<SearchResponse>;
  /** Explicitly presented HTML deliverables across the index. Optional for
   * hosts that expose only a session or use an older catalog. */
  readonly artifacts?: {
    list(request: ArtifactListRequest, signal?: AbortSignal): Promise<ArtifactPage>;
    read(sessionId: string, publicationId: string, signal?: AbortSignal): Promise<Uint8Array>;
  };
  /** Advisory: read this still-queued session next. Optional — a grant never
   * opens a write, so only a host that holds the daemon's bearer offers it;
   * without it the index keeps its own order. */
  boost?(sessionId: string, signal?: AbortSignal): Promise<unknown>;
}

/** One session's live transcript, as the room reads it. */
export interface SessionFeed extends Closable {
  entries(): TimelineEntry[];
  fetchPage(cursor: string, limit?: number, signal?: AbortSignal): Promise<TimelinePage>;
  reveal(entries: readonly TimelineEntry[]): void;
  loadEntry(timelineId: string, signal?: AbortSignal): Promise<boolean>;
}

/** One team member's delivered conversation. */
export interface CollaborationFeed extends Closable {
  restart(): void;
}

/**
 * What the room asks of ONE session: its live subscription and the reads that
 * hang off its rows. A `RosettaClient` is one; a host whose daemon wants a
 * per-session credential hands a client that carries it.
 */
export interface SessionClient {
  subscribeSession(sessionId: string, handlers: SessionSubscriptionHandlers): SessionFeed;
  subscribeCollaboration(
    sessionId: string,
    handlers: CollaborationSubscriptionHandlers,
  ): CollaborationFeed;
  timelineEntry(sessionId: string, timelineId: string, signal?: AbortSignal): Promise<TimelineEntry>;
  reportWork(sessionId: string, timelineId: string, signal?: AbortSignal): Promise<TimelineEntry[]>;
  command(sessionId: string, timelineId: string, signal?: AbortSignal): Promise<CommandResponse>;
  readFileTarget(
    sessionId: string,
    timelineId: string,
    targetIndex: number,
    signal?: AbortSignal,
  ): Promise<Uint8Array>;
  readPlan(sessionId: string, source: TimelineMetaPlanSource, signal?: AbortSignal): Promise<Uint8Array>;
  readArtifact?(sessionId: string, publicationId: string, signal?: AbortSignal): Promise<Uint8Array>;
  readTextAsset(asset: AssetRef, signal?: AbortSignal): Promise<string>;
  readAsset(asset: AssetRef, signal?: AbortSignal): Promise<Uint8Array>;
}

/**
 * Opens one session's body. The room opens a session at most once at a time
 * and follows every `open` with exactly one `close`, when nothing in the room
 * reads that session any more. `open` may answer at once or with a promise
 * (a host that must ask for a credential first).
 */
export interface SessionPort {
  open(sessionId: string): SessionClient | PromiseLike<SessionClient>;
  close(sessionId: string): void;
}

/** One checkout of the repository a root belongs to. */
export interface GitWorktree {
  readonly path: string;
  /** Absent on a detached HEAD. */
  readonly branch: string | null;
  /** The commit it has checked out, as git names it (a hex object id). What
   * a checkout with no branch is told apart by. Absent: the host does not
   * say; null: git named none (an unborn branch). */
  readonly head?: string | null | undefined;
  /** git still lists it, and its folder is gone (`prunable`). */
  readonly gone?: boolean | undefined;
  /** What the folder holds on disk, as a walk of it counts: everything under
   * it, ignored files and build output included. It is NOT what removing the
   * worktree would free (files cloned from a package store share their
   * blocks), and a linked folder is not followed. Here it is the figure the
   * host ALREADY holds (kept from an earlier walk); git facts start no walk.
   * A figure the host does not hold is asked for by name, for the rows on
   * screen only (`WorktreeHostPort.worktreeSizes`). */
  readonly sizeBytes?: number | null | undefined;
}

/** One asked worktree's figure: bytes; null while the host is walking the
 * folder (ask again shortly); absent when no figure can be had. */
export interface WorktreeSize {
  readonly path: string;
  readonly sizeBytes?: number | null | undefined;
}

/** Read-only git facts for one root. Every field is nullable because a folder
 * without a repository is a fact, not a failure: the room says less rather
 * than something untrue. */
export interface GitFacts {
  readonly branch: string | null;
  readonly dirty: number | null;
  readonly worktrees: readonly GitWorktree[];
}

/** An accepted request to start a new worktree engine generation. */
export type WorktreeOpenResult =
  | { readonly ok: true; readonly generation: number }
  | { readonly ok: false; readonly error: string };

export interface WorktreeFileActionRequest {
  readonly root: string;
  readonly generation: number;
  readonly action: "copyPath" | "revealInFileManager";
  /** POSIX paths below the displayed root; empty string names the root. */
  readonly paths: readonly string[];
}

export type WorktreeFileActionResult =
  | { readonly ok: true }
  | { readonly ok: false; readonly error: string };

/** What the host's worktree engine says, in the order it says it: a
 * generation starting or failing, and — once it is up — the two transferred
 * ports for the tree (mille's) and git. A port is a one-owner capability:
 * the room is its only consumer. */
export type WorktreeHostEvent =
  | {
      readonly type: "ports";
      readonly root: string;
      readonly generation: number;
      readonly treePort: MessagePort;
      readonly gitPort: MessagePort;
    }
  | {
      readonly type: "status";
      readonly root: string;
      readonly generation: number;
      readonly state: "starting" | "error";
      readonly message?: string;
    };

/** The worktree guest's engine, which only a desktop host can run. */
export interface WorktreeHostPort {
  /** Point the engine at a project root. Each accepted request starts a fresh
   * generation, including an explicit retry of the same root. */
  open(root: string): Promise<WorktreeOpenResult>;
  /** Branch · dirty count · worktrees for the open root, or null when the
   * folder is not a repository. */
  gitFacts(root: string, generation: number): Promise<GitFacts | null>;
  /** What these worktrees of the open root's repository hold on disk, in the
   * order asked. Asking is what makes a host walk a folder, and a walk is
   * work: the room names only the rows it is showing, each ask REPLACES what
   * the last one was owed, and a host keeps what it measured so that the next
   * opening walks nothing. Absent: this host measures nothing, and the list
   * draws no figure it was not given. */
  worktreeSizes?(
    root: string,
    generation: number,
    paths: readonly string[],
  ): Promise<readonly WorktreeSize[]>;
  /** Copy absolute path text or reveal one entry in the native file manager. */
  fileAction(request: WorktreeFileActionRequest): Promise<WorktreeFileActionResult>;
  /** The engine's events. A host replays what arrived before the room
   * listened; the returned function stops listening. */
  ports(listener: (event: WorktreeHostEvent) => void): () => void;
}

/** An installed browser offered by the host. The id is opaque to the room;
 * executable paths and launch arguments stay inside the desktop host. */
export interface InstalledBrowser {
  readonly id: string;
  readonly name: string;
  readonly icon: string | null;
}

/** What the room asks a desktop. A browser tab has none, and the room says
 * so: no worktree guest, a globe for every site icon, no "open in browser". */
export interface HostPort {
  /** The user's home directory, for writing paths as `~/…`; null when unknown. */
  readonly homeDir: string | null;
  /** The desktop's platform (`darwin`, …), for the names of its own acts. */
  readonly platform: string | null;
  /** Hand the exact HTML/SVG bytes to the chosen installed browser. Omitting
   * the id retains the default-browser action for hosts without discovery. */
  openInBrowser(name: string, bytes: Uint8Array, browserId?: string): Promise<boolean>;
  /** Render one bounded HTML document into a cached static PNG data URL.
   * Hosts without a screenshot renderer leave the grid preview unavailable. */
  artifactThumbnail?(html: string): Promise<string | null>;
  /** Re-read installed browsers. Absent on hosts with only a default action. */
  browsers?(): Promise<readonly InstalledBrowser[]>;
  /** Put words on the system clipboard through the desktop's own copy door.
   * A host whose page may not write the clipboard itself (a shell that grants
   * its window no clipboard permission) gives this, and every copy the room
   * makes goes through it; it rejects when the copy is refused. Absent: the
   * room writes the page's clipboard, as a browser tab does. */
  copyText?(text: string): Promise<void>;
  /** One site's own icon as an image URL, or null for every honest no — a
   * refused host, no icon, a timeout. The room draws the globe for all. */
  favicon(host: string): Promise<string | null>;
  /** Absent: the worktree guest stays closed and says why. */
  readonly worktree?: WorktreeHostPort | undefined;
}

/** An address an `<img>` or a `<video>` can load: now, later, or not at all. */
export type AssetUrl = string | null | PromiseLike<string | null>;

/** Where every stored image and attachment is addressed. */
export interface AssetSource {
  /**
   * One recorded image rendition's address, or null for the image's
   * "could not load" face. A host whose daemon wants no credential answers
   * the daemon's own URL (rosetta's app). A host whose daemon wants one cannot
   * put it in an `<img src>`: it fetches the bytes through a session's client
   * and answers an object URL — a promise while it fetches — bounding and
   * revoking what it made. The room asks on every mount and every retry, so
   * an evicted URL is asked for again, never reused, and a host must not
   * keep a failure. Every variant, `full` included, names a WebP the daemon
   * encoded (`RosettaClient.imageAssetUrl`): a recorded original's plain
   * member URL returns its recorded bytes, for opening or saving, and is
   * never an image's address.
   */
  imageAssetUrl(asset: AssetRef, variant: ImageVariant): AssetUrl;
  /** The address that names one stored attachment member, or null when the
   * room should not offer it. The room uses it as the attachment's identity
   * and to decide it can be opened; it never loads it. */
  attachmentAssetUrl(asset: AssetRef): string | null;
  /**
   * An address a `<video src>` can load for one recorded video member (MP4
   * or QuickTime), or null. Optional. The room asks only after the reader
   * presses play, never for a poster or a thumbnail. Answer one only for an
   * address that honours byte ranges: an address served whole, without
   * ranges, plays but cannot seek, and raises no error for the room to fall
   * back on. The daemon serves a member whole, so rosetta's app leaves this
   * door out. A host without this door, one that answers null, or one whose
   * address the element then fails to load is not an error: the room reads
   * the member's bytes through the reading session's client (`readAsset`)
   * and plays an object URL it makes and revokes itself, which seeks.
   * `attachmentAssetUrl` stays the member's identity and is never loaded.
   */
  mediaAssetUrl?(asset: AssetRef): AssetUrl;
  /** True: `mediaAssetUrl` honours byte ranges and may be asked BEFORE play, to draw a video's first frame from a
   *  `<video preload="metadata">`. Absent or false: asked only on play, as today. */
  readonly mediaFirstFrame?: boolean;
}

/** Everything a host hands the room. */
export interface IngestionPort {
  pause(id: string, command: IngestionCommand, signal?: AbortSignal): Promise<Ingestion>;
  resume(id: string, command: IngestionCommand, signal?: AbortSignal): Promise<Ingestion>;
}

export interface RoomPorts {
  readonly catalog: CatalogPort;
  readonly sessions: SessionPort;
  readonly assets: AssetSource;
  /** Optional daemon-level authority. Absence leaves history observation-only. */
  readonly ingestion?: IngestionPort | null;
  /** Absent: a browser tab, which the room states rather than papers over. */
  readonly host?: HostPort | null;
}

// A RosettaClient is a SessionClient as it stands; this line fails to compile
// the day the two drift apart.
type RosettaClientIsASessionClient = RosettaClient extends SessionClient ? true : never;
const rosettaClientIsASessionClient: RosettaClientIsASessionClient = true;
void rosettaClientIsASessionClient;
