// @vibefield/rosetta-room/conversation: the conversation view, an entry of its
// own. It reads one conversation by turns over a chain of sessions, through a
// session port and the room's asset source, and draws it windowed with the
// room's own prose, pictures and videos. Its static import graph reaches none
// of the room's file viewer, charts, worktree, git or search, and no mille or
// Radix package, so a host can load it apart from the room. Its stylesheet is
// `@vibefield/rosetta-room/styles/conversation.css`.
export { ConversationView } from "./ConversationView";
export { conversationLeads, conversationRowsOf, estimateRowHeight, knownParts, turnStateOf } from "./model";
export type { ConversationRowRef, ConversationRowSides, ConversationRowsInput, ConversationSide } from "./model";
export { isTurnsUnsupported, TURNS_UNSUPPORTED_ERROR } from "./ports";
export type {
  ConversationHostItem,
  ConversationLatest,
  ConversationMedia,
  ConversationPrompt,
  ConversationSessionClient,
  ConversationSessionPort,
  ConversationTurnFacts,
  ConversationUnavailable,
  ConversationViewHandle,
  ConversationViewProps,
  TurnsSubscriptionHandlers,
} from "./ports";
export { CONVERSATION_WORDS, defaultOutcomeWords, defaultRequestWords, defaultRunWords } from "./words";
export type { ConversationWords } from "./words";
export { defaultRunRowWords } from "./ConversationRunRows";
export type { RunRowWords } from "./ConversationRunRows";
export { ConversationProse } from "./ConversationProse";
export type { ConversationProseProps } from "./ConversationProse";
