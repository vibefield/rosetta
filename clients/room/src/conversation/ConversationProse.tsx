// The words of a reply, drawn as the conversation view draws a landed one: the
// room's prose (markdown as React elements, never set as HTML; a code bar over
// each top-level fence) in the reply's text block, at the view's text size.
//
// The view draws every reply's words with this component. A host draws a reply
// that is still being written with it too, in the view's `tail`, so nothing
// changes look when the reply lands as a turn's part.
import type { ReactElement } from "react";
import { Prose } from "../components/transcript/Prose";

/** What a reply's words take. */
export interface ConversationProseProps {
  /** The reply's words, as markdown. */
  readonly text: string;
  /** What a link draws: `"open"` (the default, as the view's) a link the host
   * opens, `"inert"` its words alone. A host passes the view's own `links`. */
  readonly links?: "open" | "inert";
  /** Told how a code bar's copy went ("Copied", or why not). Absent, nothing
   * is said. */
  readonly onReceipt?: (message: string) => void;
}

const SAY_NOTHING = (): void => {};

export function ConversationProse({ text, links = "open", onReceipt = SAY_NOTHING }: ConversationProseProps): ReactElement {
  return (
    <div className="tr-prose ah-syntax tr-conv__prose">
      <Prose text={text} onReceipt={onReceipt} links={links} />
    </div>
  );
}
