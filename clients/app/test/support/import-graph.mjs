// The static import graph of the room's sources, for a test that holds a part
// or an entry apart from what it must never load.
//
// - Relative specifiers resolve as `resolve-ts.mjs` resolves them when a test
//   loads the sources: a specifier that names its own file is that file;
//   otherwise the extensions the room's sources use are tried in its order.
// - A package specifier is recorded by name and not followed.
// - An import of types alone (`import type …`, `export type … from`) is no
//   edge: it is erased. `import { type A } from` IS an edge: under the room's
//   `verbatimModuleSyntax` it is emitted as `import {} from`, which loads the
//   module.
// - A dynamic `import()` is no edge: it is what a part uses to load something
//   heavy only when asked.
// - A stylesheet or a JSON file is a leaf; what a stylesheet imports is not read.
import { readFileSync, statSync } from "node:fs";
import path from "node:path";
import ts from "typescript";

const CANDIDATES = [".ts", ".tsx", "/index.ts"];
const NAMED = /\.(?:[cm]?[jt]sx?|json|css)$/;
const SCRIPT = /\.(?:[cm]?[jt]sx?)$/;

function isFile(candidate) {
  try {
    return statSync(candidate).isFile();
  } catch {
    return false;
  }
}

/** The file a relative specifier names, from the file that imports it. */
export function resolveRelative(from, specifier) {
  const direct = path.resolve(path.dirname(from), specifier);
  if (NAMED.test(specifier) && !specifier.endsWith(".js")) {
    if (isFile(direct)) return direct;
    throw new Error(`${from}: no file at ${specifier}`);
  }
  if (isFile(direct)) return direct;
  const base = specifier.endsWith(".js") ? direct.slice(0, -3) : direct;
  for (const suffix of CANDIDATES) {
    if (isFile(`${base}${suffix}`)) return `${base}${suffix}`;
  }
  throw new Error(`${from}: cannot resolve ${specifier}`);
}

/** The specifiers one source file imports statically, in source order. */
export function staticSpecifiers(file) {
  const kind = file.endsWith(".tsx") || file.endsWith(".jsx") ? ts.ScriptKind.TSX : ts.ScriptKind.TS;
  const source = ts.createSourceFile(file, readFileSync(file, "utf8"), ts.ScriptTarget.Latest, false, kind);
  const specifiers = [];
  for (const statement of source.statements) {
    if (ts.isImportDeclaration(statement)) {
      if (statement.importClause?.isTypeOnly) continue;
      specifiers.push(statement.moduleSpecifier.text);
    } else if (ts.isExportDeclaration(statement) && statement.moduleSpecifier !== undefined) {
      if (statement.isTypeOnly) continue;
      specifiers.push(statement.moduleSpecifier.text);
    }
  }
  return specifiers;
}

/**
 * Walk the static graph from `entries` (absolute paths).
 *
 * `files` is every file reached, the entries included; `packages` every
 * package specifier imported on the way. `chain(node)` names how a file or a
 * package was first reached, entry first, for a failure's message.
 */
export function importGraph(entries) {
  const reachedFrom = new Map();
  const packages = new Map();
  const queue = [];
  for (const entry of entries) {
    const file = path.resolve(entry);
    if (!reachedFrom.has(file)) {
      reachedFrom.set(file, null);
      queue.push(file);
    }
  }
  for (let at = 0; at < queue.length; at += 1) {
    const file = queue[at];
    if (!SCRIPT.test(file)) continue;
    for (const specifier of staticSpecifiers(file)) {
      if (/^\.{1,2}\//.test(specifier)) {
        const target = resolveRelative(file, specifier);
        if (!reachedFrom.has(target)) {
          reachedFrom.set(target, file);
          queue.push(target);
        }
      } else if (!packages.has(specifier)) {
        packages.set(specifier, file);
      }
    }
  }
  function chain(node) {
    const steps = [];
    let file = packages.has(node) ? packages.get(node) : node;
    if (packages.has(node)) steps.push(node);
    while (file !== null && file !== undefined) {
      steps.push(file);
      file = reachedFrom.get(file);
    }
    return steps.reverse();
  }
  return { files: [...reachedFrom.keys()], packages: [...packages.keys()], chain };
}
