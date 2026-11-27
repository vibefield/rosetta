// @vibefield/rosetta-room/conversation: the conversation view, an entry of its
// own. It reads one conversation by turns over a chain of sessions, through a
// session port and the room's asset source, and draws it windowed with the
// room's own prose, pictures and videos. Its static import graph reaches none
// of the room's file viewer, charts, worktree, git or search, and no mille or
// Radix package, so a host can load it apart from the room. Its stylesheet is
// `@vibefield/rosetta-room/styles/conversation.css`.
//
// Two of its parts are for a host's own drawing beside the view's. The
// `runLead` slot draws a host's node before a run line's words, inside the
// line, in a span of its own that assistive tech skips; the gap after it is the
// sheet's (`--tr-conv-run-lead-gap`, 6px by default). `ConversationProse` is the
// component the view draws every reply's words with: a host draws a reply still
// being written with it in the `tail`, passing the view's `links`, so nothing
// changes look when the reply lands.
//
// The lines a turn draws of its runs, of the parts its read left out and of
// its media are a host's to say through `words` (`ConversationViewWords`).
// Each is the whole line: the view adds nothing to it.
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
  ConversationViewWords,
  TurnsSubscriptionHandlers,
} from "./ports";
export { CONVERSATION_WORDS, defaultOutcomeWords, defaultRequestWords, defaultRunWords } from "./words";
export type { ConversationWords } from "./words";
export { defaultRunRowWords } from "./ConversationRunRows";
export type { RunRowWords } from "./ConversationRunRows";
export { ConversationProse } from "./ConversationProse";
export type { ConversationProseProps } from "./ConversationProse";
