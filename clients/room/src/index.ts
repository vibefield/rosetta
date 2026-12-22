// @vibefield/rosetta-room — rosetta's History room behind injected ports. A host hands
// it a catalog, a way to open one session's body, an asset source and, on a
// desktop, a host port; the room dials nothing itself. See README.md.
//
// @atlas rule room-dials-nothing "The room dials nothing: every byte arrives through a port" {
//   forbid text "fetch(", "new WebSocket(", "new EventSource(", "XMLHttpRequest" in pkg:@vibefield/rosetta-room
//   see "clients/room/README.md#what-the-package-never-does"
// }

export { HistoryRoom } from "./HistoryRoom";
export type {
  HistoryRoomHandle,
  HistoryRoomProps,
  HistoryRoomSearch,
  RoomInset,
  RoomSelection,
  RoomTarget,
} from "./HistoryRoom";

/** What a host may hand the room beyond its ports (all optional). */
export type {
  RoomAct,
  RoomFilter,
  RoomFolder,
  RoomFolderGroup,
  RoomFolders,
  RoomHeadActs,
  RoomHostInputs,
  RoomImportSign,
  RoomMenu,
  RoomMenuGroup,
  RoomMenuItem,
  RoomProjectContext,
  RoomProjectRow,
  RoomRename,
  RoomSection,
  RoomSessionFoot,
  RoomSessionRow,
  RoomWaitMark,
  RoomWaitPlace,
} from "./host-inputs";

/** R11 — the import as the room hands it to a host that draws its sign. */
export type {
  ImportSign,
  ImportSignAgent,
  ImportSignPart,
  ImportSignSpace,
  ImportSignStep,
  ImportSignTone,
} from "./lib/import-sign";

/** The reader (PK3): one session's transcript, read-only, at a line. */
export { TranscriptReader } from "./TranscriptReader";
export type { ReaderAddress, TranscriptReaderProps } from "./TranscriptReader";

/** The file viewer, for a host with a file to show and no room around it. */
export { FileViewerDialog } from "./components/file-viewer";
export type { FileHandle, FileSource, FileViewerDialogProps } from "./components/file-viewer";

export type {
  AssetSource,
  AssetUrl,
  CatalogPort,
  CatalogSearch,
  CatalogStatus,
  Closable,
  CollaborationFeed,
  FigureWindow,
  GitFacts,
  GitWorktree,
  HostPort,
  InstalledBrowser,
  IngestionPort,
  RoomPorts,
  SessionClient,
  SessionFeed,
  SessionPort,
  WorktreeFileActionRequest,
  WorktreeFileActionResult,
  WorktreeHostEvent,
  WorktreeHostPort,
  WorktreeOpenResult,
  WorktreeSize,
} from "./ports";
export type { SummaryTab } from "./room-context";
export type { ProjectStats } from "./lib/model";
export type { KeyValueStore } from "./lib/room-storage";
export { DEFAULT_STORAGE_PREFIX } from "./lib/room-storage";

/** A host that holds rosetta's own StatusResponse reads it with this. */
export { catalogStatusOf } from "./lib/catalog-status";

// Parts a host's own shell may reuse, so it reads like the room it holds.
export { AgentMark, agentLabel } from "./lib/agents";
export { lastActive } from "./lib/format";
export { hasPrimaryModifier, shortcutLabel } from "./components/search/shortcut";
export { MoonGlyph, SunGlyph } from "./lib/icons";
