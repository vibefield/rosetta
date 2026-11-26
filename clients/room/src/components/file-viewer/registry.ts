// Which view a file gets, and what the dialog is allowed to do with it.
//
// Two tables, read once per open: what a name says a file is (`kinds.ts`,
// which imports no view) and the view that draws each kind (here). Adding a
// format is an entry in them — never a branch inside a view, and never a
// condition in the dialog, which is the point of the whole arrangement: the
// dialog knows there are views, and it does not know what any of them are.

import { languageFor } from "./syntax";
import { kindOfName } from "./kinds";
import type { NamedViewerId } from "./kinds";
import type { FileKind, ViewerDefinition } from "./types";
import { BinaryView } from "./views/BinaryView";
import { CodeView } from "./views/CodeView";
import { DiffView } from "./views/DiffView";
import { ImageView, IMAGE_MODES } from "./views/ImageView";
import { MarkdownView, MARKDOWN_MODES } from "./views/MarkdownView";
import { SvgView, SVG_MODES } from "./views/SvgView";
import { imageMediaTypeFromBytes } from "../../lib/image-media";

const KB = 1024;
const MB = 1024 * KB;

/** Source is read whole so the highlighter can see block comments across the
 * file. Two megabytes of it is a very large source file and a fast read; past
 * that the honest move is to say the number rather than to freeze. */
const TEXT_LIMIT = 2 * MB;
/** An image is decoded by the compositor, not by us, so it can be larger. */
const IMAGE_LIMIT = 32 * MB;
/** A hex dump shows its first pages, but the read still crosses a port. */
const BINARY_LIMIT = 8 * MB;

const CODE: ViewerDefinition = {
  id: "code",
  payload: "text",
  maxBytes: TEXT_LIMIT,
  actions: ["copy-path"],
  Body: CodeView,
};

/** HTML is shown as source and never rendered. A page in a worktree is
 * untrusted markup with scripts in it, and this room has a preload bridge; the
 * place that can safely run it is a browser, which is what the extra act
 * offers. That the safe answer and the useful one agree here is luck worth
 * taking. */
const HTML: ViewerDefinition = {
  ...CODE,
  id: "html",
  actions: ["copy-path", "open-in-browser"],
};

const MARKDOWN: ViewerDefinition = {
  id: "markdown",
  payload: "text",
  maxBytes: TEXT_LIMIT,
  modes: MARKDOWN_MODES,
  actions: ["copy-path"],
  Body: MarkdownView,
};

const IMAGE: ViewerDefinition = {
  id: "image",
  payload: "bytes",
  maxBytes: IMAGE_LIMIT,
  modes: IMAGE_MODES,
  actions: ["copy-path"],
  Body: ImageView,
};

/** SVG takes `text` as well as bytes, because its source half is the same
 * code view every other file gets. */
const SVG: ViewerDefinition = {
  id: "svg",
  payload: "text",
  maxBytes: TEXT_LIMIT,
  modes: SVG_MODES,
  actions: ["copy-path", "open-in-browser"],
  Body: SvgView,
};

/** A change, not a file. Its limit is `Infinity` because git bounds its own
 * output host-side and a diff's size has nothing to do with the file's. */
const DIFF: ViewerDefinition = {
  id: "diff",
  payload: "compare",
  maxBytes: Number.POSITIVE_INFINITY,
  actions: ["copy-path"],
  Body: DiffView,
};

const BINARY: ViewerDefinition = {
  id: "binary",
  payload: "bytes",
  maxBytes: BINARY_LIMIT,
  actions: ["copy-path"],
  Body: BinaryView,
};

/** The view that draws each kind a name can say. */
const VIEWER_OF: Readonly<Record<NamedViewerId, ViewerDefinition>> = {
  code: CODE,
  html: HTML,
  markdown: MARKDOWN,
  image: IMAGE,
  svg: SVG,
  binary: BINARY,
};

export const BINARY_KIND: FileKind = {
  viewer: BINARY,
  label: "Binary",
  language: null,
  mime: null,
};

/**
 * The kind for a change rather than a file.
 *
 * Chosen by the CALLER, not by the name: the same `main.rs` is a source file
 * when the tree opens it and a diff when the git column does, and only the
 * caller knows which act it is serving.
 */
export function diffKind(name: string): FileKind {
  return { viewer: DIFF, label: "Diff", language: languageFor(name), mime: null };
}

/** What a file name says the file is, and the view that draws it. Extension
 * only — see `syntax/languages` for why the bytes get no vote here. */
export function resolveKind(name: string): FileKind {
  const kind = kindOfName(name);
  return { viewer: VIEWER_OF[kind.viewer], label: kind.label, language: kind.language, mime: kind.mime };
}

/** Only for a source-proven image slot; extensionless tool captures need the
 * same format hint whether opened from a loaded tile or reached with Next. */
export function imageKind(name: string, bytes?: Uint8Array): FileKind {
  const kind = resolveKind(name);
  if (kind.viewer.id === "image" || kind.viewer.id === "svg") return kind;
  const mime = bytes ? imageMediaTypeFromBytes(bytes) : null;
  if (mime === "image/svg+xml") return resolveKind("image.svg");
  return { viewer: IMAGE, label: mime?.split("/")[1]!.toUpperCase() ?? "Image", language: null, mime };
}

/**
 * Does this look like something no one can read as text?
 *
 * The test git has used for decades: a NUL byte in the first pages. It is a
 * heuristic and it is named as one — but it is the heuristic that is right
 * about real files, and the alternative is showing a reader a screenful of
 * replacement characters and calling it a document.
 */
export function looksBinary(bytes: Uint8Array): boolean {
  const end = Math.min(bytes.length, 8 * KB);
  for (let at = 0; at < end; at += 1) {
    if (bytes[at] === 0) return true;
  }
  return false;
}
