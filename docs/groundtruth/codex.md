# Codex — Ground Truth Reference: turns, names and the state database

A reference to what rosetta reads from Codex to tell its turns apart and to take
in chosen threads (2026-11-28). It is not the whole layout: the canonical
ground truth is `groundtruth/codex/groundtruth.json` (rebuilt from
`groundtruth/codex/sources/`, never edited by hand) with its layout
`groundtruth/codex/layout.toml`, and the parser is `crates/adapters/codex`.
Where this page and the canonical file differ, the canonical file wins.

## 1. Data root and the files read

`~/.codex`, relocatable via `CODEX_HOME`. The streams this page concerns
(`layout.toml`):

- **Rollouts**, one thread's complete event stream, in four physical forms of
  one logical transcript: `sessions/YYYY/MM/DD/rollout-*.jsonl`, the same with
  `.jsonl.zst`, and `archived_sessions/rollout-*.jsonl` and `.jsonl.zst`. Plain
  wins when both exist; zstd offsets are decoded bytes; a move into the archive
  keeps the logical identity, so a rollout's cursor path stays stable across
  compression, archive moves and reverts.
- **The state database**, `state_*.sqlite*`: the `threads` table (a thread's
  row, its parent, its working folder) and, in the releases that record it,
  `thread_spawn_edges` (which thread spawned which).

## 2. Turns

Codex opens each turn with `event_msg/task_started {turn_id}`, repeats the id
on the turn's `turn_context`, and closes it with `event_msg/task_complete
{turn_id}` or, when the turn was cut short, `event_msg/turn_aborted {reason}`
(the `event-msg` facet of the `rollout` stream). rosetta reads them
(`crates/adapters/codex/src/turns.rs`):

- While a turn is open, every row a record projects joins it: the person's
  prompt opens it as group `{id: <its own item id>, kind: human_turn}`, and
  every other row is `{id: <turn_id>, kind: agent_cycle}`. A row projected
  before any turn id keeps a group of its own.
- `task_complete` ends the turn **finished**; `turn_aborted` ends it
  **stopped**, with no reason when Codex says `interrupted` (a person's stop),
  else with the reason Codex gave, bounded to 512 bytes. Each is one canonical
  `turn_ended` notice row, keyed by the turn's id, after the turn's last row.
- Codex writes no record of a failed turn that rosetta has evidence for, so no
  Codex turn reads `failed`.

The normalizer is at 23 for this, so a daemon's first start at that version
reads every Codex rollout again, once.

## 3. Names, and a take-in of chosen threads

A store that takes in chosen Codex threads finds and reads them without
opening any other thread:

- **Rollouts by name.** `named_path` answers the same name for a rollout's
  logical path and for each of its four physical forms, so a recheck and a
  later stage ask by the rostered path and a thread's rollouts are found in
  every form.
- **The state database in place.** A thread's row, its children and its
  working folder are read from the state database in place, by statements bound
  to the chosen ids (`crates/adapters/codex/src/state_db.rs`): no copy. Children
  are the spawn edges Codex recorded and the parent a subagent's `source` names.
  A take-in by project applies through the threads' folder column.
- **Judged on the root.** A child is judged on its root by the rows: the state
  database's parent, or the parent a rollout's opening record names.

Limits, accepted for now:

- A thread a spawn edge records under a chosen thread, while its own row and
  rollout name no parent, is read for its name check and then left out. A whole
  read keeps it as a root.
- A guardian review is linked to its parent only by its rollout's opening
  record. One that no spawn edge records is not reached from its parent's id, so
  a take-in of the parent does not bring the review's usage.
- The children statement's `source` half reads every thread's id and source: no
  index serves a JSON path.

## 4. A restart

A Codex session is read at a warm restart once its folder has been looked over
by the inventory; the early read of the newest plain transcripts is for agents
that keep a session as one plain file. Measured on 30,000 synthetic rollouts
(2026-11-28, one release run): a reply appended while the daemon was down was
readable 7,478.8 ms after the restart's ready line (`docs/ARCHITECTURE.md`, the
live budgets: a `figure`, judged by no budget).
