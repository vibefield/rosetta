// A markdown file, rendered — or read as its own source, which is the one
// switch this view offers. Both readings are true, and a viewer that only
// offers the pretty one is hiding the file from the person who came to see
// the file.

import { useMemo } from "react";
import { parseMarkdown } from "../markdown";
import { MarkdownBlocks } from "../markdown/render";
import type { ViewBodyProps } from "../types";
import { CodeView } from "./CodeView";

export const MARKDOWN_MODES = [
  { id: "rendered", label: "Rendered" },
  { id: "source", label: "Source" },
] as const;

/** What a file says of itself before it begins, between two rules: a skill's
 * name and when to use it. As Markdown its lines would be one heading. It is
 * a sentence more often than not, so it takes no colours of code. */
const FRONT = /^---[ \t]*\r?\n([\w-]+:[^]*?)\r?\n---[ \t]*(?:\r?\n|$)/;

export function MarkdownView(props: ViewBodyProps) {
  const { file, mode, renderMarkdown } = props;
  const [front, blocks] = useMemo(() => {
    const text = mode === "source" || renderMarkdown !== undefined ? "" : (file.text ?? "");
    const opening = FRONT.exec(text);
    return [opening?.[1], parseMarkdown(text.slice(opening?.[0].length))];
  }, [file, mode, renderMarkdown]);

  if (mode === "source") return <CodeView {...props} />;

  return (
    <div className="ah-fileview__scroll ah-md">
      <div className="ah-md__measure ah-markdown">
        {front !== undefined && (
          <div className="ah-md__front">
            <MarkdownBlocks blocks={[{ type: "code", language: null, text: front }]} />
          </div>
        )}
        {renderMarkdown === undefined ? <MarkdownBlocks blocks={blocks} /> : renderMarkdown(file.text ?? "")}
      </div>
    </div>
  );
}
