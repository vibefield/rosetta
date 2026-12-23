// The file viewer as a host with no room around it mounts it: the dialog from
// the package's root, the package's one sheet, and files of the host's own,
// each opened before its size is known.
import { useState } from "react";
import { createRoot } from "react-dom/client";
import { flushSync } from "react-dom";
import { FileViewerDialog } from "@vibefield/rosetta-room";
import "../renderer/src/styles/tokens.css";
import "@vibefield/rosetta-room/styles/room.css";

// A skill as they are written: what it is and when to use it stand between two rules, a sentence to a line.
const skill = `---
name: notes
description: Write the notes of a release. Use when a version is cut, to say what changed, what it asks of a reader and why.
---

# Notes

- Keep them short.
  - One line each.

1. What changed.
`;
const texts = { "SKILL.md": skill, "empty.md": "", "long.md": "x".repeat(2 * 1024 * 1024 + 1) };
const source = {
  async read({ name }) {
    if (name === "slow.md") return new Promise(() => {});
    if (!(name in texts)) throw new Error("This file isn't there any more.");
    return new TextEncoder().encode(texts[name]);
  },
};

const copies = { host: [], page: [] };
const given = { copyText: async (text) => { copies.host.push(text); }, portalContainer: document.getElementById("layer") };
// The page's own clipboard, kept away from the system's.
Object.defineProperty(navigator, "clipboard", { value: { writeText: async (text) => { copies.page.push(text); } } });

function Host() {
  const [handle, setHandle] = useState(null);
  const [ours, setOurs] = useState(given);
  window.host = { copies, givesNothing: () => flushSync(() => setOurs({})) };
  return <main>
    {[...Object.keys(texts), "slow.md", "gone.md"].map(name => <button key={name} type="button" data-file={name}
      onClick={() => setHandle({ key: name, name, path: `/Users/demo/.claude/skills/notes/${name}`, size: -1 })}>{name}</button>)}
    <FileViewerDialog handle={handle} source={source} tint={null} homeDirectory="/Users/demo"
      openInBrowser={null} onClose={() => setHandle(null)} {...ours} />
  </main>;
}
createRoot(document.getElementById("root")).render(<Host />);
