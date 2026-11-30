// What a file's name says the file is, and which view would show it.
//
// The table alone, importing no view: the registry turns each answer into the
// view that draws it, and a part that only needs to know a file's kind (an
// attachment's name, a stored member's) reads it here without loading the
// viewer. Extension only — see `syntax/languages` for why the bytes get no
// vote here.

import { extensionOf, languageFor, PLAIN_TEXT } from "./syntax";
import type { Language } from "./syntax";

/** The views a name can choose. A diff is never chosen by a name: the caller
 * asks for one (`registry.diffKind`). */
export type NamedViewerId = "code" | "html" | "markdown" | "image" | "svg" | "binary";

/** What a name says a file is, before any view is chosen. */
export interface NamedKind {
  readonly viewer: NamedViewerId;
  /** The chip beside the name: "TypeScript", "Markdown", "PNG". */
  readonly label: string;
  /** Set when the view highlights source. */
  readonly language: Language | null;
  /** Set when the view needs a blob: `image/png`, `image/svg+xml`. */
  readonly mime: string | null;
}

export const IMAGE_TYPES: ReadonlyMap<string, string> = new Map([
  ["png", "image/png"],
  ["jpg", "image/jpeg"],
  ["jpeg", "image/jpeg"],
  ["gif", "image/gif"],
  ["webp", "image/webp"],
  ["avif", "image/avif"],
  ["bmp", "image/bmp"],
  ["ico", "image/x-icon"],
  ["apng", "image/apng"],
]);

/** Extensions worth refusing to decode as text before reading a byte. An
 * unknown extension is NOT on this list: it is read as text and downgraded if
 * the bytes disagree, because most unfamiliar extensions in a repository are
 * somebody's config file. */
export const BINARY_EXTENSIONS: ReadonlySet<string> = new Set([
  "zip", "gz", "tgz", "bz2", "xz", "zst", "7z", "rar", "tar", "jar", "war",
  "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "key", "numbers", "pages",
  "so", "dylib", "dll", "a", "o", "obj", "exe", "bin", "wasm", "node", "rlib", "pdb",
  "woff", "woff2", "ttf", "otf", "eot",
  "mp3", "mp4", "m4a", "wav", "aiff", "flac", "ogg", "webm", "mov", "avi", "mkv",
  "db", "sqlite", "sqlite3", "rdb", "pack", "idx", "class", "pyc", "pyo",
  "psd", "sketch", "fig", "ai", "heic", "tiff", "tif", "dmg", "iso", "img",
]);

/** What a file name says the file is. */
export function kindOfName(name: string): NamedKind {
  const extension = extensionOf(name);

  if (extension === "svg") {
    return { viewer: "svg", label: "SVG", language: languageFor(name), mime: "image/svg+xml" };
  }

  const mime = IMAGE_TYPES.get(extension);
  if (mime !== undefined) {
    return { viewer: "image", label: extension.toUpperCase(), language: null, mime };
  }

  if (BINARY_EXTENSIONS.has(extension)) {
    return { viewer: "binary", label: extension === "" ? "Binary" : extension.toUpperCase(), language: null, mime: null };
  }

  const language = languageFor(name);
  // Text with no language behind it: read, shown, nothing claimed about it.
  if (language === null) return { viewer: "code", label: "Text", language: PLAIN_TEXT, mime: null };

  if (language.id === "markdown") {
    return { viewer: "markdown", label: language.label, language, mime: null };
  }
  if (language.id === "html") {
    return { viewer: "html", label: language.label, language, mime: "text/html" };
  }
  return { viewer: "code", label: language.label, language, mime: null };
}
