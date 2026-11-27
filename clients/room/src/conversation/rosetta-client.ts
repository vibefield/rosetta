// The compile check that holds the view to the client it is built for. The
// view reads one session through `ConversationSessionClient`, and rosetta's own
// `RosettaClient` is one. If the client's turn reads, its subscription handlers
// or its asset reads change shape, this file stops compiling and the room's
// build stops with it. Types only: nothing here runs, and no file imports it.
import type { RosettaClient } from "@vibefield/rosetta-protocol";
import type { ConversationSessionClient, TurnsSubscriptionHandlers } from "./ports";

type Holds<T extends true> = T;

/** A `RosettaClient` is a session client for the view. */
export type ClientIsASessionClient = Holds<
  RosettaClient extends ConversationSessionClient ? true : false
>;

/** The handlers the view gives a turns subscription are the ones the client takes. */
export type HandlersAreTheClients = Holds<
  Parameters<RosettaClient["subscribeTurns"]>[1] extends TurnsSubscriptionHandlers
    ? TurnsSubscriptionHandlers extends Parameters<RosettaClient["subscribeTurns"]>[1]
      ? true
      : false
    : false
>;
