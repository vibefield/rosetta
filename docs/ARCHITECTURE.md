# Rosetta Architecture

Rosetta is a multi-agent data ingestion engine, the ground-up rewrite of `p008/spaghetti`.
It has exactly three jobs, in priority order of its consumers:

1. **Search** — full-text search over agent transcript content.
2. **Observe** — full agent metadata + transcripts with live updates, for the agent-view app.
3. **Monitor** — live distilled metric feeds (token activity, tool usage, lifecycle) for
   runtime monitors like `p008/chopsticks`.

The production runtime is Rust end to end; development-time evidence tooling is
standard-library Python. Speed is a feature: cold backfill of a full `~/.claude` in
seconds, file-change → consumer latency in the low tens of milliseconds.

Session recency is `SessionRow.activity`, a nullable projection of recorded
conversation time. User, agent, reasoning, summary, collaboration and tool rows
contribute timestamps; notices, metadata refreshes and standalone usage accounting
do not. Native tool lifecycle timestamps and matched update records contribute to
the resolved tool row. First/last bounds live on message rows so replacing a source
removes its old activity; normal affected-source replay also repairs cross-source
tool joins. Indexed min/max reads include descendants along `parent_session_id`,
and metadata notifications refresh both current and former ancestors when parentage
changes. Old metadata frames cannot assert activity: existing archives recover it
through the same validated raw-ledger rebuild as the rest of the projection.
`started_at`/`updated_at` retain source metadata semantics, while `stream_state`
describes indexing completeness and never asserts that an agent is running.
Archived task/workflow states are likewise last-recorded facts: missing completion
evidence never starts a wall-clock duration or an indefinite activity animation.

The History room's navigation order is separate client-side memory (2026-10-02).
Initial discovery sorts by recorded activity. One import-time exception (decision
D1, 2026-11-03): while the room bootstraps (no canonical readiness yet, or the
ingest not live), projects no recorded activity ranks yet follow the ranked ones
by their newest root's `updated_at` descending, then id, instead of by id alone;
ranked projects keep activity order, and activity-then-id order returns at
publication. Spend ranks load only after publication, so the token sort is
disabled meanwhile (“Spend ranks arrive after the import”). Subsequently, a
fresh conversation event promotes a session only after at least five minutes of
recorded quiet;
continuing output updates its row in place, and quiet expiry itself moves nothing.
A project promotes only after its whole root-session set has been quiet. Coalesced
root progress is folded chronologically, so a sibling's continued activity prevents
a project promotion. Snapshot replacements, reconnects, metadata-only changes,
stale imports, and source retractions never manufacture a new activity period.
The SDK labels metadata callbacks as snapshots or mutations; the renderer carries
a snapshot version across batched callbacks. This adds no wire or stored fields.
Calendar-day grouping still follows recorded activity, including midnight, with
stable ranks inside each day. Pointer interaction, keyboard focus, and browsing
below the top hold list positions, new insertions, and day membership together;
row values continue updating. A deferred group whose dates changed says “Activity
updated” until reconciliation; import-only changes never do. “Show recent
activity” applies pending geometry and returns to the top without changing
selection. Authoritative removals retain a surviving visible scroll anchor.
During a cold import (2026-11-02), sessions the import has not reached (`Pending`)
are drawn in two groups with no date head, each ordered by `updated_at`
descending, then id, since no recorded activity can rank or date them yet
(decision D1, 2026-11-03): “Still importing · N” on top holds those whose
`updated_at` is newer than every readable row's (all of them while none is
readable), and “Not imported yet · N” at the foot holds the rest, so a flip
moves a top row a short way into its day; a metadata-only placeholder (Pending,
no cwd, title, summary or delegation, and with children) is left out of both and
reads “Transcript not available”
(`clients/room/src/lib/import-state.ts`). A Pending row is no §2.5 state while the
import runs (2026-11-03): a hollow neutral dot, no shimmer, “not imported yet” in
its time slot and “—” for its span; orange stays for real trouble, and a Streaming
row keeps its orange dot, shimmer and recorded time. A held list's pill counts
the imported arrivals (“N conversations imported — show”) and says “older” only
when every one lands below the reader's anchor; its live region announces a
count-free sentence (“Newly imported conversations are available in sessions.”),
so only the button carries the count. A held not-imported group whose rows were
imported heads itself “N conversations imported”, and held projects the import
reordered say “Projects reordered by the import · show”. The activity-order and
subscription recovery unit tests run in CI; `pnpm test:list-order` exercises production hooks, lists,
focus, scroll, themes, and reduced motion against synthetic data in Electron.
`test:cold-import` (2026-11-03, CI at scale 0.25) steps the app, its RosettaClient
and the whole room through a seeded, step-driven cold import of the MacBook trace's
shape, fresh, resumed, and with one runtime admitted whole
(`clients/room/src/fixtures/cold-import.ts`), and pins what
the room does today — project order, the foot group, holds and pills, faces by
course, counts, search and chart copy, the end transition — each assertion naming
the UX item that flips it, an I1 honesty rule that holds forever, or `unplanned`; a
UX commit flips its own assertions in the same commit, and the test asserts no
timing.

> **Implementation checkpoint (2026-08-31).** Nine ground-truth/runtime-adapter packs are
> registered. The generic runtime handles adapter-selected JSONL, bounded document snapshots,
> and SQLite snapshots; virtual membership/deletion, generation reconciliation, deterministic
> checkpoints, polling/audits, and the checksummed raw ledger are implemented. Replacement
> generations and late tool/usage relations stage only in process RAM. A process exit leaves the
> prior projection active and reconstructs the lost accumulator by raw-ledger replay; no normalized
> operation or reconciliation payload is serialized into SQLite. Unknown projection schemas fail
> closed and are replaced only by an explicit rebuild. When a new version admits native metadata
> that an older ledger never captured, one fresh source ingest is required before future ledger-only
> rebuilds become complete again.
>
> Projection schema 14 keeps the one canonical SQLite projection separate from a disposable SQLite
> FTS5 sidecar. `projection_state`, the coalesced `search_dirty` repair set, and their asynchronous
> worker landed together. Full generations publish through an atomic `CURRENT` manifest; epoch,
> revision, acknowledgement, corruption, and crash tests prevent cross-generation results.
> Canonical lists/timelines remain available while search is building. Tantivy 0.26.1 remains an
> optional benchmark-only alternative; SQLite remains the canonical transactional store.
> Verified inline images are immutable, content-addressed members of that canonical projection.
> SQLite carries relocatable service URLs, not Base64; the lossless ledger remains the replay
> source.
>
> **Transcript work-index checkpoint (2026-09-03).** Schema 14 records only source-proven task
> start/terminal transitions and adds a partial `(session_id, ordinal)` index containing only task,
> plan, and artifact messages.
> The Rust `timeline_meta` read composes the complete task board, unique Workflow-run summaries
> with exact current and journaled worker-session references,
> latest openable plans, and deduplicated openable artifacts from those canonical facts in one
> session-scoped boundary. Resumed Workflow attempts collapse to their canonical run id and retain
> the newest attempt as a transcript anchor; the rich run document is not copied into this index.
> The protocol-v14 initial timeline snapshot carries that metadata beside the recent message window;
> relevant commits coalesce to one replacement `timeline_meta_snapshot`. Plan/file bodies remain
> lazy, and an exact session-scoped timeline-row read lands old tasks or Workflow attempts without
> paging through the intervening transcript. This is a read model only: no second
> task/workflow/plan/artifact
> representation is persisted, and the existing messages remain the transcript record.
>
> **Known task-namespace defect (2026-09-04).** Claude's `TaskCreate`, `TaskUpdate`,
> `TaskList`, and `TaskGet` describe shared work items, but `TaskOutput` and `TaskStop`
> address heterogeneous background execution handles. An execution may be a local
> subagent, an in-process Agent Team teammate, or a background shell; it is not thereby
> a task-board item or a workflow. The current Claude adapter classifies the latter two
> tools as `ToolAction::Task`, and the `timeline_meta` query consequently admits stop
> handles as empty task rows. The required boundary is fail-closed: only an explicit
> work-item payload or an existing canonical task row may enter `timeline_meta.tasks`.
> Execution output/stop belongs to process, delegation, or team lifecycle (or bounded
> unknown when its kind is unproven), and cannot synthesize task status or timing. A
> session containing only execution-control events has no Tasks launcher or Tasks tab.
> Session ownership is closed during bounded metadata admission: one normalized primary cwd and
> one optional local-checkout project link per session. Schema 13 uses folder identity by default,
> closes native checkout-group/session-owner hints, and merges only linked worktrees. The stream
> phase cannot manufacture projects or reassign ownership; schema 12 removed the former
> `workspace_obs` relation and `project_assigned_at` arbitration column.
>
> **Fresh-serve checkpoint (2026-08-31; streamed apply 2026-09-27).** The normal first-run app
> path uses the fast parallel cold topology without giving up immediate or progressive reads. The
> listener binds before discovery. Metadata is planned off the writer thread, up to three runtimes
> at a time in registry order (2026-09-27). The writer commits each runtime's bounded source-free
> metadata to a named, shared-memory SQLite database carrying the exact canonical schema, strictly
> in registry order whatever order the plans finish in (runtimes share project rows), and drains it
> into the Hub; projects and top-level sessions therefore appear adapter by adapter. A runtime's
> producer starts the moment its own metadata is public, so Claude Code (second in the registry)
> captures while later runtimes are still skimming. `milestone: metadata-ready` still marks the
> moment every runtime's metadata is public; early runtimes may already be streaming by then, and
> the status phase stays `backfilling` for them (it parks at `metadata_ready` only when nothing
> streams, as in metadata-audit mode). The first runtime that cannot be planned, in registry
> order, fails the start. Adapters capture,
> ledger, and normalize concurrently, each through its own private RAM planner (the cursor CAS
> chain, generations, and restart detection are unchanged; every roster source's cursor is created
> before the walk, in path order in one planner transaction, so its cursor id and its ledger file
> id are its *path rank* whatever order the walk then takes). Nothing is retained per runtime until
> its capture ends: a producer walks its roster and hands each source to the
> sole canonical writer as a *closed source* — terminal generation, final checkpoint, contiguous
> validated ops — as soon as nothing can supersede it. A runtime admitted whole walks in
> source-path order. A root-tree runtime (Claude Code and Codex declare
> `ColdAdmission::RootTree` through `AgentAdapter::cold_admission`; R1, 2026-11-02) walks newest
> root trees first (`rosetta_pipeline::closed::walk_order`). A *root tree* is one connected
> component of the runtime's metadata links — a session's parent, its root where that differs
> from itself, and a ledger-only source's `tree_parent` — found by union-find and named by its
> smallest session id (`closed/trees.rs`); a Codex `root_session_id` is the immediate parent, so
> grouping by the raw root would split a family. The walk takes span `P` first, serially and
> whole: the members of a physical file several trees read (a Codex `state_N.sqlite`), by physical
> path. Then come lane `S`, every tree whose largest own source is at most 64 MiB, and one big
> lane `B` for the rest (`BIG_LANES = 1`), sizes measured as `read_len` (the skim's cut, else the
> census size). Each lane holds whole trees by recency key `k` (the newest skim mtime over the
> tree's own sources) descending, then tree id, each tree's sources in path order; the serial
> driver walks `P`, then every lane's trees merged by the same key. A plan that cannot hoist a
> shared member (one whose records can emit canonical operations) or cannot place a source in a tree walks
> paths instead, and a truncated discovery or metadata walk falls back to runtime admission
> before the producer starts. Only a transcript whose session still has an
> uncaptured transcript, or a pending sibling heal after a restart, is held; the heal runs as soon
> as the restarted session's last transcript is captured, so the writer sees exactly one terminal
> generation per source, and each session's sources in path order (they are path-ordered members
> of one tree in its lane): the order every order-sensitive per-session upsert assumes. The only
> state shared across trees — usage ownership (§4.1.3) and the drift sample (§3.4) — converges in
> any order. Every
> pass of the walk is a *private build* pass (`IngestOptions::private_build`, 2026-09-28): nothing
> of the source is public yet and publication needs it at a terminal generation, so a generation
> ends wherever the file stops it, by the end-of-file rules — which decide activation and the
> seal, for a replacement generation too. A transcript caught mid-append (its file ends inside a
> record its writer has not finished) ends at its last complete record, the checkpoint keeping
> the unfinished suffix as ordinary append growth for the live runner. A source that vanishes,
> keeps changing under every retry, or fails a read, after part of a generation was read ends that
> generation at the last record read; one that cannot be read at all closes *skipped* — the writer applies
> nothing for it and its cursor keeps the fresh checkpoint, from which the live runner reads it if
> it returns — and a heal that cannot read its sibling again keeps the generation the sibling was
> held with. An unclean generation activates its parseable rows, a JSONL replacement and any
> snapshot or document generation included. Each such source holds its session `Streaming`, as a
> live pass leaves it. Live and disk-cold passes keep their rules: a mid-append or cut-short
> generation stays staged until a read completes it, and an unclean replacement abandons so the
> published generation survives.
>
> A root-tree runtime's fresh JSONL passes are also *bounded at the metadata cut* (R1,
> 2026-11-02; `IngestOptions::cut_bounded`, set by `closed_pass_options` whenever the runtime has
> trees): each transcript is read only up to `SessionFile::cut_len`, the skim's own fstat length
> (`Tailer::read_cut`). The checkpoint's observed length is the cut, so growth past it is ordinary
> append growth: the pass seals its generation at the cut, and after publication the live runner
> appends the rest to that same generation, each record in the raw ledger exactly once. The cut
> holds on `Initial`, `Continued` and `ForcedReplay` reads — a sibling heal stays capped, even of a
> file replaced after its own pass, and an atomic rewrite between the skim and capture reads as
> `Initial` up to the old cut — and is dropped for the rest of the pass on `Truncated`,
> `IdentityChanged` or `PrefixMismatch`, so a rewrite reads to its new end. A cut inside a record
> pauses the pass (`Streaming`); since the skim's identity fallback can name a session from bytes
> past the cut, a cut before any complete record pauses too, and the session publishes `Streaming`
> with no rows for catch-up to complete. "Complete as of the metadata cut" therefore holds only
> for these passes. Document members (of them only Claude Code workflow-run documents frame
> records, so only they can project content newer than the cut), SQLite snapshot members,
> rewrites, every runtime-admission adapter, the kill switch and a fallen-back runtime, live
> passes, resumed builds and finite `ingest` read to their capture-time end. The pool's
> remaining-bytes estimate uses the same `read_len` (the cut, else the census size).
>
> **Fresh-start tolerance (2026-09-28).** Publication stays runtime-granular for runtime-admission
> adapters, and root-tree adapters publish per closure-proven tree (R1, below), but a fresh or
> resumed start no longer refuses a runtime for per-file imperfections the live path already
> absorbs: a file that vanished during metadata; a file that cannot be read (below); a transcript
> no skim identifies — counted *unfinished* instead when no delimiter ends its first record yet,
> which makes it not yet a session — a source missing or unstable at capture; and malformed
> records. Withheld files wait
> for the live runner's first-sighting or movement admission; sessions whose sources were cut
> short or unclean publish `Streaming`. A runtime that tolerated anything prints one line,
> `<kind>: tolerated per-file imperfections (vanished=…, unreadable=…, unfinished=…,
> unidentified=…, missing=…, unstable=…, hard_errors=…, incomplete=…)`, and the profile counts
> files vanished during metadata, unreadable (in each phase), unidentified, unfinished, missing at
> capture, and unstable under every retry.
> Recovery also tolerates normalization errors already present in the staged raw ledger,
> reports their count separately from source catch-up, and preserves their raw records and
> Streaming readiness. The daemon regression exercises a malformed sealed record through
> resume and canonical publication, not only a malformed suffix first read during catch-up.
> An interrupted source the resumed roster no longer holds — its file vanished while no daemon
> ran, or its first record no longer identifies a session (unidentified or unfinished) — no longer
> refuses either (2026-11-01). It closes the way a fresh build closes a file it loses mid-read:
> `activate_stopped_source` replays exactly that generation's staged frames (segment-index
> scoped), appends its seal to the staged ledger (clean or not, as it normalized), and activates it
> at the generation it was captured under; it counts as `missing=` in that runtime's tolerated
> line and in the profile, and its session publishes `Streaming` with the rows that were read. The
> seal is what keeps those rows through a rebuild, which leaves a source without one out: with it
> a rebuild projects the same rows, reading that session `Indexed` when
> the prefix was clean, exactly as after a fresh build's cut-short source. The live runner admits
> the file if it returns. One whose identity changed still refuses.
> A start still refuses what no later read can repair: a truncated discovery or metadata walk
> (the file cap), a checkpoint conflict, a record past the raw frame limit (§3.5), a root-tree
> source that names a session of another lane's tree or of a tree already closed (below), and what
> only a bug or corruption leaves — a closed source with a gap in its operation sequence, an
> undecodable final checkpoint, or no terminal generation. Finite `ingest`, `watch` and the
> disk-progressive engine keep the strict gate that refuses every shortfall.
>
> **Unreadable files (2026-12-25).** A file that is there and cannot be read (no permission, a bad
> sector, a stale network handle, another process's lock on Windows) costs a pass that file only,
> in every mode and in both phases. `CaptureError::unreadable_source` decides which errors those
> are, from a closed list of the system's answers about one file, and only for a read of the
> agent's own file. Everything else fails the pass as before: a limit of the process or the machine
> (open files, memory, space), a refused configuration or checkpoint, a failure on the ledger, and
> one on our own temporary copy (`CaptureError::Scratch`). SQLite does not say which file failed or
> why, so when it cannot open or read a database the capture layer reads the database, its `-wal`,
> `-shm` and `-journal` itself, and a system error one of those reads gives makes the database
> unreadable. So do two more cases, in which every file reads and SQLite would have to write. One
> is a database in WAL mode with no `-wal` or no `-shm` beside it, in a folder this process may not
> write: SQLite has to create the missing file, and the system is asked whether the folder refuses.
> The other is a rollback journal that holds a change nobody finished, as a writer that was killed
> leaves it: SQLite has to take the change back first, which the agent does when it next opens the
> database. Any other failure of SQLite still fails the pass, a corrupt database's included.
>
> Nothing already projected is lost: no cursor passes unread bytes, and no generation is replaced or
> abandoned for a failed read. A first generation a read cuts short activates every whole record
> before the failure, in a live pass as in a private build: left staged, every later pass would read
> it from byte zero and ledger it again (as happens to one that holds a record over the projection
> limit, which can never activate). A replacement generation does stay staged, because what it would
> replace is whole, so from its second try on the file is read to its end once before any record of
> it is ledgered: a bad sector adds the records before it to the ledger once, not at every try. An
> indexed session whose file turns unreadable keeps its rows, and its state changes only when a
> stream pass meets the failure. That is the case of a transcript that grows and turns unreadable
> under a running daemon: its session is `Streaming` until the file is read, whatever the store
> leaves out. When a restart finds the file already unreadable the session stays `Indexed`, and so
> do the sessions of a database or a document at any time, because the inventory that would list
> them for a stream pass fails first. On a resume, an interrupted source whose file cannot be read,
> or whose session waits for such a file (below), closes at its staged prefix, like one whose file
> is gone (one the store leaves out by now is dropped as ever, and the parent its replayed row names
> is enough to say so, even when no file of that parent is left), and a sealed one keeps its
> replayed generation; nothing binds that generation to the file any more, so once the file opens it
> is read whole again, and the ledger holds its records twice (as after a `rebuild`).
>
> A transcript no inventory could read still says something by its name. When the session it names
> is known from another source (a sidecar, a state database) or stands unfinished in the store (a
> resumed build replayed its row), the transcript is rostered, and the session is held `Streaming`,
> never published `Indexed` without its messages. A name is a guess, though, and what was read is
> not: a transcript already read as another session's stays that session's (a fork's own part of a
> subagent has the name of the subagent it continues). When no record of a transcript was ever read
> and it is deleted, or an inventory can read it and finds no record yet or another session's, the
> session its name gives waits for nothing more, and from the next start on, at the latest, is as it
> would be had the file always been so. By its name a Codex rollout is also a branch of its thread:
> where no readable state database says which branch stands, the one that can be read is not taken
> for the thread while another cannot. Nor does the only one left replace what the thread shows
> while a file that may name the branch (a state database) cannot be read: unless it holds the last
> bytes that were read where they were, the rows stay and the thread is `Streaming`, because the
> branch they came from may be the one that was selected and is gone. After a `rebuild` or a resume
> no such bytes are known of any thread, so there the only one left is taken: one shut database
> would otherwise hold back everything its threads are written. A thread that shows nothing takes
> the branch there is. A database that adds to a readable transcript (Antigravity's request usage)
> is not rostered so: its session is `Indexed`, and the usage arrives when the database is read.
> Nobody knows what an unread transcript continues, so its plan (`InputSource::into_unread`)
> captures nothing, not even after the file opens: a new inventory plans it first. A base transcript
> that cannot be read is kept like any unreadable file, and once it opens an inventory composes the
> histories that continue it.
>
> Where some folders or sessions are left out, by `exclude_cwds` or by a selection, whose a session
> is decides whether it may be captured at all, and what is captured into the ledger cannot be taken
> back. So under any such policy the sessions an unreadable file may speak for wait, with everything
> that hangs under them: the session its name gives and a fork's own part of it, or, for a file
> whose name gives none (a shared state database), every session of the runtime. What hangs under a
> session is told by the parents the pass read and, where a path names the session that was read
> from it, by the tree the path lies in, since the only file that names a parent may be the one that
> is shut. A folder recorded elsewhere does not settle it, because a parent that is left out takes
> its children along and the file may be the one that names the parent. Their rows and ledger
> entries stay as they are. `AgentAdapter::tells_ownership` names the streams that never give a
> folder, a parent or a root, and for which nobody waits: Grok's updates, Claude Code's workflow
> journals and snapshots, Antigravity's transcripts and conversation stores, Copilot's usage store.
> The start says how many sessions wait, and the inventory that follows once the file can be read
> takes them in. The first tail of a warm start, which precedes any inventory, reads under such a
> policy no session without a recorded folder, and none whose own transcript is a stream that never
> tells an owner: the row may date from a time when the file that does could not be read, or was not
> written yet.
>
> Such files are counted apart from vanished ones (`files_unreadable` on both reports, distinct
> files as `unreadable=` in the tolerated and warm-inventory lines, `filesUnreadable` in the JSON
> events), and the first five of a pass are named on stderr with the system's error, once until the
> file has been read again. The strict gate refuses with `<runtime> could not read N files`, after
> every other source was read.
>
> The live runner keeps the files it could not read and tries each again when it moves or is gone,
> on a hint, and at the next start. A file made readable moves neither its size nor its modification
> time, only its inode change time, which no poll compares. A working watcher reports that change as
> a hint, so the file is read at once; where the hint is lost, each poll reads one byte of the files
> that did not give their first byte, and nominates the ones that now do, so it is read within one
> poll interval. A poll also asks whether each kept file is still a file there, because no walk
> names one that was deleted or moved, nor a folder or a link in its place, and nobody waits for
> that one any longer. While a folder or a link stands there nothing more is tried, and a file that
> comes back is tried at once. What the roster reads of a file that opened or went is streamed;
> where sessions wait for it, or no plan of the roster reads it (a transcript that others continue,
> whose own thread is on another branch), an inventory follows. A file that opens and cannot be read
> all the same (a bad sector further in, a database whose folder refuses SQLite's log) is not
> probed: beside those occasions it is tried again every 20 polls (ten minutes), and there each of
> those tries is an inventory. Only a pass that read such a file to its end ends its tries. One of a
> transcript that continues it reads no further than its cut, and where sessions wait for the file
> only an inventory brings them back. While a file stays shut, a write to it or to the log beside it
> when it is a database asks for no inventory, and neither does one to a transcript that was read as
> a session's that waits, or beside it as another rollout of its thread is. That goes by what was
> read and not by the name alone: a fork's own part of a subagent does not wait because the subagent
> does. A sidecar, a document or a database asks as ever: what is written there may be about another
> session, or say that this one waits for nothing. The rotating audit passes over a file held here,
> or it would hold the rotation; one that only the audit's full read failed on is audited again
> after 20 polls. `serve --stop-after-meta` streams nothing and so has no strict gate: it names the
> files on stderr and serves the metadata it could read. An unreadable directory that a stream can
> claim is none of this: it still fails its walk, because nobody can say which files are missing.
>
> The producers do not read their own files (2026-09-27): every runtime registers its fresh JSONL
> sources with one process-wide *capture pool* — one worker per core but one by default
> (`--capture-workers N`; `0` restores the walk in which each producer reads its runtime's files in
> turn) — whose workers
> step each source's pass a tail batch at a time (read, normalize, checkpoint, and the batch's
> finished ledger frames under its roster key) ahead of its producer. The producer becomes the
> runtime's *sequencer*, the only code that touches its planner and ledger. For a runtime admitted
> whole it commits that output strictly in path order, so the ledger bytes, the planner's CAS chain
> and every closed source are the serial walk's for any worker count or schedule, and an
> interrupted build leaves the serial walk's prefix. A root-tree runtime registers each lane that
> has pool units as its own pool runtime, and its sequencer merges lanes
> (`rosetta_pipeline::closed::walk`): after span `P`, it retries every held emission, takes the
> ready lane with the lowest global index — a lane whose next item is sequencer-local is always
> ready, a pool lane when its head has output queued — processes exactly one event of it (ledger
> frames first, keyed per file id, then the planner), charges the event's counters to that unit's
> own report, and closes a finished unit from that report alone, draining only its own cursor's
> planned batches. Its physical ledger frame order and message rowids may therefore differ
> between runs (decision U-2, 2026-11-02). On any walk, as already at 3ca7410, so may which
> runtime's block of cursor ids comes first: it follows which runtime checkpoints first. These do
> not: per-source ledger content (`sourceSetDigest`), cursor ids within each runtime and ledger
> file ids (path rank), the logical projection, ranked
> search, the walk digest for a given snapshot and flag set, and whether the build publishes or
> refuses. `--experiment-cold-admission runtime` reproduces the path walk byte for byte. Look-ahead
> is bounded in bytes of queued output: 512 MiB across all runtimes (`--capture-lookahead`), a
> per-runtime share of it, and 64 MiB for the source a sequencer commits next, which workers
> always serve first; work over its bound parks instead of blocking a worker. A look-ahead step
> still running counts against those bounds by the payload it may still read (at most one 32 MiB
> batch), so workers that start steps together no longer overshoot them by a batch each, which
> on a big-tree lane, where every source is large, they otherwise did (2026-11-02). A root-tree
> runtime's lane `S` (and span `P`, when it has pool units) is `Reserved`: a fixed slice of
> `min(floor, G/8)` (64 MiB by default) while it has steps left, so big-lane overshoot cannot
> starve it; every other pool runtime shares what the slices leave. Head grants are fair: among
> runnable heads, the lane granted a head step least recently goes first (`capture/pool.rs`).
> Snapshot and document groups, sibling heals and non-fresh cursors stay on the
> sequencer at their position in their span. The 2026-09-27 sweep on the frozen snapshot (23 runs,
> M1 Max, 10 cores, host load 40–270, snapshot and ledger on one USB SSD), fitted against host load:
> canonical readiness about 131 s / 195 s serial against 102 s / 170 s pooled at load 100 / 200,
> Claude Code's capture 96 s / 137 s against 63 s / 81 s, at equal CPU and 0.3–0.7 GiB more peak
> footprint. Four to ten workers were not separable within the noise; eight and ten did slightly
> better. Past about four workers that setup turned disk-bound (the one USB SSD carries the
> snapshot and the ledger) and then writer-bound: at 8–10 workers the Codex producer waited up to
> 40 s for the writer's in-flight budget while the writer applied and admitted Claude Code, and the
> pool's workers parked. In that sweep the sole canonical writer was the next wall; the preparer
> below has since taken the fold of self-contained sessions off its admission, and R1 runs that
> resolve on the writer outside any transaction, so it never stalls a sequencer's other lanes.
> A 256 MiB in-flight budget bounds closed
> sources between producers and the writer, in budget bytes (a source's framed payload and asset
> bytes plus the approx bytes of withheld facts it carries from earlier emissions), per class
> (`rosettad/src/cold_stream/emit.rs`): 64 MiB for lane `S` and span `P` of every root-tree
> runtime, 192 MiB shared by every big lane and every runtime admitted whole; the pre-R1-compatible
> modes (`--experiment-cold-admission runtime`, `--experiment-cold-lanes 1`) keep one 256 MiB
> budget. Each class keeps the earlier rule — one item larger than the class moves alone once
> nothing else of it is in flight — plus a *drain ticket*: the first acquire that does not fit
> takes it, and every other acquire of the class waits or fails until that one is admitted, so
> an item that
> does not fit waits for at most one drain of its class. The writer releases exactly what each
> step's share of an item acquired (release by remainder; the profile's `budgetResidualBytes` is
> what a class still holds at the end), and a writer error aborts every class. On a pooled
> root-tree walk emission never blocks the sequencer: `ProducerEmit` prepares the emission, tries
> its class, and on a full class holds it — at most one per lane — while that lane alone pauses;
> a release, or a drain ticket clearing, wakes the sequencers through the pool's output condvar to
> retry. The path walk and the serial driver emit blocking, as before. Before a source leaves
> its producer (its sequencer, when
> pooled), the runtime's `StreamedPreparer` assigns each message its final presentation ordinal
> incrementally under the whole-runtime precompute's key (a session a later
> source repeats a timeline into, or one that receives a source out of path order, is re-ranked by
> path and stored ordinal at admission), and takes each activated source's relational facts —
> tool openers, lifecycle updates, usage, file edits — out of its batch until the session's last
> roster source has been emitted. A session is then *self-contained* unless some source crossed
> it: a row, tool fact, usage or file edit of another session's (or a ledger-only) source that
> names it, or one of its own sources naming another session. A self-contained session's
> withheld facts travel with the source that completed it, and the writer resolves them — the
> admission fold's own collect-and-finish — on that item's first turn, outside any transaction
> (R1; the preparer's still-pending withheld bytes are reported as `peakPendingWithheldBytes`,
> unbudgeted); a crossed session gets its withheld facts back unresolved and keeps the admission
> fold, and a source that names an already resolved session fails the start closed. The writer
> applies closed sources while capture continues (`rosettad/src/cold_stream/writer.rs`): one
> queue per (runtime, lane), filled by a non-blocking drain of the channel and served
> round-robin, one transaction per key per turn, a runtime's span `P` ahead of its own lanes.
> Small whole sources of one key coalesce while the total stays within 16 MiB and 256 sources —
> strictly, where the old loop admitted one message past the bound. A source whose budget bytes
> exceed `CHUNK_BYTES` (16 MiB) is its own item, stepped one transaction per turn
> (`rosetta_pipeline::streamed::item`, *chunked apply*): Stage slices of its immediate ops, cut
> greedily by `IngestOp::approx_bytes`; resolved-row slices of the sessions it completes; then the
> terminal — the last op slice, the checkpoint CAS, Activate, the last resolved rows and the
> session touches. So every apply transaction during capture writes at most 16 MiB, or one op or
> resolved row that alone exceeds it (a projected record is at most 32 MiB). A slice moves no
> checkpoint, active generation or `stream_state`, and its rows stay behind their session's
> `Pending` barrier; a Stage slice's deferred facts are staged under its cursor
> (`ColdReconciliation::is_staged`) and merged into the source's one terminal delta, never the
> fold, so after a source's terminal its cursor holds no staged slice. An Abandon item and a
> coalesced item are one terminal transaction: an Abandon applies drift only, exactly as a whole
> Abandon, so no slice's usage claim is ever followed by a provenance sweep.
> `--experiment-cold-chunks 0` turns slicing off; the kill switch keeps the pre-R1 single FIFO
> writer, with no chunks and no flips. Each item writes the same final canonical rows the
> retained path writes, plus the resolved tool rows of the sessions it completed, each stamped
> with its own source's cursor and written once. What is left — usage no resolved row absorbed,
> file edits, and every fact of a crossed session — is collected into that runtime's own RAM fold
> at its original source positions, never another runtime's; a root-tree runtime partitions that
> fold by tree (`store/src/cold_stream/units.rs`).
>
> A root-tree runtime admits each *closure-proven* tree on its own (R1, 2026-11-02). The
> preparer classifies every op of every activated source by the session it writes
> (`IngestOp::named_session`, an exhaustive match; `pipeline/src/early/closure.rs`). A target in
> another tree in the same lane binds both trees for admission at the runtime's close while the
> target tree is still open, and fails the build closed once it has closed; a target in another
> lane or in span `P` always fails it closed (`cold source {path} addresses session {s} of tree
> {t} in lane {l}`). Lanes walk in a fixed order, so the outcome depends only on the walk, never
> on the
> schedule; every such reference counts in `crossTreeCrossings`. An abandoned terminal taints its
> tree; a skipped source does not. A tree whose last roster source is emitted unbound and
> untainted is *closed*, and the writer's `TreeLedger` makes it ready once every one of its sources
> — the closing one and any other lane's — has committed its terminal transaction
> (`pipeline/src/streamed/trees.rs`). A flip batch (`rosettad/src/cold_stream/flips.rs`) is one
> writer transaction, `Store::admit_cold_units`: with the batch's partitions folded beforehand, it
> checks that no session the fold addresses already holds a tool row, applies those trees' tails
> (usage for other rows, file edits, the whole fold of a crossed session), renumbers the sessions a
> cross-source repeat left to canonicalize, and flips the trees' sessions with a public roster
> source out of `Pending` last — a metadata-only placeholder never flips. The first ready batch of
> a runtime flips at once, later ones at most once per 100 ms, each capped at 64 trees, 512
> sessions and 16 MiB of tails (a single tree over a cap flips alone); a due batch takes the
> writer's next turn. After each batch the hub hears it in one order (`engine::absorb_around`):
> row effects, then each changed session's resync barrier, then metadata, so `/ws/meta` announces
> a new `stream_state` only once the session socket's barrier is up; then the progress board and
> the milestones count the batch's sessions. After every apply step and flip whose usage
> displacement undid something in an already flipped tree, those sessions are resynced too
> (U-1, §4.1.3). A flipped tree is never `Pending` again in this process: a later refusal of the
> build leaves it readable. A runtime's `Closed` waits until its queues are empty and no item of it
> is between slices; then its ready trees flip regardless of cadence, every unit not taken — bound
> and tainted trees, trees closed but never flipped, and the whole of a runtime admitted whole or
> walked by paths — is absorbed into one fold, which folds exactly as a runtime admitted whole, and
> one more `admit_cold_units` transaction admits that remainder
> (`StreamedRuntime::admit_remainder`), published in the same order for the sessions it moved and
> the flipped ones its fold displaced. Every other runtime is admitted that way at its close, in
> completion order: the fold resolves each remaining correlation once and writes each remaining
> tool row once, identity-bearing usage is claimed in runtime tail order, and the readiness flip
> comes last. A resumed build flips nothing per tree (below). Pending sessions are the admission
> barrier: rows of an unadmitted tree or runtime may sit in the
> RAM generation, but no timeline, entry, collaboration, plan, file-target or report-work read
> exposes them, their stubs stay out of the metadata mirror, and no row effects are observed. A
> full command checks its own session too: while the build is unpublished, an admitted session's
> command is read from the staged ledger root, a Pending one answers `not_ready` (“this
> conversation is still importing”), and a record its capture worker has not appended yet answers
> `not_ready` (“still saving · retry”). The metadata mirror holds the same barrier
> (`Hub::set_hide_pending`, set when a fresh build starts): activity rollups, `/api/activity`
> turns and Workflow child profiles skip Pending members until `Hub::reveal_pending` lifts it at
> publication. Watched timelines receive one resync
> barrier and re-snapshot through the ordinary API. No raw record, parser state, candidate value,
> or reconciliation map enters the read target. Finite `ingest` and replay keep the retained
> closed-runtime path (`prepare_captured_runtime` → `apply_prepared_runtime`).
>
> **Cold-build measurement (2026-11-01).** The streamed writer prints what it already knows,
> without changing capture order, admission, or throughput (`rosettad::ingest_metrics`). These
> are `milestone:` stdout lines whose `elapsed_s` is measured from serve start, like the others:
> - `runtime-metadata-public runtime=<id> agent=<kind>` as each runtime's metadata becomes public.
> - `first-session-complete` the first time the writer has applied every roster source of some
>   session: an optimistic lower bound for a session-granular flip, not a moment that session was
>   publishable. A crossed session's facts, a resolved session's leftover usage and file edits,
>   and ordinals still to canonicalize wait for its tree's flip or its runtime's fold.
> - `runtime-readable runtime=<id> agent=<kind> sessions=<n>` at each runtime's close; `sessions`
>   counts its flipped trees' sessions plus those its remainder admission moved.
> - `first-readable` at the first flip or admission that makes a session non-`Pending`.
> - `recent-ready horizon=24h|7d horizon_sessions=<n>`: the first moment every public roster
>   session whose newest roster file mtime lies within the horizon of the census cut (the writer's
>   start) is non-`Pending`. It is decided from session ids and roster mtimes only, once every
>   roster is known and a flip or admission has made a session readable. So it never precedes
>   `first-readable`, and a horizon with no sessions reads ready right at it, with
>   `horizon_sessions=0`.
> - `recent-ready horizon=24h@newest|7d@newest horizon_sessions=<n>` (2026-11-02,
>   `ingest_metrics/recency.rs`): the same, for the public roster sessions whose newest source
>   mtime lies within the span of the newest such session over every roster, not of the census
>   cut, so a frozen corpus keeps its membership however long ago it was frozen.
>
> Three tree milestones cover the root-tree runtimes. "Required" means a tree member with a public
> roster source, so a metadata-only placeholder (or a session born during the import) never holds
> a tree back, and a tree with no required session is not ranked. The lines are decided once
> every roster and every runtime's setup is known, and fire at the flip that makes their last
> required session readable. Runtime-admission runtimes, a runtime fallen back to that, and every
> runtime under `--experiment-cold-admission runtime` have no trees and feed only the session
> horizons.
> - `newest-trees-ready n=<min(10, trees)>`: every required session of the 10 newest trees, ranked
>   by recency key `k` descending, then smallest tree id, then runtime id.
> - `newest-giant-ready tree_bytes=<bytes>`: the newest tree whose largest source exceeds 64 MiB;
>   absent when there is none.
> - `small-recent-ready horizon=24h@newest|7d@newest trees=<n>`: every tree whose largest source
>   is at most 64 MiB and whose `k` lies within the span of the newest ranked tree's `k`.
>
> Each milestone added on 2026-11-02 is also a `milestone` JSON event under `--json --profile`
> (`milestone`, `horizon`, `horizonSessions`, `n`, `treeBytes`, `trees`, `elapsedS`, as they
> apply).
>
> Three anchors serve the UI bench (2026-11-03), measurement only like the rest. Serve's first
> stdout line is `clock: wall_ms=<Unix ms>`, read right after the instant every `elapsed_s` counts
> from, so a wall-clock stamp `w` maps to `elapsed_s = (w − wall_ms) / 1000`. Only this line is
> that base: `/api/status` `daemon.started_at` (and the announcement's `started_at`) is stamped
> later, after flag parsing and the store's open, so it must not be used as one; the status
> document's Unix-ms stamps, `daemon.ingest.metadata_ready_at` among them, are on the same wall
> clock and map through `wall_ms`.
> `milestone: consent-granted` prints when a roll-call grant ends the consent wait and this start's
> enrolment is decided; consent from flags, the enrolment file or a standing projection never
> waits, so it prints nothing. On the fresh and resumed RAM paths, `milestone: search-ready` (or
> `search-failed`) stamps the detached search worker's first synchronization after canonical
> readiness that publishes a generation (or fails), on the worker's own clock: a detached observer
> waits on the worker's latch (`Fts5SearchWorker::first_sync`), so publication, the live runners
> and shutdown never wait for it, and nothing prints if the worker stops first (as `--ticks 0`
> usually makes it) or the process exits. The disk path keeps its own search lines. Under `--json`
> alone (the app passes no `--profile`) the clock is also a `clock` event (`wallMs`) and the grant
> a `milestone` event (`elapsedS`).
>
> Each runtime also prints one structure-only `walk:` line as its producer starts:
> `walk: runtime=… agent=… order=recency|path reason=… trees= small= big= lanes= groups_hoisted=
> big_bytes= digest=`. `reason` is `-` for a recency walk, else `runtime` (admitted whole, the kill
> switch included, since it makes the runtime so before the plan), `fallback` (a truncated walk),
> `hoist` or `unmapped` (a plan that walks paths, above); the digest is blake3 over the lane
> split, the big-lane count, the mode and the (span, path) sequence in global order, and
> `--json --profile` adds a `walk-plan` event of `[path_rank, lane, tree_index, read_len,
> age_ms]` per source in global order, with the mode and digest — no path, id or content. The
> `parallel-stream-prepare` stage profile gains a `lanes` array — per lane `units`, `sources`,
> `bytes`, `headWaitMs`, `heldMs` and `serviceDelayMs` (each `{count, p50Ms, p99Ms, maxMs}`),
> `heldMsTotal` (every writer-budget hold summed), `endMs`, `inlineMs` (sequencer-local work
> charged to the lane it served) and `peakUnemittedHeadBytes` — plus `laneSwitches`,
> `bigLaneChainMs`, `sequencerAllLanesHeldMs` (sequencer waits while every live lane held an
> emission its writer budget refused), `peakPendingWithheldBytes`, `treesClosed`, `treesBound`,
> `treesTainted`, `factlessResolved`, `lateSamples`, `crossTreeCrossings` and `bigSourceSplits`
> (per source over 64 MiB: its read length, the approx bytes of its immediate, relational and
> asset ops and `assetOps`, their count; and what its capture steps measured — `captureWallMs`
> from its first step's start to its last step's end, `captureSteps`, `longestStepMs` and
> `maxRecordBytes`, the largest framed record (JSONL line) a step read; a step is one pool worker
> step, which reads, normalizes, frames and compresses one batch, or one pass step of the serial
> driver; structure only). A lane's *service delay* runs from "its head unit has an event queued
> and the lane holds no emission" to "the sequencer takes that event". The `capture-pool` profile
> gains `peakSharedLookAheadBytes`, `peakReservedLookAheadBytes` and `peakHeadBytesTotal`. The
> `streamed-writer` profile gains a
> `lanes` array (per (runtime, lane): `txs`, `stageTxs`, `resolvedSliceTxs`, queue wait
> p50/p99/max),
> `longestApplyTxMs` and `maxApplyTxBytes` over the capture window, `resolveMs` (writer time
> resolving withheld facts, sampled where that happens, as each item begins: until 2026-11-03 it
> was sampled around the step and always read 0), `busyShareOfCapture` ((apply wall + flip wall +
> resolve) / capture wall, where capture runs from the writer's start to the last producer's
> `Closed`), `nonIdleShareOfCapture` ((writer wall − all its channel waits) / capture wall: like
> busy it spans the writer's whole life, the post-capture tail included, so busy never exceeds it
> and their difference is writer time neither counts), `nonIdleShareWithinCapture` ((capture wall
> − the writer's channel waits within it) / capture wall, at most 1), `captureWallMs`,
> `captureIdleMs`, `budgetResidualBytes {small, shared}`,
> the flip totals (`flipBatches`, `flipTrees`, `flipSessions`, `flipWallMs`, `longestFlipTxMs`,
> `treeAdmissionP99Ms`, `maxFlipTailBytes`, `flipRenumberRows`, `flipLockWaitMs`),
> `sharedCacheLocks` (the streaming window so far), and the five slowest apply steps and flip
> transactions, slowest first (`slowestApplySteps`, `slowestFlipTxs`, kept in RAM and printed only
> here). A step entry gives `elapsedS` at its start, `runtime`, `lane`, `kind` (`Stage`,
> `ResolvedRows` or `Terminal`), `sources`, `approxBytes` split into `assetBytes` (its asset ops',
> counted before the step's clock starts and only under `--json --profile`, so no other run scans
> ops for it), `immediateBytes` and `resolvedBytes`, `ops` (attempted messages, tool updates,
> usage, drift and other ops, assets, and messages inserted and updated), `wallMs` (the whole
> step: pre-W1 asset materialization, the transaction and post-commit collection), `lockHeldMs`
> (W1 taken to commit, inside that wall) and `lockWaitMs`; a flip entry gives `elapsedS`,
> `runtime`, `kind` `Flip`,
> `trees`, `sessions`, `roots`, `tailBytes`, `renumberRows`, `ops`, `wallMs`, `lockHeldMs` and
> `lockWaitMs`. Each flip batch is a `tree-admission` event (`trees`, `sessions`, `roots` — the
> top-level conversations among them, published with no parent session, as the room lists them —
> `tailBytes`, `renumberRows`, `wallMs`, `lockWaitMs`, `lockHeldMs`, and on the milestone clock
> `elapsedS` at its commit and `publishedS` once the hub has absorbed it), and `streamed-apply`
> adds `resolveMs`, `treesFlipped` and `sessionsFlipped`. After publication a `shared-cache-locks`
> stage profile reports the RAM generation's lock evidence (§6): a `streaming` and a `finalize`
> window, each with `sessionLockWait`, `readerPrologueWait` and `readerClosureWall` as `{count,
> totalMs, p50Ms, p99Ms, maxMs}`, plus `readerLockedRetries`, `readerLockedRefusals` and
> `writerLockOrderViolations`, all expected 0.
>
> For each roster the writer also prints one structure-only `census:` line, once that runtime's
> producer has started (its one store read never delays capture). It counts physical files: the
> virtual `<path>#<native-id>` sources of one snapshot database or document are one file, whose
> age is its newest source's. The line gives files; bytes; *cumulative* `files/bytes` per age
> (`le1h`, `le24h`, `le7d`, `le30d`, then `older`); `shared=files/bytes` for files several
> sessions' sources share; and the 20 largest file sizes. It adds nearest-rank p50/p90/p99/max,
> plus the count over 64 MiB, of the bytes each session owns alone and of those per root tree
> (sessions joined by union over parent, root ≠ id and ledger-only source parent links: the same
> `TreeMap` a root-tree runtime is admitted by; fields `roots=`, `root_p50=`…, `rootBytes`).
> Shared files are charged to no session,
> and a session that reads only shared files is not counted. It never prints a path, a session
> id, or content, and `--json --profile` repeats it as a `census` event.
>
> A sampler thread probes memory every second. On macOS it reads the `proc_pid_rusage` footprint
> and resident size, `vm.swapusage`, and the `host_statistics64` pageouts, swap-ins, swap-outs
> and compressor pages; on Linux it reads procfs, best effort. Every platform also reads SQLite's
> process-wide allocator, `sqlite3_memory_used` and `sqlite3_memory_highwater`, two cheap global
> reads that bound the in-RAM canonical store's share of the footprint. `--json --profile` emits
> every sample as a `memory-sample` event for the life of serve, with the SQLite pair as
> `sqliteMemoryUsedBytes` and `sqliteMemoryHighwaterBytes`. Otherwise the sampler runs only
> during a cold build, prints a compact `memory:` line at most every 10 s, and stops at canonical
> readiness. Right after `milestone: canonical-ready`, every cold path prints two more lines:
> - `milestone: memory-peak`: peak footprint (including the kernel's lifetime high-water mark),
>   peak resident and swap, and the host's swap-outs and pageouts since serve start, or `na` where
>   the platform cannot tell;
> - `usage-copies: dropped=… displaced=… owned=… displaced_visible=… owner_bytes=…`
>   (§4.1.3, counting rule 2). The streamed-writer stage profile carries the same
>   counters, `usageDisplacedVisible` and `usageOwnerBytes` included.
>
> The footprint also counts freed memory the allocator still holds. On macOS the system allocator
> keeps the 64 most recently freed blocks over 2 MiB, of any size, dirty for reuse, and a cold
> build frees gigabytes of them: each capture step frames a batch of up to 32 MiB into one buffer
> and compresses it into another. The daemon's global allocator on macOS therefore maps every
> block over 2 MiB on its own and unmaps it when it is freed (`rosettad::large_alloc`); smaller
> blocks stay with the system allocator. On the frozen R1 corpus, an attribution over six
> interleaved rounds put its share of the cold build's peak at about 215 MB, and about 315 MB with
> the look-ahead reservation above (1,091 against 776 MB), at unchanged canonical readiness
> (2026-11-02). It lowers every mode's peak, the path walk's included.
>
> **Sent files and frozen pairs (2026-11-12).** Capture of sent files (§4.1.2; "HTML review
> artifacts", *Sent media in the Document frame*) reads files outside the source snapshot: a
> transcript names an absolute path anywhere on the machine, and whether that file is there,
> with its recorded size, can differ between the two sides of a pair, between runs and between
> machines. A captured file adds a ledger frame of up to 64 MiB, a member and an asset
> attachment, so it moves `sourceSetDigest`, the projection and the run's cost, none of which
> the snapshot's checksums cover. A frozen pair therefore either runs **both** sides with
> `ROSETTA_PRESENTED_MEDIA=off` exported to the daemon (every sent file stays a path
> reference and no media frame is written), or freezes the sent files with the snapshot: at
> the paths the transcripts record, read-only and checksummed like its sources. One side
> with the switch and one without is not a pair. `tools/r1-bench`, `tools/ui-bench` and
> `tools/ingest-bench` start the daemon with the calling shell's environment, and their
> READMEs carry the rule.
>
> **UI readiness (2026-11-03).** The progressive cold import is judged by what a reader sees in
> the app, not only by daemon milestones. `tools/ui-bench` runs the production app (the built
> `clients/app/dist` renderer and `clients/app/electron/main.mjs`, unchanged) over a frozen
> snapshot, driven by a versioned reader script, and writes one `ui-run/1` JSON per run
> (operations: `tools/ui-bench/README.md`). Nothing ships as telemetry: a harness-injected page
> script (CDP `Page.addScriptToEvaluateOnNewDocument`, before any app script) wraps
> `WebSocket` and `fetch` transparently, parses `/ws/meta` frames and `/api/status` bodies in a
> Worker, stamps the first animation frame after each DOM change it watches, and observes long
> animation frames, event timing and layout shift. It reads the room only through the inert DOM
> contract (`clients/app/test/dom-contract.test.mjs`), never copy, writes nothing to the DOM,
> times its own JavaScript self-time on the main thread (budget 1%, structured-clone posts
> included), and exports only counts, sizes, timings, enums and digests through a CDP binding
> honoured only from the main frame. Ids, titles, paths and query text stay in page memory; the
> reader script gets rectangles back. A whitelist schema (`ui-run-1.schema.json`; own keys only)
> and a scan against every id, native id, title, summary, cwd, name and root in the run's own
> projection (read after the daemon stops; every rosetta id is 64 hex, the shape of a digest)
> refuse to write any other string, and the gate fails closed if that list cannot be read.
> The harness owns the daemon (`serve --home SNAP/home --json
> --announce --profile`, no `--agent`, so the roll call grants consent, and no `--ticks 0`, so the
> run outlives publication and search), reads its stdout through a dedicated drain so a slow
> reader never stalls the sole writer's stdout lock, and digests the run's projection read-only.
> Declared deviations from production, the same on both sides of any pair: a fresh userData
> profile; background and occlusion throttling off; the page's focus emulated over CDP (macOS
> will not activate an app launched in the background); the worktree/git, favicon, file-browser
> and browser-preview IPC and `shell.openExternal` denied, and every request but the app's own
> scheme, its renderer files and the run's daemon cancelled, so no git, walker, browser or site
> fetch ever runs on a path or host the snapshot names; a private announcement directory; one
> `about:blank` load before the app's, so the debugger is attached first. The window is 1500×940
> at a forced device scale factor (`--force-device-scale-factor` on Electron's own argv, 2 by
> default, the MacBook's), and a run whose page reports another fails. The driver stops every
> child it started on any exit, a signal to it alone included, and deletes the db only once the
> daemon's exit was seen.
>
> *Clock and T0.* The import clock's zero is the daemon's `milestone: consent-granted`, mapped to
> wall time through `clock: wall_ms` (fallback: `metadata_ready_at` less the metadata-ready
> `elapsed_s`); a JSON milestone's unrounded `elapsedS` is preferred to the text line's two
> decimals. Renderer time is `performance.timeOrigin + now()`, aligned to the Electron main
> process and that to the driver by min-RTT pings at the start and end (applied above 2 ms);
> each run records the method, the offsets, their drift and an error estimate. App launch is a
> second clock, reported only (D1 g). *Count unit:* conversations, that is roots
> (`parent_session_id` null) of the pushed session list, excluding metadata-only placeholders
> (`data-standing="unavailable"`) and never-rostered roots (still Pending when the import ends;
> I1 checks that count against the daemon's own: the sessions its skims published less those
> its roster planned, Σ `sessions_total`). NEWEST is the root with the largest `updated_at`
> (ties to the smallest id); RECENT24 and RECENT7 are the roots within 24 h / 7 d of it (the
> `@newest` anchor of the daemon's horizons, so a frozen corpus keeps its membership); all three
> freeze at the first status that carries `metadata_ready_at`, and the run records whether the
> final rows give the same sets. Since rostering is known only at the end, the frozen sets keep
> every candidate; a horizon whose remaining members are still Pending once capture is over
> (status finalizing) is reached there, and the receipt legs and set sizes are recomputed at the
> end over the members that were rostered (a never-rostered NEWEST hands H2 to the newest root
> that was), with the excluded counts recorded. Every value a pair compares carries `reached`:
> `yes`, `not-reached` (null: the state never happened) or `not-applicable` (the script declares
> it unexercised, or its set is empty); a value whose precondition never happened is null, never
> 0, and a scripted step that timed out makes the run `incomplete`.
>
> *Catalog* (roles: claim candidate, guard, invariant, report-only). Unless a name says lag,
> every value is ms on the import clock, ending at the first animation frame that shows the
> state; the daemon counterpart is reported beside it, never instead of it.
> - H1 projects on screen (guard): the first frame with a project row and no connecting, roll
>   call or cold-start face; split into the meta-push part (first project frame received) and
>   the status-poll part (first post-consent status answer), with the lag after metadata-ready.
> - H2 NEWEST ready on screen (claim candidate): its row drawn without
>   `data-standing="not-imported"`; beside it the receipt of the frame that flipped it, the
>   paint lag (guard; from the later of that receipt and the row's first draw, the raw
>   difference kept beside it), the time it sat ready under the held "Not imported yet" head,
>   and its index at first draw.
> - H3 RECENT24 / RECENT7 ready (claim candidate, 24 h and 7 d declared separately): the receipt
>   leg (the last member's flip received) and the painted leg (every member in NEWEST's project
>   drawn ready) as two numbers, with the daemon's `horizon_sessions` and the lag after
>   `recent-ready …@newest`.
> - H-all every readable root ready (claim candidate): the last root flip received and the
>   moment NEWEST's project lists none not imported, against the last `runtime-readable`.
> - H4 click → first own content (guard): a scripted press on a ready row until
>   `.tr-stage[data-ready]` holds that session's sittings and no import face, p50 and max, by
>   phase (reading, finalizing, after canonical readiness); the opened-while-Pending face beside it.
> - H5 receipt → paint (guard): per root that flips while its row is drawn, p50/p95/max. The wire
>   leg, tree-admission `publishedS` → first flip frame received, is a diagnostic.
> - H6 responsiveness (guard): per window — consent → all readable, → canonical readiness,
>   → search readiness + 5 s — the longest animation frame, blocking time and its share, frames
>   ≥ 100 ms; scripted input → next paint p98 and max (an interaction Event Timing does not report
>   counts as 16 ms). Renderer heap, app working set and the probe's own cost are report-only.
> - H7 stability (guard): rows moving ≥ 8 px with no input in the previous 500 ms, per list, and
>   held-pill time; selection jumps and aim misses (the script's event-triggered aims) must be 0
>   (`H7.invariant.pass`, beside I1 in `run.invariantsPass`). Pointer motion counts as input for
>   now; moves, jumps and I1(3) are also reported counting only presses, wheel and keys, until
>   that choice is made.
> - H8 charts and search (guard): the selected project's panel unveiled and its card uncooked,
>   every visible card, every card, the portfolio panel mounted, each with the lag after
>   canonical readiness; the first full-text row after the script's fixed queries, timed from
>   the later of the UI's own search-ready receipt and the query's last key (so the script's
>   queue never enters it; the import-clock time and its lag after `search-ready` are
>   report-only); the UI hit digest (sha256 of the drawn rows' order, kind and DOM id per query,
>   never the query).
> - I1 honesty (invariant, zero tolerance, any failure voids the run): no root drawn ready before
>   its non-Pending frame arrived (or Pending drawn ready before the import ended); a ready row
>   never reverts and no frame retracts a flip; selection changes only within 500 ms of input; no
>   "Nothing readable yet" before rows; at the end the UI's roots, pending roots and per-project
>   counts equal the daemon's `/api/sessions`, its Pending sessions equal the daemon's
>   never-rostered count and its ready ones the roster (Σ `sessions_total`) and Σ
>   `runtime-readable`, the drawn rows of NEWEST's project equal the daemon's count,
>   Σ`sessions_done` reaches its total, the frozen sets are stable and exactly claude-code and
>   codex are enrolled; the not-imported face names the run's course; the document passes the
>   privacy gate. Each check reports how much it examined. The probe's self-test (a first meta
>   frame received, both wraps, the parsing Worker and all three observers) must pass too.
>   Checks (1) and the course check are self-consistency guards: `data-standing` derives from
>   the same row data.
> - D1 wait reasons, D2 order honesty, D3 transcript path and cost (report-only): consent →
>   progress, status RTT and gaps, ready-count lag after flips, the card's ready count over the
>   readable roots (1 once it counts conversations), phase-seen lags and app launch; NEWEST's project rank and the unranked count at
>   H1 + 0/5/30 s, recency inversion time, the newest big tree's root (named only in harness
>   memory) received and drawn; each open's socket, hello, snapshot bytes, Worker parse, reveal
>   and cover, re-covers, error covers, second sockets and meta cost.
>
> *Pairs* (`tools/ui-bench/pair.mjs` runs them, `pair-eval.mjs` judges them, `ui-pair/1`). A UX
> commit pins the rosettad binary and varies the renderer dist; a daemon commit (R1.5) pins the
> dist and varies rosettad; same machine, window and device scale factor, the same script version,
> interleaved runs a side behind the CPU-idle and swap guards, and the daemon-only R1 pair kept as
> its own gate, since a UI run's daemon carries the renderer's read load (UI milestones are never
> compared with daemon-only runs). An A/A campaign (one side run twice, report-only) measures each
> gated metric's noise floor before any claim; claims and their thresholds are declared before the
> campaign; I1 is absolute, and H7's selection jumps and aim misses are recorded per run as a
> product finding, not a void. A pair is void unless the logical digest, `sourceSetDigest`, the
> ranked digest, the UI hit digest and the final root and ready-session counts are equal in every
> run of a script. The evaluator applies gate set (a) (user decision, 2026-11-03): H2, H3 24 h and
> 7 d @newest, H-all (receipt and painted legs each), H5 p95, D2's inversion, H4's p95 over the
> reader's opens and H6's blocking time per window are guards unless declared claims; a guard
> passes when the AFTER median is at most the BEFORE median plus the BEFORE IQR (widened to the
> A/A floor when one is declared), a value is compared only when every run of both sides reached
> it, and everything else is report-only. A pair is also void if any run is not complete or fails
> its self-test or I1, or if the snapshot, harness, machine or a side's hash differs from the
> declaration. The MacBook-shape corpus is `bench-corpus snapshot --shape macbook-shape-v1`: the
> MacBook census's counts (1,139 root trees with subagent children, 40 big, 8,612 metadata
> sessions, 119 projects), its age rings and its newest day at full byte scale (the 668 MB newest
> giant exact), the older tail scaled to 1/40 of its bytes (every older big tree kept just over 64
> MiB), 7.76 GB in all.
> *Targets* for the MacBook shape are design goals, not measurements: H1 ≤
> metadata-ready + 0.5 s; H2 ≤ 6 s after R1.5 with paint lag p50 ≤ 150 ms; H3 ≤ 20 s / 60 s with
> lag ≤ 300 ms; H4 p50 ≤ 300 ms and max ≤ 1 s; H5 p95 ≤ 100 ms and max ≤ 250 ms; H6 longest frame
> ≤ 100 ms while streaming, input max ≤ 200 ms, blocking ≤ 2%; H7 project moves ≤ 10 per import;
> H8 selected charts ≤ canonical-ready + 1.5 s, all ≤ + 10 s, first hit ≤ search-ready + 1 s. On
> the R1 snapshot (first runs, 2026-11-03) every root is readable within about 3 s of consent,
> about when the roll call's 2.5 s status poll first lets the columns up, so H2's and H3's painted
> legs time the reader and H5 has no samples; the MacBook-shape corpus is what will move them.
> One product failure already shows: in every reader-v1 run so far (4 of 4) an aim at a project
> card missed, because the status answer that ends the import arrives between the rect read and
> the press and the end-of-import reorder moves the card about 100 px, so H7's invariant fails
> (with pointer motion not counted as input, the reader's run shows about the same 20 project
> moves as the passive one).
>
> *Fixture test (local-only).* `npm run test:ui-readiness` (`tools/ui-bench/test/fixture-run.mjs`)
> runs the same harness, the real release rosettad and app, over a synthetic home that
> bench-corpus regenerates from fixed seeds at test time (26 single-session root trees of both
> agents, 81 MB, a 71 MB newest giant as NEWEST, mtimes fixed so both @newest horizons have
> members), and asserts invariants and digests only: I1, the `reached` contract, the orderings
> H1 ≥ the first project frame, H2 painted ≥ receipt ≥ the daemon's flip of NEWEST, H3 ≥ its
> `recent-ready …@newest`, H-all ≥ the daemon's last root flip (not `runtime-readable`, a
> rounded stamp at the runtime's close), and digests equal to a committed file (strict_noid
> as TOTAL_R, since cursor file evidence carries inodes). It is local-only, as no CI job
> builds rosettad for Electron and the harness is macOS-specific. It tests flip delivery,
> not Pending paint: since ux:X7 the columns are up about 0.15 s after consent, inside the
> import, but no session row is drawn Pending (reader-v1 first draws NEWEST, already ready,
> when it re-selects NEWEST's project), so I1 c1's breach class, c4, c7, H5 and the
> opened-while-Pending face are still not exercised. Each run records that regime
> (`flips-done-before-first-paint`) and flags a run in another one.
>
> **Newest trees first (R1, 2026-11-02).** The organic MacBook trace of 1301bdb (M1 Max; 21.25 GB
> of Claude Code in 13,477 files, 8,447 sessions, 1,139 root trees) published metadata at 2.7 s
> but made nothing readable until 140.8 s — first-readable, both recent horizons and the runtime's
> admission were one moment — and reached canonical readiness at 173.8 s. Capture took 134.3 s
> with workers 29% busy and 65% parked (sequencer head wait 76.6 s, writer-budget wait 28.2 s);
> the writer was busy for about 62 of its 139.7 s, and its longest apply transaction held readers
> for 2.81 s; peak footprint was 5,835 MB. The mechanism: the pool consumed strictly in path
> order, so a giant at the head was stepped by one worker at about 58 MB/s while the others filled
> the 512 MiB look-ahead and parked; each closed source was prepared and budgeted on the sequencer,
> blocking; a source over the budget waited for an empty writer; and nothing was readable before
> its runtime's close. A simulator calibrated to that trace (capture, head wait and parked share
> within 2%) chose R1's design, its scenario (g), described above: newest trees first
> in lane `S` plus one big lane, a reserved small-lane slice, fair head grants, per-class budgets
> with drain tickets, non-blocking emission, a round-robin writer, chunked apply including
> resolved-row slices, tool resolution on the writer, per-tree flips, order-free cross-tree usage
> and drift, the shared-cache lock order (§6) and reads bounded at the metadata cut. Every other
> adapter keeps the path walk and runtime admission; three hidden diagnostic flags, never in the
> usage text, isolate the parts: `--experiment-cold-admission runtime|declared` (`runtime`, the
> kill switch: the path walk, one blocking 256 MiB budget, the pre-R1 FIFO writer, no chunks and
> runtime admission, its ledger source digest equal to the path walk's —
> `crates/rosettad/tests/streamed_switch.rs`), `--experiment-cold-lanes 1|2` (`1`: one strict
> recency lane and one 256 MiB budget, flips and chunks kept) and `--experiment-cold-chunks 0`
> (every item one transaction). The simulator's MacBook-shape estimates, which are targets and
> not gates, are first-readable ≤ 4 s, small trees 24h@newest ≤ 10 s, newest-10 trees ≤ 65 s and
> canonical readiness ≤ 160 s (179 s hard ceiling), with the longest apply transaction near
> 0.05 s; giants still serialize in the one big lane. Deferred, each with its trigger: streamed
> pieces from big-lane heads and a second big lane, which never ships without them (R1.5: a
> piece frees only a giant's immediate and asset share, while its relational share stays in RAM
> until the terminal, and pieces need new store holding paths); sliced flip tails (if any run
> shows `longestFlipTxMs` > 250 ms); asset materialization off the writer (if writer busy reaches
> 85% of capture); per-tree flips and the cut on resume; and further root-tree adapters, one at a
> time on their own closure evidence. Two product decisions bound the contract. **U-1:** a fork
> copy's per-row usage badge may empty once, when its older origin imports after the copy's tree
> flipped; it is counted (`usage_displaced_visible`, with rows), the session is resynced, and there
> is no wire flag — revisit if more than 1% of 24h-horizon sessions are displaced-visible on the
> MacBook run. **U-2:** a root-tree runtime's physical ledger frame order and message rowids may
> vary between runs, and on any walk so may which runtime's block of cursor ids comes first (it
> follows which runtime checkpoints first, as it did at 3ca7410); the logical projection,
> `sourceSetDigest`, cursor ids in path rank within each runtime, ledger file ids, ranked search
> and the publish-or-refuse outcome may not. One consequence is open: `rosettad
> rebuild` of a lane-merged ledger projects the same logical rows, but numbers cursors as the
> ledger first frames each source, so its cursor and message rowids can differ from the fresh
> build's path ranks; a strict id comparison of a rebuild holds only for path-walk ledgers.
> Hermetic tests generate every corpus in the test (`crates/rosettad/tests/streamed_*.rs`,
> `support/`, and in-crate tests on the real `serve` and writer; §9) and pin the invariants: logical equality and `sourceSetDigest` over path,
> recency, reversed and 20 seeded tree orders, serial and on a chaos pool, chunked; a per-commit
> audit, through the `#[doc(hidden)]` `Store::set_commit_observer`, that no session ever leaves
> `Pending` before its rows, tails and renumber; readers served between slices with the next tree
> still hidden; eight hammering readers through capture, flips, finalization and the disk switch
> with no 5xx, lock retry or refusal and no session hidden again; resume after a kill at named
> sequencer states; a refused build whose earlier flips stay readable; and one identical refusal
> of a cross-lane reference on every seed. The frozen before/after pairs on the M4 Mac mini
> corpus gate canonical readiness and peak footprint within 1.03× of the binary before the lanes,
> first-readable within 2 s of metadata readiness, the 24h@newest, newest-10, newest-giant and
> small-lane recency fractions, apply and flip transactions within 250 ms, lane-`S` service delay
> p99 within 100 ms, a stress pair against `--experiment-cold-lanes 1`, and reader-load prologue
> p99 within 500 ms. Measured on 2026-11-02 (campaign `r1-newest-trees-cold-20261102b`, the second,
> after the memory and drift fixes: every admitted Claude Code and Codex source, 639 files,
> 1.78 GB, 303 sessions, 31 root trees; interleaved, 11 runs a side for the timed pairs;
> [retained evidence](../tools/r1-bench/results-2026-11-02-r1.json)), 63 of the 72 gated rows pass
> and 9 fail. A milestone's fraction is f = (t − T_meta) / (CR_ref − T_meta), where T_meta is
> metadata readiness and CR_ref the canonical readiness of commit R1-E's path walk (3.87 s), or of
> `--experiment-cold-lanes 1` under stress flags (3.78 s). Held: the logical projection and
> `sourceSetDigest` are identical in every run of every pair, from 3ca7410 through R1 (logical
> TOTAL `3c4c389b…5428`), and so are counts, ranked search, the asset files and R1's walk digest
> (serial or pooled) wherever measured. Medians that pass: canonical readiness 3.27 s against
> 3.86 s for the binary before the lanes (commit R1-U, order-free usage; 0.85×); peak footprint
> 808 against 977 MB (0.83×); first-readable at metadata readiness (0.07 s); 24h@newest and
> newest-10 at 0.92 s (f 0.22); 7d@newest at 2.71 s (f 0.70, before publication in every run);
> longest apply and flip transactions 63.6 and 26.6 ms; lane-`S` service delay p99 3.2 ms; tree
> admission 2.1% of writer wall; no SQLITE_LOCKED, crossing or budget residual. Under stress flags
> (`--capture-lookahead 240m --capture-workers 9`), canonical readiness is 0.88×
> `--experiment-cold-lanes 1` and 0.85× the path walk, peak footprint 0.97× and 0.72×, and
> small-lane 7d@newest 0.49× the one-lane mode. Under reader load canonical readiness is 1.02×,
> with no 5xx in 595 requests, prologue wait p99 51 ms and closure wall p99 59 ms. The kill
> switch's ledger source digest equals the path walk's. R1-E is neutral against 3ca7410 (canonical
> readiness 1.01×, peak 0.98×, the same ledger source digest), and R1-U against R1-E (1.00×,
> peak 0.99×; it changes no logical row on this corpus). The first campaign
> (`r1-newest-trees-cold-20261102`) failed peak footprint (1.20× R1-U; 1.15× the path walk under
> stress flags) and R1-U's canonical readiness (1.05× R1-E, from the drift sample's point reads);
> the look-ahead reservation, the large-block allocator and the drift cache (§3.4) fixed them. On
> one binary, root-tree admission still peaks above runtime admission (826 against 701 MB for
> `--experiment-cold-admission runtime`, three runs each). Failed: newest giant f is 0.63, against
> ≤ 0.25 (0.64 against ≤ 0.20 under stress flags). This corpus's newest giant is 114 h older than
> the newest tree and holds one 452 MB transcript. One worker reads it in about 2.45 s, a floor
> that only splitting a source across workers (R1.5) lifts. Small-lane 24h@newest f is 0.22
> against ≤ 0.20, and 7d@newest f 0.40 against ≤ 0.30: lane `S` is writer-bound, with writer queue
> wait p50 about 83 ms against a 3 ms service delay. Under stress flags small-lane 24h@newest is
> 1.01× the one-lane mode, against ≤ 1.00×: here the 24h set is small trees only, which the
> one-lane walk also takes first, and the medians differ by one 10 ms step, not significantly
> (Mann-Whitney p 0.16). Strict cursor-id equality fails in the neutrality, lanes and kill-switch
> pairs: which runtime's cursor block takes the first rowids follows which runtime checkpoints
> first (U-2), and the ids stay path rank within each runtime. In the lanes pair, Codex's block
> came first in 11 of 11 R1 runs and 0 of 11 R1-U runs. A rebuild's strict comparison without
> surrogate ids fails in 3 of 3: rebuild leaves each checkpoint's file evidence (JSONL tail,
> SQLite snapshot stamp and revision) null, as it does at 3ca7410. The rebuild's logical rows,
> counts and every other strict component are equal.
>
> Cold JSONL capture transfers owned normalized batches into the RAM planner instead of
> deep-copying them. Both owned and borrowed entry points enforce the same metadata boundary
> and transactional checkpoint CAS before retaining a batch. The retained path's tool
> reconciliation borrows opener candidates from the retained source buffer while selecting the
> authoritative source position, then clones only the selected row into its retryable plan; the
> source buffer survives until successful commit. Closed source application consumes its batches:
> immediate rows are written first, deferred payloads move into provisional reconciliation deltas,
> and each consumed batch releases its remaining data — as does each admitted plan after its
> commit — on a bounded background reclaimer thread instead of the writer. A usage snapshot reads
> only its response row's id, session, model and timestamp (all stored before `content`, so no
> overflow chain is walked). A closed delta carries no retry
> fingerprint: a closed generation is applied exactly once, a repeated cursor is refused inside its
> transaction and fails its checkpoint CAS in any later one. The fold is two order-independent
> steps shared by both paths — collect (winning opener per correlation, identity-deduped facts
> grouped by correlation, one source-finalization marker per opener, the tail) and finish (resolve,
> order, fold response usage) — so a streamed runtime collects while capture continues and its
> admission moves, rather than copies, what it writes. No raw evidence is dropped.
> Canonical writers and codecs borrow unchanged message/text fields; they copy only for ordinal
> changes, command compaction, or observed live mutations. Source activation searches only that
> cursor's generations, avoiding a scan of the whole runtime buffer for every source. Cold source
> batches coalesce session timestamp maxima before committing; metadata batches retain their
> ordered write semantics. Tool-result activity bounds join the initial tool insert instead of
> causing additional row/index updates. Failed retained reconciliation still keeps the committed
> source buffer for an identical retry.
>
> The owned ledger path groups small records from one source/generation into the existing
> batch-frame format, with at most 1 MiB of extra packing memory. Single or large records
> retain individual frames. The private async writer coalesces intermediate buffer
> flushes until metadata, a source seal or segment rotation; unfinished raw-only generations
> remain ineligible for recovery. Its final joined flush still syncs every segment and
> required directory before publication. Ordinary live checkpoints remain durable per batch.
>
> Fresh and resumed RAM cold builds write the existing plain `RLG1` container, deferring
> compression until canonical publication, initial live catch-up and search readiness.
> One daemon-owned maintenance thread snapshots only segments strictly below each live
> writer's current sequence; active and future segments are ineligible. It verifies the
> original, writes a sibling zstd copy, verifies decoded frame bytes/checksums/digest, syncs,
> and atomically replaces that closed segment. Source/generation metadata, logical offsets,
> frame bytes and the segment index stay valid. Concurrent readers keep their old descriptor
> or open the complete replacement. No normalization or canonical writes run in this worker.
> It targets 10% of one core with 5 ms work quanta and bounded 64 KiB copy/verification reads;
> macOS additionally uses utility QoS and its thread CPU clock, while other platforms
> conservatively pace elapsed active time. Utility priority avoids the indefinite starvation
> observed with strict background QoS on a busy host; measured pacing provides the CPU ceiling.
> Search work takes priority. Shutdown cancels pacing
> and discards any unfinished copy; warm starts rediscover remaining plain segments, without
> a persisted maintenance queue. Live writes and finite CLI ingest retain inline zstd.
> Deferred compression trades additional temporary disk space and a later read/write pass
> for removing compression from cold capture; final ledger durability is never deferred.
>
> `serve --cold-ledger-codec zstd-frames:LEVEL` (the default since 2026-09-28, at level 1;
> `--cold-ledger-codec plain` keeps the deferred pass) moves that compression into the fresh
> build's capture workers instead: each worker compresses its batch's
> finished frames into one independent zstd frame (a trailing seal stays plain), and the
> ledger writes it verbatim into an `RLZ1` segment; the ledger's own small frames — defines,
> metadata, seals, batches under 4 KiB, inline groups — are staged and leave as one zstd
> frame at the next flush or precompressed frame. A batch that reaches the ledger plain (the
> serial walk) is compressed there the same way, so the segments are byte-identical for any
> worker count and decode, segment by segment, to the plain build's bytes; rotation counts
> decoded bytes. The background pass then finds every closed segment already compressed.
> On the frozen corpus per-batch frames reach 5.3× at level 3 (a single stream per segment
> reaches 5.6×; the gap is Claude Code's many one-batch sessions) and 4.7× at level 1, and
> cost 1.45–1.6 (level 3) or 1.0–1.1 (level 1) CPU-ms per decoded MB. A flipped byte tears
> the segment, or — as in the stream container — makes a frame run past the end of the file
> and reads as a truncated tail. The resumed path uses the same codec. Level 1 was chosen as
> the default from interleaved live all-agent runs on a calm host (plain / level 1 / level 3):
> canonical ready 53.3 / 52.1 / 51.7 s on the internal disk, daemon CPU +12.5 s and +20.4 s over
> plain, 17.5 / 6.4 / 5.8 GB written by readiness, and a 15.6 / 4.4 / 3.8 GB ledger, where plain
> then needs about an hour of paced background recompression to reach 3.7 GB; on a USB SSD a
> plain ledger also made capture wait about 30 s for the ledger queue.
>
> After every runtime closes, set-based indexes/rollups, `ANALYZE`, quick/FK checks, and projection
> validation run against that RAM generation (the refold and the indexes in two transactions while
> readers are attached, §6). The named `<ledger>.staged` raw generation is then drained and fsynced;
> the canonical database is backed up to a same-filesystem private file, synced, installed by
> atomic rename, and the read router switches RAM → disk before the RAM keeper is released.
> The backup writes that private file without a rollback journal or SQLite syncs of its own
> (an interrupted copy is never installed); the explicit fsync before the rename carries its
> durability.
> Detached search stays explicitly Building and its worker remains paused until this switch; the
> writer wakes it as soon as the published projection is reopened, before any runner's live catch-up.
> The build reads one canonical snapshot and records that snapshot's search revision, so catch-up
> commits landing meanwhile are ordinary revision-stamped repairs of the new generation.
> Watchers were armed before metadata, so source suffixes written during the build feed the live
> runner after handoff. RAM is a temporary location for the one canonical projection, not a third
> representation or a recovery source. The app keeps one HTTP/WS contract across the switch.
> Canonical payload visibility is never finer than a partition whose every correlation and
> replacement boundary is proven closed inside it; exposing a partially reconciled multi-file
> runtime for cosmetically finer progress is forbidden. A runtime-admission adapter's partition is
> its whole runtime. A root-tree adapter's is the root tree, and R1 (2026-11-02) supplies the proof:
> closure is declared per adapter (`AgentAdapter::cold_admission`) and checked op by op on the
> producer through an exhaustive `IngestOp::named_session` match; a cross-tree reference binds
> both trees within a lane and fails the build closed across lanes or into a closed tree, so the
> outcome does not depend on the schedule; the only cross-tree state, usage ownership and the
> drift sample, converges in any order (§4.1.3, §3.4); an abandoned source taints its tree; and
> replacements cannot cross a tree, because sibling heals stay inside a session. A flip commits
> after every source of its tree and flips readiness last, so no session leaves `Pending` before
> its rows, tails and renumber have committed, and none is ever `Pending` again.
>
> **Cold progress (2026-09-07, protocol v16).** Observation is independent of publication.
> Metadata's atomic session count advances with each admitted identity, before ownership settlement
> publishes the adapter's complete metadata batch. A `ColdProgressObserver` reports framed payload
> at bounded record-batch boundaries; `PayloadBytes` excludes audit, anchor, and prefix rereads.
> Fresh and resumed serve populate a shared RAM `ProgressBoard` from metadata's settled ownership.
> `/api/status` snapshots that board while the writer is busy, and a project's `sessions_done`
> advances only as sessions become public: per flipped tree for a root-tree runtime (2026-11-02),
> at its admission for any other runtime, and for a resumed build, whose runtimes are not
> admitted one by one, at publication. Metadata-only parent placeholders do
> not overcount the source plan. Database/document payloads and resumed suffixes have an unknown
> byte denominator (`bytes_total: 0`); serialized records must never be divided by SQLite file size.
> JSONL byte totals remain source-size estimates, with UI clamping for delimiters and growing files.
> Recovery explicitly reports `restoring`; runtimes distinguish `preparing` and `applying` after
> input reading, and the final canonical phases distinguish `finalizing` from `publishing`.
> Each runtime row also says what its `Pending` sessions wait for on the current cold attempt,
> `RuntimeBackfill.admission_course` (2026-11-03; additive with a serde default, so
> `PROTOCOL_VERSION` stays 29): `per_tree` for a fresh build's runtime admitted per root tree
> and walked by recency (most trees open as they close, a bound or tainted one at the runtime's
> close), `at_runtime_close` for one admitted whole (a runtime-admission adapter, a truncated
> walk's fallback, the path walk, the `--experiment-cold-admission runtime` kill switch), and
> `at_publication` for every runtime of a resumed attempt, across a launch or in process after a
> pause, since it opens nothing new before it publishes. A fresh build states the requested
> course as it starts and the granted one as each runtime's setup opens (`cold_stream.rs`); a
> resumed attempt states its course before it replays. The row keeps it after the import goes
> live. It names no order, position or time; null means an older daemon or a serve path without
> a cold attempt (warm, disk-progressive).
>
> **First metadata pass** (2026-10-29): `daemon.ingest.metadata_ready_at` is the Unix-millisecond
> stamp when this process has published every active runtime's bounded metadata, including its
> public project/session lists. It is independent of phase: a fresh start can already be
> streaming earlier runtimes when the last skim lands. The stamp stays fixed through later
> stages and live work; file-meter equality is not a completion signal. Metadata-audit mode
> still exposes `metadata_ready` as its phase. Fresh, resumed, and warm starts record their
> own boundary after metadata publication; warm inventory catch-up keeps the `live` phase, which
> a warm start says before it binds its port unless its enrollment names consent the projection
> has never honoured. A host reads `discovering` with a null stamp as a first import and veils
> its lists, which a returning reader must never see.
> A failed or interrupted metadata pass leaves the stamp null. It is a process-local RAM
> observation, reset on restart, not a durable readiness flag. Canonical publication and search
> readiness remain separate. The additive protocol-27 field defaults to null when an older
> response omits it; TypeScript makes absence explicit, and consumers fall back to the older
> phase heuristic only when the field is absent. Rosetta's list veil uses the stamp while cold
> work remains active; an already-live warm catalog remains usable throughout its catch-up.
>
> **Cold pause and resume (issue #25, 2026-10-29).** Auto-started cold work owns one
> stable run. `daemon.ingest.run` adds its id, logical `index_id`, control revision,
> execution state (`running`, `pausing`, `paused`, `failed`, `succeeded`), work phase,
> progress epoch, effective runtime ids, allowed actions, and bounded error. The same
> resource is returned by `GET /api/ingestions/{id}`. This is an additive protocol-27
> field; the existing phase vocabulary and sticky `metadata_ready_at` are unchanged.
> Counters stay in the existing ingest block and are never persisted. Recovery changes
> `progress_epoch` so clients reset rate estimates when the observation baseline changes.
>
> `POST /api/ingestions/{id}/pause` and `/resume` take `{ "expected_revision": N }`,
> `X-Rosetta-Index-Id`, and a caller-generated UUID `Idempotency-Key`. Accepted changes
> return 202, satisfied/replayed commands 200, with the current run, Location,
> Retry-After, and Cache-Control: no-store. Index identity is checked before receipts;
> matching accepted keys are resolved before revision/transition checks, including
> after process restart. Conflicts use the existing error envelope plus typed run and
> revision details. Only daemon-level authority can call these routes; session grants
> are refused and both mutations use the Origin guard.
>
> The projection lock protects a sibling `<db filename>.ingestion.json` control
> receipt, atomically replaced and fsynced before acknowledgment. It holds only
> identities, state, revision, ownership binding, bounded error, and request/key digests.
> Accepted keys survive at least 24 hours; bounded capacity reserves a slot for pause
> and refuses additional controls with 429 instead of dropping unexpired receipts.
> Existing cold-stage formats remain readable and are adopted on first controlled start.
> Paused/pausing intent stays stopped across process restart; running intent recovers
> through the existing sealed-ledger path. A failed run waits for explicit resume.
>
> A pause acknowledgment is not a quiescence claim. Fresh RAM workers observe a cold
> cancellation signal separate from process shutdown, join, close their ledger writers,
> and sync retained evidence before state becomes paused. While paused, the listener, metadata
> mirror, and existing RAM reader remain available. That reader keeps what the attempt it was attached to
> left: a fresh build's flipped trees and admitted runtimes stay readable, while a cross-launch
> resume — the first
> attempt of its process, writing into the reader's RAM — leaves every session `Pending`, since its
> readiness commits only past the publication fence. In-process resume rebuilds disposable state
> behind that retained reader, rechecks current inventory, and switches at publication;
> a process restart cannot retain RAM and restores it after resume. Disk-progressive
> work pauses between committed source/slice passes after flushing its ledgers, retains
> its scheduler/cursors in-process, and rechecks admission after resume. Neither path
> captures while paused. Native bytes removed by their producer during a pause cannot
> be recovered unless they were already archived.
>
> A stop (the app's SIGINT on quit, a terminal's ctrl-c) runs the same physical barrier over the
> staged ledger once those workers have joined, before the daemon exits: at most 5 s of fsyncs
> inside the app's 10 s SIGKILL window, reported on stderr as
> `stop barrier: staged raw ledger synced elapsed_ms=…` (or why it did not finish, which never
> replaces the stop's own outcome). Staged bytes already survive a plain process exit or a
> SIGKILL; the barrier makes them survive power loss or an OS crash too (R0, 2026-11-01).
>
> Pause admission and the publication fence share one coordinator lock. A pause that
> wins prevents publication; after the fence, controls return 409
> `publication_in_progress`. The existing staged-ledger/SQLite install recovery reconciles
> a crash in that interval before controls reopen. Success releases capture to the
> ordinary live loop. This implementation exposes cold get/pause/resume only: live
> controls, manual start, discard, redo, and the full overview in
> `INGESTION_API_PROPOSAL.md` remain proposed. Metadata-audit mode and an existing warm
> projection without a cold receipt expose no cold controls.
>
> The SDK exposes `client.ingestions.get/pause/resume` and preserves pinned index,
> revision, and operation key across retries. The room displays execution state from
> its existing status poll; an optional host-owned `RoomPorts.ingestion` enables Pause
> import / Resume import. A host without that port remains observation-only. The desktop
> supplies its direct daemon client; external hosts must deliberately adopt this port
> and forward the additive run block. Their separately pinned checkout is not changed here.
>
> Detached search reports `SearchState.progress` for its unpublished generation: document counts
> during `indexing`, then `optimizing`, `validating`, and `publishing`. The denominator comes from
> the same canonical snapshot, and its atomic numerator advances every 256 documents. Progress is
> scoped to the projection epoch, reset for retries, and cleared after publication; it cannot leak
> an old full-build observation into ordinary live search repair. These observations persist
> nothing and never change either canonical or search readiness.
>
> The renderer polls status every 500 ms until canonical **and** search readiness are satisfied,
> then returns to 30-second polling (intentional consent/audit pauses use 2.5 seconds; once the
> app's roll call has its grant it asks the room, through `HistoryRoomHandle.refreshStatus`, to
> ask again at once, and an answer that still awaits consent, the grant not yet visible, is
> re-asked every 100 ms, so the import's first face does not wait out that pause). Requests
> are serial, abort after five seconds, retain the last observed progress on failure, and retry
> after one second. A compact panel above the project list describes four user-facing steps:
> discovery, reading, preparation/saving, and search. Step-local meters use real denominators;
> opaque preparation/validation work stays indeterminate. Throughput uses an eight-second window
> of observations, expires after four seconds without movement, and resets on phase changes,
> restarts, or regressing counters. Longer counter pauses distinguish an answering service from
> unchanging work counters. Errors explicitly pause the indicator instead of resetting it.
> Available projects and sessions remain selectable, aggregate figures have a separate
> `statsReady` gate, and completion briefly confirms success before the panel closes. Stage-only
> polite announcements, native disclosure controls, tabular figures, and reduced-motion styles
> keep frequent updates readable without repeatedly announcing changing counts.
>
> During a fresh import the reading step is titled “Importing your newest conversations first”,
> with “· k of N conversations readable” after it (2026-11-03): conversations are root sessions
> from the pushed catalog, N every one but metadata-only placeholders and k those no longer
> `Pending`, folded once per metadata delivery from the rows the lists draw
> (`clients/room/src/lib/conversation-readiness.ts`), so the count moves in the rows' frame, never
> with the status poll; each project card says “k of n conversations readable” (“Not reached yet”
> before any of its bytes are read). The count is drawn, never announced: the card's live regions
> say the step and each recency span reached. Under the meter a fresh build adds “Last 24 hours:
> r of t readable”, then “Last 7 days …”, over roots whose `updated_at` lies within the span of the
> reader's clock (so a frozen corpus older than a week shows none, and benches cannot see it). Past
> reading the card counts on (“Opening conversations as each agent finishes”, then “Finishing your
> archive”, or “All N conversations readable”); a root no source rosters stays Pending past every
> close, so the copy never promises that every one left opens there. A resumed build (a runtime's
> `admission_course` is `at_publication`; from a daemon that names no course, the room saw its
> `restoring` phase) reads “Finishing the import” with the catalog's count, which is 0 across
> a launch and what stayed open after a pause in-process, since it opens nothing new before it
> publishes (`clients/room/src/lib/ingest-activity.ts`). Canonical readiness can arrive while the
> phase still says publishing; the archive is installed by then, so the card moves on to search
> rather than “Saving your archive”, and an open artifact library loads its list again. The
> portfolio panel heads the projects column as soon as any project's figures land, whatever search
> is doing, with the card under its head; at the end the card collapses in place to one line,
> “Search ready ✓”, for five seconds, then its height eases to zero (it jumps under reduced
> motion), so no head swaps and the rows glide rather than jump. A Pending session's transcript says
> “Not imported yet” with the promise its runtime's `admission_course` can keep (2026-11-03),
> never a count, order, position or time: `per_tree`, “Newer conversations import first. This one
> opens here once it is imported.” (a bound tree of that runtime waits for its close, so no time
> is promised); `at_runtime_close`, “This one opens when <agent> finishes importing.”;
> `at_publication`, “The import picked up where it stopped. This one opens when the import
> finishes.”; a paused or failed run, “The import stopped before it reached this one. It opens
> once the import continues.”, with no sweeping meter. A daemon that names no course gets the
> per-tree copy, or the publication one once the room saw `restoring`. Its head band drops the
> message count and reads “Not imported yet” for the activity range. A flip under the reader
> keeps the hold and reveal below, and the transcript's polite live region then says
> “Conversation imported” once. A metadata-only placeholder reads “Transcript not available” (above its
> children: “only the conversations it started”); a real session with children whose skim
> yielded nothing looks the same and reads so until its tree flips. An open transcript during the
> import carries
> “Live updates resume when the import finishes”, since the live watcher starts after publication
> (`components/transcript/ImportState.tsx`). The catalog and the session socket announce a flip
> separately, so until rows delivered after the flip replace the empty Pending ones the
> transcript keeps its not-imported face, never “Nothing readable yet”, and asks again after 3 s if
> no resync came. A full command's disclosure maps `not_ready` by the server's message — one naming
> the import gives “available when imported · retry”, one saying saving or naming publication
> gives “still saving · retry”, any other “couldn’t load · retry” — so the daemon's two messages
> (“this conversation is still importing”, “still saving · retry”) are a contract.
>
> **DOM readiness contract (2026-11-03).** So that a probe or a scripted reader never reads copy,
> the room and the app's roll call carry inert data attributes for what is on screen: the face
> before the columns (`data-face`), each session row's import standing and stream state
> (`data-standing`, `data-stream-state`), the open session and its loader (`data-session-key`,
> `data-loading-label`), the not-imported face and its course (`data-import-face`,
> `data-import-course`), the transcript's import announcement (`data-import-announce`), the
> import card's readable conversations and their total (`data-ready-count`, `data-ready-total`),
> a search row's kind
> (`data-hit-kind`), and the roll call's state, toggles and Begin button. Each is derived from
> props and state the component already has. The full list, with every value, is the header of
> `clients/app/test/dom-contract.test.mjs`, which asserts it; copy may change, these may not
> without changing that list.
>
> **Progress validation.** Campaign `/private/tmp/rosetta-ingest-progress-20260907` retains three
> before/after fresh-serve pairs on the same read-only 200-file, 316,975,655-byte Claude/Codex
> corpus (source manifest SHA-256 `f7c85b319eeb1779a0e29f3dba39bc6be29a221cda09a082109c37b3a3b2fb93`)
> and 12-query ranked-result suite (`e8f727b1d2e12b99e25a145665019c67b5e0eb9c3d0575b64b8acfe51b89d65d`).
> All 17 normalized canonical table digests and all 120,151 search documents/ranked results match
> across six runs. With identical 50 ms diagnostic polling, the new board exposes 40–71 distinct
> project folds and search exposes 52–82 document counts per run; the baseline exposes neither.
> At the renderer's 2 Hz cadence, the short fixture yields 7–10 project observations. Baseline
> byte numerators regress at runtime completion; the new payload numerator has zero regressions.
> Median user CPU is 11.634 → 11.618 s, system CPU 1.968 → 1.993 s, and peak RSS 1,590.3 → 1,600.2
> MiB on the same M1 Max/64 GiB Mac. Wall times vary with shared-machine I/O (median full readiness
> 15.863 → 13.396 s), so this is evidence of low observation overhead, not a throughput speedup
> claim. Binary hashes, commands, full status traces, digests, and timings live in `campaign.json`,
> `serve-results.json`, `progress-analysis.json`, and `verification.json` in that campaign.
>
> The progressive read contract is intentionally asymmetric. Project and top-level-session lists,
> bounded session lookups, and timelines may read the canonical shared-memory generation. Global
> heatmap, usage, contribution, and pricing endpoints return HTTP 503 with protocol-v7 `not_ready`
> until the reader switches to the published file; search stays explicitly Building. (Pricing joined
> the gate on 2026-11-01: its coverage report reads `usage_bucket` and `pricing_version`, which a
> Bulk build leaves empty until finalization, so it used to report an empty unpriced list.) This is a correctness
> and scheduling boundary, not a loading effect: an earlier renderer launched two aggregate queries
> for each of 135 projects every five seconds, and those shared-cache readers starved the sole cold
> writer. After publication the renderer hydrates project figures with four workers and a quiet
> refresh cadence: the selected project first, then the project cards on screen, then the rest of
> the list as drawn. A project whose figures fail is asked again on its own (8 s, doubling, at most
> 2 min); it no longer holds the portfolio's veil up, which instead says how many failed and that
> they are being retried. Contribution SQL constrains the project session tree before aggregating instead
> of re-grouping the whole corpus for every project.
>
> The app also owns first-run recovery and binary selection. `pnpm dev` builds release `rosettad`
> and passes that exact path to Electron. Electron starts plain `serve`. Before any payload capture,
> a fsynced `.cold-generation.json` inside `<ledger>.staged` binds the projection/ledger names,
> enrollment, and runtime roots. An exit discards only canonical RAM. The next launch reconstructs
> it from sealed staged-ledger generations, treats a raw-only tail as unfinished, reserves that
> generation in RAM, and rereads the source strictly above it; its catch-up passes are private
> build passes like the fresh walk's, and it publishes past the same per-file imperfections.
> That resumed build writes into the canonical RAM generation the read router already targets,
> but unlike a fresh build it is not admitted tree by tree or runtime by runtime, and its catch-up
> reads to each source's end with no cut ceiling: it replays in ledger order with
> its reconciliation deferred, catches up serially, reconciles cross-file tool lifecycle, usage
> and file edits once after every runtime, and leaves provisional ordinals for finalization to
> renumber. So no resumed session is public before it is final (2026-11-01): replay
> (`RebuildOptions::withhold_session_health`) and catch-up (`stream_backfill_withholding_health`)
> return the readiness they compute instead of committing it, and every session stays `Pending` —
> listed, with no payload on any read route — until `finish_bulk_load` has finalized the
> projection and the publication fence has passed. A readiness state journaled in a replayed
> metadata batch (an older binary's resume journaled the states it had committed) is withheld the
> same way rather than applied. One transaction then commits each session's last decision
> (catch-up's over replay's; a vanished interrupted source's session `Streaming`) just before the
> backup that becomes the installed file (finalization neither reads nor writes readiness, so the
> installed projection equals one whose states were set earlier). A cross-launch resume therefore
> shows nothing readable until it publishes: a deliberate correctness fix, replacing an exposure
> of replayed sessions without their tool rows, usage or file edits. (An in-process resume builds
> in its own RAM behind the reader the paused attempt left, as described under pause.) The plain
> `rebuild` command, the fresh path, and the disk-progressive path commit readiness as before. A
> crash after ledger
> promotion but before SQLite installation remains resumable because the marker moves with the
> ledger; successful
> SQLite installation removes it last. `--restart-incomplete` remains an explicit legacy
> archive/restart command, not app startup policy. Recovery never treats RAM as durable state.
>
> A complete projection no longer re-enters the following disk-progressive scheduler. It is marked
> Live before serving, arms watchers before a bounded current-inventory skim, then performs one
> non-blocking queued-hint drain plus forced cursor-relative stat poll. Only changed/new sources
> stream, and the same effect drain feeds HTTP/WebSocket subscribers.
>
> *Amended (2026-11-28): a warm start tails first.* A warm start is live from its first answer.
> Its work then comes in two passes over the consented runtimes, in their order. First, for each
> runtime, the daemon arms the watcher, reads the cursors of the census's newest plain
> transcripts (at most 128; one statement over those paths, never every cursor:
> `rosetta_store::queries::known_sources`) and builds the runtime's one live runner from them and
> the names the census took, then catches those up: it stats each kept source once, streams the
> ones behind their committed evidence, and publishes what they committed. Nothing is read to
> decide what to tail; nothing is admitted and no session is created. A source is tailed early
> only when the census names its file, it is a plain transcript read by lines (not one an adapter
> locates elsewhere), its session is read whole (indexed) and has no other source among those
> rows, its checkpoint was written by the current normalizer, and the folder policy or selection
> keeps it (under either, only a session with no parent). `known_sources` has two modes: the
> sources a runner streams also read the writer version of the first row each projected, because
> a skim of the file's head gives it and rows that record none take the file's (Claude Code's
> records with no `version`, Copilot's `SessionStart`); the others never make that seek. Second,
> for each runtime, the daemon takes the bounded inventory skim as before, journaled into the
> runner's ledger, and hands the runner its roster and dependency index; the cursors decide what
> is new, so nothing is streamed twice. Then the metadata stamp is set, first readings run, and the
> live loop's forced catch-up drains the queued hints and polls; it reads every other source's
> evidence from its cursor row once, as before. A line appended to a known session while the
> daemon was down is therefore readable before any inventory starts: on a 30,000-session history
> whose checkpoints average 4.7 KB, 0.22 s after the write with a cold page cache, against 2.1 to
> 2.2 s when the first tail read every cursor and 7.5 s when the inventory came first. A line
> appended while the inventory runs waits for it (0.4 to 0.6 s at that size). With
> `--json --profile` each runtime prints a `warm-tail` stage line, then a `warm-skim` line, before
> `live-catch-up`. This early read is for an agent that keeps a session as one plain file: a
> Codex session, or one kept across several files, is readable once its folder has been looked
> over (a Codex warm restart at 30,000 rollouts: 7.5 s, below under the live budgets).
>
> The disk-progressive path
> remains for legacy incomplete projection resume and `--stop-after-meta`, but is superseded for a normal fresh app launch. Its listener
> and public projection exist first, consent
> precedes all reads, and every runtime is skimmed before streaming. Cold streaming then runs
> through a four-lane scheduler (live ▸ boost ▸ starter ▸ completion, round-robin across runtimes
> inside the cold lanes). Watcher hints drain into the live lane DURING the backfill, but only to
> reprioritize work inside the metadata cut; once that source's cold task has been consumed, later
> growth belongs to the live runner and cannot recreate a cold obligation. This termination rule
> lets canonical publication complete while agents keep writing. A claimed physical path no
> roster entry covers still re-runs bounded meta so a genuinely new source appears immediately.
> Virtual members of one document/database coalesce into one physical snapshot pass. The 500 ms mirror
> rewarm poll is gone: metadata effects (identity keys only, collected on every path including
> cold generations) are drained by the writer thread between passes into `Hub::absorb_meta`,
> fanning precise `/ws/meta` diffs with no polling, no second read connection pinning the cold
> WAL, and no hub mutation off the writer thread. A refresh naming many sessions (a cold
> runtime's admission names all of them) reads them in one pass: each member's own activity
> bounds once, families rolled up in RAM along the parent links — the same answer as the
> per-session family walk, which smaller refreshes keep. Every walk down a family, and every read
> of one session's children, names `session_parent` (`INDEXED BY`, driven from the parent's side;
> 2026-11-26): `ANALYZE` runs only at finalization, so a projection imported with no child
> session keeps a statistic saying the index holds one key, and SQLite then planned each walk's
> step as a scan of the session table (or an automatic index over all of it); the turn spans'
> walk also scanned the whole message table, and now seeks each member's rows. The walk up
> (`activity::ancestors`, which the mirror runs from every session a refresh touches) read every
> child row at each step through that index, and now reads each parent by its key. A warm
> start's skim read every session that way, one session at a time; it now reads the runtime's
> readiness in one statement. The index is in the base DDL every open runs and no cold load drops it; a file
> whose index was removed by hand still answers, each statement prepared without the hint.
> `crates/store/tests/parent_walks.rs` pins the list of those statements by file, with counts;
> statistics are gathered only at finalization and rebuild, so no plan may depend on them for
> this walk (2026-11-28).
> A re-skim applies only the metadata rows it changes (2026-11-26). It journals its whole batch,
> as the rebuild replays it onto nothing, but over a live projection that keeps no planned
> batches it leaves out every session upsert whose columns all equal the standing row's and whose
> title candidates would each lose to the standing title, and every project upsert whose merge
> would give the standing row back (`Store::retain_changing_metadata`, written beside the
> upserts' SQL in `apply/metadata.rs` and held to it by `tests/metadata_noops.rs`); a session
> keeps all its ops once one is kept, and a project named twice keeps both. Before, a warm
> start over an unchanged inventory rewrote every session row and its indexes in one
> transaction and noted every session for this refresh: on a 30,000-session history that apply
> alone was 2.3 s, and a stop that landed in it waited for it and for the refresh. A cold
> store's batches are replayed into other stores and stay whole; `Store::apply` still reports
> every id a batch names.
> Row effects run SCOPED during cold: each pass arms the store with `Hub::watched_sessions` (the
> open `/ws/session` subscriptions), so an open transcript receives its prioritized cold rows — appends push precise rows; a cold seal, retry sweep,
> abandon, or append renumber pushes one `SessionSwept` marker and the subscriber re-snapshots —
> while unwatched sessions pay no mutation log at all (their metadata still flows), and the live
> handoff widens the scope to every session. The cold phase itself is one named unit,
> `rosettad::engine::ColdEngine`: it settles an `IngestPlan` (projects → sessions → sources with
> census bytes, from the skims' committed ownership; unproven ownership stays honestly unassigned;
> a multi-session source is ONE planned pass) and folds pass outcomes through a `ProgressBoard`
> onto `/api/status` as per-project rows (`ingest.projects`, protocol v7) — sessions done/total
> and bytes streamed/total per project, refreshed between passes and kept current through
> mid-cold admissions. Plan, board, and schedule are RAM only, rebuilt from a skim on every run;
> durable progress remains cursors, generations, and `stream_state`. Starter AND completion passes carry a byte-governed slice budget (`--slice-budget`,
> default 1 MiB with a 24-record floor — the measured knee of the 2026-08-31 slice-sweep campaign
> (frozen 9-runtime snapshot, 5 repeats, 32k–2m grid: starter drain ~3–5 s at every budget, full
> cold drain ≈35 s at 256 KiB vs ≈19 s at 1 MiB against an unsliced ≈13 s floor, with 2 MiB
> trading starter latency for little further gain); batches are soft-capped to the slice so a slice is
> ~one transaction): a fresh source's clean prefix ACTIVATES and seals its ledger generation at
> the boundary — indistinguishable from the file ending there and then growing — so every session
> opens readable early while paused remainders requeue as ordinary append growth; app boosts run
> unbudgeted and jump both lanes, preempted by at most one slice, and a session badges Indexed
> only when its last queued task is gone. This loop is the only boost drainer: serve attaches the
> boost queue on this path alone and the loop closes it when it ends, so `POST /api/ingest/boost`
> answers `queued: false` (same shape) on the fresh RAM build, a warm start, a metadata-only audit
> and every live phase, where nothing would ever read it (2026-11-01; the room ignores the answer).
> Two bounds are explicit: snapshot-driver sources
> (SQLite/document) always stream whole because their revision identity is a whole-content hash,
> and a source that turns unclean inside a pass falls back to whole-file handling. Dirty content
> follows live-growth semantics on every cold path (decided 2026-08-31): a dirty FIRST generation
> activates its parseable rows and the session holds Streaming, never Indexed — identical sliced,
> unsliced, or rebuilt, with rebuild electing latest seals for only-dirty paths — while a dirty
> REPLACEMENT still abandons to protect the active clean generation (a private build, with no
> generation published yet, activates it, 2026-09-28), and a raw-incomplete source
> (one holding a record past the capture limit, §3.5) still abandons.
>
> A part of a ledger that can't be replayed does not refuse a finite `rebuild` (2026-12-22): the
> ledger keeps the part for good, so refusing it kept a projection on another schema closed at every
> start, with every session in it. The part is left out, and the log says how much of each kind:
>
> - a record no reader understands: the readable rows publish and the session holds Streaming, as
>   after a first build. That holds too where another normalizer version sealed the generation: a
>   rebuild is a private build, so an unclean one activates;
> - a source with raw records and no seal (its first read was interrupted, or it holds a record past
>   the capture limit): nothing of it shows, its generation is reserved, and the next start reads
>   its file from the first byte. If the file is gone, the ledger still keeps those records;
> - the torn end of a segment: every record before it is replayed, and the next start reads the rest
>   from the file. A torn segment is never written to again, so every later rebuild meets it.
>
> A rebuild still refuses where it would replace the only copy with nothing (no ledger, no runtime
> ledger, or an empty one of a runtime the old projection holds a session of), where it can't tell
> what it reads (a ledger directory it can't name, a metadata batch of a version it doesn't know),
> and where a read fails.
>
> An idle daemon appends NOTHING to the raw ledger
> (fixed 2026-08-31, found by visual QA): the rotating audit re-reads a quiet file against the
> tail checkpoint's committed content chain (checkpoint v2 — a resumable byte fold over
> `0..committed`; v1 blobs still decode and the first audit establishes their chain in place) and
> escalates to a replacement replay only on a real mismatch — the old audit forced that replay
> unconditionally, re-appending every audited file to the append-only ledger each rotation and
> sweeping its projection. Snapshot databases stat-gate: an unchanged stamp is never even opened
> (a read-only SQLite open writes `-shm` beside the source, the watcher saw the daemon's own
> footsteps, and the resulting hint loop starved the cold lanes — `-shm` is never a hint, and
> poll admissions need evidence: first sighting or movement, never presence). Passes carrying an
> audit budget still hash snapshot content whole, so a stamp-preserving rewrite is caught by the
> audit sweep. A final per-runtime audit pass, `milestone:` stdout lines
> for the budget-sweep harness (search-ready is claimed only when the detached build actually
> reached Ready), and the graceful-stop boundary close the cold phase. Interrupted commits resume
> in place. Finite `ingest` and `rebuild` stay private, validated, atomically installed, and never
> slice. Watchers are armed before scan; the initial search build gets a clean I/O window, then
> the live lane reuses the existing roster rather than re-skimming it.
>
> The accepted six-adapter frozen pair below measured that historical predecessor disk-progressive
> path, not the current normal fresh-app path. It
> used 38,998 matched files, 6,063 skims, 6,419 sessions,
> and 774,219 final messages with zero hard errors. Private atomic wall was 522.54 s. Progressive
> milestones were listener 1.19 s, lists 5.82 s, first readable 13.86 s, canonical ready 538.11 s,
> search ready 704.74 s, and total wall 704.82 s (1.349× private; gate 1.5×). Full SQLite/FK checks,
> exact normalized content-table digests, sidecar cardinality, and 100-cycle ranked-result digests
> matched. The canonical file was 4.691 GB and its detached index 3.430 GB. Diagnostic FTS5
> broad-ranked p95 was 271–380 ms versus selective-ranked p95 26.5–35.4 ms; this supports continued
> Tantivy evaluation but not adoption without relevance and product-mix evidence. Private paths,
> fingerprints, and query text remain unrecorded by policy.
>
> A 2026-08-31 visual product-path diagnostic on the current nine-runtime organic corpus found the
> renderer/shared-cache contention above: the same release/RAM path reached canonical readiness in
> 225.02 s before read isolation. After the gate, bounded hydration, and project-first contribution
> query, metadata-to-canonical took 52.36 s; combining that with the earlier 9.35 s automatic metadata
> phase gives a 61.71 s diagnostic cold-work estimate. The direct visual run was 77.64 s because it
> included manual consent. The final projection passed quick/FK checks with 134 projects, 6,553
> sessions, and 569,004 messages. These are organic measurements, not a frozen before/after pair and
> therefore not merge-admissible performance evidence; they establish the reproduced contention
> mechanism and visual/integrity gate only. Detailed measurements live in
> `docs/COLD_INGEST_IO_FLOOR.md`.

---

## 1. Lessons from spaghetti (what we keep, what we kill)

The autopsy of spaghetti (~151k LOC Rust NAPI crate + ~99k LOC TS + ~15.5k LOC Python)
directly shapes this design.

**Kill:**

| Spaghetti disease | Rosetta cure |
|---|---|
| Three coexisting data models in one 101-table schema (legacy flat, provenance plane, canonical plane) | Exactly two representations: an append-only **raw ledger** and one **canonical projection**. Nothing else, ever. |
| Duplicated parsers in Rust and TS (~20k LOC legacy TS kept as "differential oracle") | Parsers exist **once**, in Rust adapter crates. TS consumers get **generated types** from the Rust source of truth. |
| No migrations — schema version mismatch silently drops the whole DB | The DB is a **disposable projection by design**: on projection-version bump, rebuild from the ledger at disk speed. Losing the DB loses nothing. |
| `projection.rs` at 14,102 lines | Normalization lives in per-agent adapter crates; per-domain modules; CI check caps file size. |
| Consumer contract pinned by string (`spaghetti-sdk@0.7.0-local+rfc012cd`, `link:` dep) — breaks silently | A versioned wire **protocol** with a handshake, semver'd generated client package, and golden contract tests. |
| Schema drift only quarantined into `unknown_native_evidence`, invisible | Drift is a first-class fact: captured per record, surfaced in a `rosetta probe` report and a drift table. |
| Path resolution split between TS (`paths.ts`) and Rust | Agent-specific source knowledge stays in the paired `groundtruth/<agent>` data pack and `crates/adapters/<agent>` parser; the declarative layout is canonicalized once. |
| No network server — NAPI + custom `SPAG` MessagePort framing couples every consumer into the host process | One daemon, localhost HTTP/WS. Any process, any language, no build matrix. |

**Keep (spaghetti's good bones):**

- Watch-before-scan ingestion (subscribe first, then scan — no gaps), ~20 ms event
  coalescing, periodic audit sweep as a safety net.
- Per-object opaque cursors + transactional commits (its `source_objects.committed_cursor`
  / `ingest_commits` pattern was right).
- FTS5 **external-content** tables (index without duplicating text).
- The `observeSession` semantics — epoch / sequence / resync. Chopsticks already speaks
  this shape; rosetta's observe protocol keeps the same concepts so porting is a
  transport swap, not a rewrite.
- Content hashing with blake3, JSONL parsing with sonic-rs.

**The most important recon fact:** chopsticks consumes exactly **one** spaghetti API —
`observeSession`, a store-free live event stream. The 34 query methods and the SQLite
file have no external consumer. Rosetta's service surface is therefore small and
consumer-driven from day one.

---

## 2. The three layers

```
┌─────────────────────────────────────────────────────────────────────┐
│  L3  SERVICE PROVIDER                          crates: protocol,    │
│      REST /api/search, /api/sessions …                server       │
│      WS   /ws/sessions/{id}, /ws/meta  (resumable)                  │
│      WS   dedicated metrics feed                   (target)         │
├─────────────────────────────────────────────────────────────────────┤
│  L2  ADAPTERS + NORMALIZER (the runtime)       crates: core,        │
│      capture: watcher/tailers → raw ledger             capture,     │
│      per-agent parsers (raw types) designed            adapter-*,   │
│        AGAINST the common interface, with the          pipeline,    │
│        L1 ground-truth file as their spec              store        │
│      normalize ──pure fn──▶ canonical facts + analyzers             │
├─────────────────────────────────────────────────────────────────────┤
│  L1  GROUND TRUTH (dev-time evidence pipeline) data: groundtruth/   │
│      fixture farm · mock model · census · schema merge              │
│      layout manifests · facet extractors        tools/groundtruth/  │
│      watch.toml release tracking                                    │
│      PRODUCT: canonical JSON + generated HTML per captured agent    │
└─────────────────────────────────────────────────────────────────────┘
         ▲                    ▲                     ▲
     ~/.claude            ~/.codex               ~/.grok
```

Layer 1 is pure ground truth: a dev-time evidence pipeline whose finished product
is ONE canonical `groundtruth.json` plus its generated `groundtruth.html` report
per captured agent (iron rule #6). It runs no production code. Layer 2 is the
entire runtime: capture, per-agent parsers
written against the canonical model with the L1 file as their specification
(never against fixtures or intuition), normalization, analyzers, storage.
Data flows strictly upward. Consumers never reach past L3 into the store; L3
never parses agent files; L1 never knows what a "session view" is.

---

## 3. Layer 1 — Ground truth evidence

**Sourcing principle:** ground truth is derived from reproducible, authoritative sources
— agent source code, official release channels, and hermetically generated fixtures —
never from whatever agent data happens to sit on a developer's machine. Local data may
corroborate; it is never load-bearing. The per-agent sourcing strategy, fixture-farm
design, and release-watch automation live in
[groundtruth/RESEARCH_PLAN.md](groundtruth/RESEARCH_PLAN.md).

### 3.1 One data pack and one parser crate per agent

`groundtruth/claude-code`, `groundtruth/codex`, `groundtruth/grok` hold evidence only.
Production parsers live separately under `crates/adapters/<agent>`. The pair is the
single home for everything Rosetta knows about an agent:

```
groundtruth/claude-code/
├── watch.toml
├── layout.toml
├── fixtures/<version>/
├── census/
├── sources/
├── groundtruth.json
└── groundtruth.html

crates/adapters/claude-code/
├── src/raw/
├── tests/fixtures_replay.rs
└── Cargo.toml

tools/groundtruth/
├── farm.py
├── mock_model.py
├── census.py
├── model.py
└── render.py
```

### 3.2 The layout manifest

A declarative description of the agent's on-disk footprint — the answer to "what files
are stored in the agent folder":

```toml
format = "rosetta-layout/1"
agent = "claude-code"
data_root = "~/.claude"

[[streams]]
id = "transcript"
glob = "projects/*/*.jsonl"
file_format = "jsonl"
discipline = "append_only"
evidence = "fixture"
```

`layout.toml` is an authoring intermediate. The evidence pipeline folds it into
`groundtruth.json`; runtime parser tests read the canonical JSON, never the TOML
directly, so there is still only one authoritative truth surface.

Spaghetti tracked 16 Claude streams; the manifest is where that inventory lives, is
diffed, and is version-annotated. Any file the watcher sees that matches **no** stream
becomes an `UnknownFile` drift fact — new agent features announce themselves.

### 3.3 Versioned raw schemas

The per-file schemas — "for each file, what is its data schema, tracked by agent
version release":

- Raw types are **serde structs, permissive by policy**: every struct carries
  `#[serde(flatten)] unknown: Map<String, Value>`. A new field in an agent release
  never breaks parsing — it lands in `unknown` and emits a `DriftObserved` fact with
  the field path and a sample. (`deny_unknown_fields` is banned: it turns every agent
  release into an outage.)
- A declared record may intentionally be a canonical no-op because it is bookkeeping or
  duplicates an authoritative rail. That does **not** exempt it from schema checks:
  typed variants retain flatten-unknown paths, while declared raw fallbacks compare their
  keys with the embedded canonical shape. Undeclared variants are soft drift; malformed
  known variants are hard drift.
- Where formats self-stamp, version detection is **per record** — Claude Code transcript
  lines carry a `version` field; Codex rollout files stamp theirs. Where they don't,
  `detect.rs` falls back to structural heuristics. Detected version is recorded on every
  raw record.
- Variant shapes across versions are modeled as enums (`RawTranscriptLine` with
  version-gated variants), not parallel copies of whole modules.
- `groundtruth.json` is **THE canonical ground truth — one file per agent, the
  only source of truth** (`rosetta-groundtruth/1`, implemented by
  `tools/groundtruth/model.py`): stream layout, every record type with its
  strongest evidence class, every field's shape/requiredness/observation count.
  It is rebuilt by `build_canonical` from the intermediate captures under
  `groundtruth/<agent>/sources/` (fixture-derived docs per version, census-derived docs
  per date, SQLite schema dumps) — intermediates contribute, never rule.
  `tools/groundtruth/render.py` writes the committed sibling
  `groundtruth.html`; the JSON diff across a release regeneration is the drift
  review artifact and the HTML is its browsable form.
- `fixtures/<agent-version>/` holds per-version sample corpora, produced by the fixture
  farm (hermetic scripted runs against pinned agent versions — see RESEARCH_PLAN.md),
  redacted and determinized. Every fixture is replayed in CI: parse → normalize →
  golden-file compare. Adding support for a new agent version = regenerate fixtures,
  watch what breaks, extend types, commit new schema export.

### 3.4 Drift operations: `rosetta probe`

A subcommand that scans the live agent directories and reports, without ingesting:
unmatched files, unknown fields per stream (with counts and sample paths), parse
failures, and newly observed agent versions. The same detection runs continuously during
normal ingestion, landing aggregated in `drift_agg` (`drift_seen` dedupes events), never one row
per bad record: each key (runtime, agent version, stream, record kind, error code, shape) keeps a
count, first and last seen, and one sample location. The sample is the least (cursor path,
offset) any event offered, an absent path or offset sorting last, compared by path rather than
cursor id, so
fresh, interleaved, rebuilt and resumed projections keep the same sample whatever order sources
land in (`store/src/apply/drift.rs`, R1 2026-11-02). The writer keeps each cursor's path and
each key's current sample in process RAM, dropped whenever a writer transaction rolls back, so
only an event that may sort first (or a key's first event) reads its stored sample back from
SQLite. This is the standing answer to
"keep up with each agent's updates": run probe after an agent updates, refresh fixtures,
extend the raw types.

### 3.5 Runtime handoff: watcher, tailer, and raw ledger

These mechanisms consume the canonical L1 layout but belong to the production
runtime in `crates/capture`; they are described here only to make the evidence →
capture contract explicit.

- **Watcher** (`notify`/kqueue): subscribe first, then initial scan (watch-before-scan),
  with bounded hint coalescing and periodic recovery polls/audits. Every `serve` and
  `watch` runtime shares one coalesced `SourceWake`; the writer waits at most 250 ms
  once per quiet pass, then calls each runner's non-blocking `tick_ready`. An exhausted
  hint budget requests another fair pass immediately. Serve publishes committed effects
  after each runner, before visiting the next. Per-runtime stat polls remain on their
  30-second cadence; a dead watcher requests one rescan and then falls back to polling.
  The watcher drops opens, reads and read-close notifications before queueing hints or
  waking the writer, so a Linux directory walk cannot trigger itself. Explicit rescan
  flags take precedence, and write-close and unknown events still reach the runner.
  Within one bounded drain, repeated paths can reuse their roster nominations. Directory
  hints that depend on fresh file stats repeat the check.
  A tick whose stat poll falls due first settles what the watcher nominated, so a hinted line
  never waits for the walk; the poll then judges those sources against the cursors that settle
  committed, and settles what it finds with the rotating audit. The startup catch-up keeps one
  pass (2026-11-28).
  macOS names a written file only once its writer closes it, and an agent can keep its transcript
  (Codex) or its conversation's database (Antigravity) open for as long as it runs: such a write
  waited for the poll, up to 30 seconds. So every second tick, at most twice a second, also stats
  the roster's sources that moved within the last day, at most the 256 that moved last
  (`live/open.rs`, 2026-12-22): a transcript itself, and a database that is one session's own
  together with its write-ahead log, which is then read without an admission, as its membership
  cannot change. A shared database stays with the watcher and the poll. A look costs about 4 µs a
  file. SQLite syncs a commit to its log before any reader can see it, so a read in between finds
  the old content under the new size and time. A database's stamp therefore proves nothing until
  its last write is a second old, and then the database is read once more (`settled_ms`).
  A poll compares each walked roster file with its cursor's committed evidence — the
  checkpoint's normalizer version and tail-observed length — which the runner holds in RAM
  instead of re-reading and re-decoding every checkpoint (77–94 MB of JSON, mostly adapter
  state, for a large Claude root) on every pass. A fresh start seeds it from the final
  checkpoints the canonical writer committed for each closed source; a warm start, a resumed
  cold build, or any source without an entry reads its cursor row once. The runner is the
  only writer of its runtime's cursors, so it forgets a source's entry just before streaming
  it (hint, poll, admission or audit), whatever that pass commits or rolls back; debug builds
  re-derive every RAM entry from its cursor row on each poll.
  When a copied SQLite database changes stamp but a member's content and active
  generation still match, the runner batches up to 128 checkpoint updates from the
  same copy. A failed compare-and-set rolls back the batch and retries each member.
  Replay progress is credited only after commit. A changed member first flushes its
  predecessors. Selected in-place reads still finish independently.
- **Layout walks** (2026-09-27): each stream glob is compiled once when its ground truth
  loads, and matching never allocates. A walk never enters a directory below which none of
  the streams it accepts could match (`GroundTruthDoc::may_claim_below` →
  `capture::walk_pruned`): discovery and metadata admission prune with every stream, the
  live poll and `rosettad sources` with driver-backed streams only. Each layout's own globs
  decide what is pruned; shared code names no agent directory. The walk cap still counts
  accepted files only, so accepted files, their order, and truncation are unchanged; a
  pruned directory is never read, so an unreadable directory no stream can claim no longer
  fails a walk. Discovery walks all registered roots concurrently (the first failing root in
  registry order fails the census) and records each file's claiming stream on its
  `ScannedFile`, which the census and metadata admission reuse instead of matching again.
- **Census session estimates** (2026-10-29): `DiscoveryRow.sessions` counts files
  claimed by the adapter's declared `census_session_streams` during that same walk,
  before consent and without opening content. Antigravity counts its primary transcript;
  Claude Code counts main and subagent transcripts; Codex counts rollouts; Copilot counts
  session events; Grok counts updates; Kimi counts agent wires; Pi counts session files.
  Metadata, duplicate logs, and workflow journals do not add sessions. Hermes and OpenCode
  return null because their sessions live inside databases. A truncated walk also returns
  null; a complete supported walk with no transcript files returns zero. This is a file-based
  estimate including child transcripts, not a promise of the final visible session count:
  metadata-only sessions, duplicate identities, malformed files, and content-based admission
  policy can make that count differ. The wire field is additive with a serde default;
  protocol 27 is unchanged, and clients treat an older daemon's missing field as unknown.
- **Metadata skim** (2026-09-27): sources are read and skimmed by their adapter on a
  bounded pool (at most eight threads, never more than the cores) while one ordered merge
  admits their facts in inventory order, so the metadata batch and its ledger frame are
  exactly a serial skim's; SQLite snapshot sources are still read by the merge itself. A
  session cwd's repository probe runs once per metadata pass, never cached across passes.
- **Tailer**: per-file cursor = byte offset + line count + hash of a head prefix.
  The head hash detects rewrite/truncation (Claude Code rewrites files on compaction);
  on mismatch, the file re-ingests under a new **epoch**. Partial trailing lines are
  buffered, never half-parsed.
- **Record limits** (2026-09-28): the tailer captures any record one raw ledger frame can
  hold (`MAX_RAW_RECORD_BYTES`, 256 MiB less the frame's 20-byte prefix), so every captured
  record is ledgered whole; batches of ordinary records keep their 32 MiB cap, and a larger
  record is a batch of its own. The pipeline normalizes records up to
  `MAX_PROJECTED_RECORD_BYTES` (32 MiB, also the metadata skim's bound on one record and the
  default document limit). A longer JSONL record is quarantined by the pass instead: ledgered
  whole and projected as one `raw_record`/`over_projection_limit` drift fact, like a record
  type the adapter does not project, so its generation stays clean, seals and activates, and
  its session can be Indexed; replay applies the same rule by size, so a rebuild reproduces
  it, and cold, live-append and live first-generation passes agree. Only a record past the
  capture limit is *oversized*: skipped unread, never ledgered, its generation raw-incomplete
  (it abandons, and a fresh start still refuses it). A large record in flight costs about twice
  its size — the tailer's buffer, then its finished frame: one 200 MiB record raised a fresh
  start's peak footprint by about 410 MiB, alike with plain or zstd-frames ledgers and serial or
  pooled capture. The capture pool's look-ahead budgets bound what queues behind it, not the
  step that holds it.
- **Bounded metadata fallback**: the ordinary 64 KiB head + 16 KiB tail skim remains
  the default. An adapter may opt a source into a separately metered scan of complete
  records when one optional fact is still missing; the generic 128 KiB / 256-record
  ceilings remain owned by the pipeline. Claude Code uses this only for a missing main-
  session title; Antigravity uses it only when no complete checkpoint in the ordinary
  windows exposes the exact `USER Objective` section. Complete streaming remains the
  eventual convergence path for both.
- **Snapshot drivers**: `SqliteSnapshot` opens a consistent native database view;
  `DocumentSnapshot` reads one stable, bounded rewrite-in-place JSON, YAML, Markdown, or
  text document. Adapters may lower the pipeline document limit for a small native format
  (Copilot caps `workspace.yaml` at 64 KiB). Both drivers may enumerate multiple virtual
  sessions from one physical source. A member that is rewritten in place swaps generations
  like any replaced source. A member that disappears — the agent pruned it (Hermes 0.21.4
  retains 90 days by default), or the whole store is gone — keeps its last projected
  generation, exactly as a deleted JSONL transcript keeps its rows: an agent's retention
  policy never erases Rosetta's history (product decision, 2026-09-24). Its virtual cursor
  simply sees no further activity.
  - *A database's plan follows its tables (2026-11-28).* Both the metadata pass and the stream
    pass list the table names of the copy they read and ask the adapter for the plan for those
    tables (`AgentAdapter::snapshot_plan_for_tables`); `snapshot_plan`, which knows no tables,
    only says whether the stream has a plan at all, and is the answer when an adapter does not
    override the table-aware method (`None` from the table-aware method means "read with the
    contract plan", and every caller falls back to it). OpenCode is the case: its 1.x store
    (`session`/`message`/`part`) and its 2.x store (`session_v2`/`session_message`) can share one
    file, or 2.x can replace 1.x outright by renaming `session`, so a 1.x database gets the 1.x
    plan, a renamed lineage the 2.x plan, and a database holding both the mixed plan, which reads
    each 1.x session's rows plus its rows written after the upgrade and never reads the import's
    copy of a 1.x message twice. The stat gate still answers before any copy, so an unchanged
    database is never opened to learn its tables. The gate does not record which plan read a
    database: a mixed database already read under the old plan and unchanged since keeps what it
    had until its stamp moves, or until a pass admits a new member of it.
  - *Read in place (2026-11-28).* A database can also be read in place
    (`rosetta_capture::open_in_place`), for a pass that wants a few sessions of a shared database
    rather than all of them. The reader opens the agent's file read-only and never creates it (no
    `SQLITE_OPEN_CREATE`), never as a URI (no `SQLITE_OPEN_URI`, and a path that is not absolute
    is refused, since the bundled SQLite reads any `file:` name as a URI, so `immutable` or
    `nolock` cannot skip the locks or the `-wal`), sets `query_only` and the copy's 2 s busy
    timeout, and runs each read inside one deferred read transaction: the first statement takes
    the snapshot, every statement of the read sees that one committed state, and nothing is held
    between two reads, so the agent's writer waits at most one read (in WAL mode, not at all). A
    busy or locked step rolls back and runs the read again, up to the copy's own bound (400 tries,
    5 ms apart, each after up to the 2 s busy timeout: about 13 minutes under a lock another
    connection holds); past it the read is unstable exactly as a copy is. A caller that needs a
    shorter bound opens with `open_in_place_bounded`. Rows serialize through the copy's own code,
    so a revision is the same whichever way the rows were read. Opening may create `-wal`/`-shm`,
    as the copy's source connection does. The copy stays the read for a whole root; a pass that
    opens only chosen sessions reads a shared database in place by the adapter's bound statements
    (§ "Stores", each agent under a take-in). A `statement-audit` feature gives adapter tests
    `audit_statement`: the tables a statement's plan reads from end to end and the columns it
    reads, found without running it.
- **Title reconciliation**: bounded metadata emits a ranked `SessionTitle` fact instead
  of relying on file-walk order. Explicit native labels outrank generated labels, which
  outrank prompt/checkpoint-derived fallbacks; same-rank replacements preserve native
  rename behavior. Streamed title singleton rows use the same precedence and fall back
  to the retained metadata answer after a source-generation sweep.
- **Workspace settlement**: every adapter selects one primary cwd from its session header,
  metadata document, or native session table. Child sessions may inherit a proven parent cwd
  when their own metadata omits it. The meta phase normalizes that path, resolves its repository
  root without invoking Git, journals the resulting `SessionRow` and `ProjectRow`, and only then
  admits the source for streaming. Missing evidence remains `NULL`; transcript cwd changes are
  never a fallback ownership channel.
- **Raw ledger**: every complete raw record is appended with source/generation metadata
  to size-rotated segment files, checksummed with blake3, and durably flushed before the
  corresponding projection transaction. By default `rosettad` stores one runtime
  ledger at `<projection>.ledger/<agent>/`; `--ledger` overrides that root. Segments are
  self-describing and scanned incrementally during rebuild: each defines every source it
  references under a segment-local file id. Live and CLI writers number sources by first
  appearance in the segment; a fresh cold capture installs *roster keys* instead — each
  source's id is its index in the path-ordered roster, in every segment — so a batch's
  frames (one encoder, `ledger/frames.rs`) can be finished before the segment they land in is
  known — which is what lets a capture-pool worker finish a batch's frames before its
  sequencer commits them (`Ledger::append_prebuilt` writes them verbatim, exactly where the
  ledger's own framing would have put them). Readers accept any id and decode the same entries
  either way. The private cold
  ledger's worker is fed through a queue bounded by the bytes it holds (64 MiB), not by
  command count, so a batch's checkpoint and seal commands take no room from the next batch.
  *Correction (2026-09-12):* the per-`<agent>` directory is the DISCOVERED runtime's
  ledger; a supervisor-enrolled runtime of the same kind (§5.2, "Supervisor-enrolled
  runtimes") lives in `<projection>.ledger/<agent>~<digest>/`, and every runtime
  directory carries a `runtime.json` stamp naming its owner. Since 2026-09-04 the default
  container is one zstd stream (magic `RLZ1`); fresh/resumed RAM cold serve instead writes
  `RLZ1` segments of independent per-batch zstd frames (level 1 by default), which every
  reader decodes because a zstd reader concatenates frames, or, with
  `--cold-ledger-codec plain`, plain segments that are compressed after readiness as
  described above. The
  frame stream inside either container is byte-for-byte the
  plain `RLG1` one, per-frame blake3 integrity is unchanged, and readers keep both containers
  forever, so nothing is rebuilt for the format's sake. The stream flushes at every checkpoint
  — a zstd block ends, the frame does not — so the durable prefix stays decodable while the
  match window survives; rotation and close write the epilogue, and a torn or corrupt tail
  reports exactly as a plain one would. Level 3 measured on a real 9.65 GB archive: 5.56×
  overall (claude-code 5.0×, codex 5.6×, grok 8.6×) at 1.0–1.6 GB/s compress and 1.9–3.1 GB/s
  decompress on one core, all on the ledger worker thread that already owns segment IO;
  compressing frames individually would halve the ratio, and lz4 lost on both axes.
  `rosettad ledger compact` rewrites older plain segments in place under the projection lock
  (temp file, sync, decode-and-digest verification, rename; torn segments are left alone).
  Its `--level` stops at 19 and `--long` is explicit because a zstd window is a read-side
  cost as much as a write-side one: every later decoder of a segment allocates its window
  (2 MiB at level 3, 8 MiB at 19, 128 MiB for `--long` or levels 20–22) for as long as the
  segment is open, and a replay opens one per runtime.
  `rosettad ledger verify` is the read-only evidence for comparing two ledgers: per segment
  its container, disk and decoded bytes, clean or torn, and blake3 over the decoded frame
  bytes (container-independent, the digest compaction proves its copies against); per
  runtime an entry digest over a canonical encoding of every decoded entry in visit order,
  which also ignores segment boundaries, file ids and raw-batch packing. Metadata entries
  carry run-dependent values (a runtime row's `discovered_at`), so the entry digest is also
  reported split: a source digest over the raw and seal entries — what two builds of the
  same read-only inputs must share when they walk in the same order — and a meta digest. It
  also prints a *source set digest* (2026-11-02; `capture/src/ledger/verify.rs`): each source's
  raw, document (without `captured_at`) and seal entries hashed separately in entry order, the
  per-source digests folded in path order as (length, path, digest). It is equal for any
  interleaving of whole sources and still catches a dropped, duplicated, altered or reordered
  entry within a source, so it is the equality measure for root-tree runtimes, whose lanes merge
  sources in a run-dependent order. The text output adds `<runtime> source set digest <hex>` per
  runtime and `source set digest <hex>` over all of them (folded like the other root digests);
  JSON carries `sourceSetDigest`.
  Since 2026-11-12 a document entry that carries a media claim (a sent image or video) is
  hashed under its own entry kind with its claim, which is source content, so a ledger with
  no media frame keeps its digests. Those frames are also tallied by capture status, as
  counts and bytes only, never a path or content: JSON always carries
  `media: {frames, captured, capturedBytes, missing, tooLarge, unsupported,
  changedDuringRead}` per runtime and in `total`, and the text report adds a media line only
  where such frames exist. They are counted in `documents` and `documentBytes` too. The
  prefix walk now knows the `Document` tag, so a segment holding one verifies clean
  ("HTML review artifacts", *Sent media in the Document frame*).
  Each closed segment also appends one line to `<agent>/.segments` naming the sources and
  generation ranges it holds, so a read scoped to one source generation (the transcript's
  exact-command fetch) opens the owning segments instead of walking the ledger; the index is
  derived and rebuildable, and it only ever narrows a read — an unlisted segment is always a
  candidate. Two reasons this exists:
  1. **Agents garbage-collect their own data** (Claude Code's `cleanupPeriodDays`
     deletes old transcripts). Without a ledger, history — and your FTS index over it —
     silently rots.
  2. It is the **replay substrate**: re-running an improved normalizer over all history
     is a ledger scan, not a prayer that source files still exist.

---

## 4. Layer 2 — Normalizer

### 4.1 One canonical model, consumer-driven

> **Status: working hypothesis.** The model below is NOT frozen until the Phase-1
> ground-truth survey covers the full agent roster and the Phase-2 pattern synthesis
> validates these shapes against every agent's reality (§10). Spaghetti's canonical
> model was designed from Claude Code alone and every later adapter had to contort to
> fit it — rosetta does not repeat that.
>
> The current detailed hypothesis — eleven entities, the flattened message-row taxonomy,
> the discover/meta/stream ingest phasing, and the concrete SQLite DDL, checked and amended
> against 9 of 11 ground-truth packs but not yet ratified — lives in
> [`docs/canonical-model.html`](canonical-model.html) (rendered design doc, 2026-08-29).
> Where that file and this section disagree, the HTML is newer.

The canonical model is deliberately small — it covers what the three jobs need, nothing
more:

```rust
enum CanonicalFact {
    SessionUpserted(Session),     // agent kind, primary cwd/project, native id, times, status
    EntryAppended(Entry),         // typed user/agent/reasoning/tool/notice/summary body,
                                  //   parent/causal-group/response linkage, timestamps
    ArtifactUpserted(Artifact),   // todos, plans, tasks, team state
    MetricEmitted(MetricSample),  // e.g. Usage: six exclusive token buckets + pricing facts
                                  //   keyed (session, response_key), canonical flag (§4.1.3)
    LifecycleEvent(Lifecycle),    // session start/end, compaction, subagent spawn/finish
    DriftObserved(Drift),
}
```

### 4.1.1 Strict public message boundary

**Internal session exclusion (2026-09-09, schema 21).** An adapter may mark an
identified source `ledger_only` during bounded metadata normalization. Capture
still records its complete native bytes, but metadata admits no session, project,
or title for it and stream normalization emits no canonical operations. Its nullable
`ingest_cursor.session_id` retains only resumable capture progress; no dummy session,
message, asset, usage rollup, or search repair key is created. The admission bit lives
in the raw ledger's source definition so a fresh-ledger replay cannot recreate a
placeholder. On rebuild, the election pass also asks the current adapter to skim
archived opening records. Only elected generations can exclude a session; the
result suppresses its old metadata/title batches and placeholder creation across
all sibling sources, including empty metadata snapshots. The same skim tells apart
two sessions an older ledger has as one: a source that is a fork's own part of its
origin's subagent is replayed as that part, with the origin's archived row and title
under the fork, where the ledger holds the fork ("Each agent under a take-in"). And an
archived row that has a child under another root than its earliest transcript names, as
an older pass left a subagent under a fork, goes under that root. The
normalizer-versioned election cache retains these answers for parallel replay. Raw
source definitions remain unchanged, while the new projection receives ownerless
capture cursors that agree with the next metadata skim. Codex's internal guardian approval reviews use
this policy; ordinary delegated work and code-review subagents remain visible.
Rescanning an older projection without rebuilding retains its existing cursor/source
binding while capturing subsequent raw records. Reclassification happens only in a
new, validated projection, never as an in-place cursor or session migration.

> **Activation status (2026-08-30): shipped in projection schema 12.** Core types, every captured
> adapter, canonical store/search, protocol, and the client share one closed user-facing timeline
> and fixed tool vocabulary. Native input/result/payload objects remain ledger-only. Correlation,
> evidence ranking, progressive snapshots, and late joins are normalization mechanics, not public
> fields or durable SQLite facts.

A privacy-safe point-in-time audit of the nine installed runtimes classified 377,877 tool
calls. The draft native mapping covered 65.46% overall and 99.65% after excluding Codex's
opaque outer `exec` envelope. Claude, Codex, and Grok carried 2.79 GiB of native tool-result
values, validating aggressive reduction, while ID-less Antigravity calls, progressive Hermes
and Claude snapshots, missing turn/response boundaries, and request fields available only in
later records disproved the draft's two-phase/native-id assumptions. These organic measurements
corroborate the design; refreshed canonical ground truth and hermetic fixtures remain the
activation authority.

The raw ledger is the complete source record. A canonical timeline is instead a
user-facing semantic projection. These are deliberately different jobs:

- `user` means human-authored prose, not merely a native `role: "user"`; tool results,
  developer prompts, environment injections, and transport wrappers cannot become user
  messages.
- `agent` and `summary` contain human-readable prose, never serialized JSON. Reasoning is
  retained only when it is non-empty, plain, and user-visible. Redacted, encrypted,
  signature-only, and empty thinking remains ledger-only; response usage/model/timing facts
  reattach instead of disappearing with a dropped wrapper.
- Lifecycle records become a closed `Notice` union (compaction, truncation, model/mode change,
  permission request/decision, handoff, local-command output, runtime error), not arbitrary system
  text. Adapter normalizer versions invalidate old projections when native transport wrappers gain
  a new semantic projection. Generated/custom titles refine `session.title`, not the timeline.
- Attachments are typed image/document/audio/video/file references, while citations remain
  distinct bounded source/span references. Inline bytes become immutable content-addressed
  projection members; the database retains relocatable refs. Attachment-only prose rows are
  valid and do not fabricate empty text. A file an agent sent the user by path (an image, or
  MP4/MOV video; 2026-11-12) is a member too once capture has ledgered its bytes, and a path
  reference until then (§4.1.2, "Sent files").
- Every entry belongs to a deterministic causal group classified as a human turn, agent cycle,
  parent invocation, system cycle, or synthetic group. Group and optional response derivation
  (`native`, `parent_linked`, `ordered`, or `synthetic`) prevents clients from presenting an
  inferred boundary as exact source evidence. A response can also be `copied`: another session
  made it and this one holds a copy (counting rule 2, §4.1.3).

Claude's single-block assistant records use their native `apiBlockIndex` when present
(normalizer 36). One response can continue from a workflow transcript into an ordinary
subagent transcript for the same session; a counter restarted per file cannot identify its
response slots. Native positions retain gaps for hidden or absent blocks and survive
checkpoint resume. Older unstamped records keep the identity-based ordered fallback,
allocated after known positions; the unique response-block constraint remains enforced.

What the store refuses is set aside, and the rest goes on: a row whose place is taken (a
reply of older records that continues in a second file), a tool's update the tool can't hold
(a result stamped before its call, after the clock was set back). A file says the same at
every start, so an error there would keep the daemon down for good. The daemon's log names
the row or the tool and the reason, and the raw ledger keeps the record whole. Everything
else that fails (a lock, a full disk, a session that is gone, a row's ordinal) still ends the
pass.

A tool opener, progressive snapshots, and terminal update fold into one `ToolInteraction`
with a deterministic adapter correlation key, optional native id, namespace/name/provider,
evidence-backed status/timing/failure, and one closed semantic action. There are no
universal `input`, `result`, or `payload` fields. The action families are:

`file_read`, `file_list`, `file_search`, `code_lookup`, `file_change`, `shell`,
`code_execute`, `process`, `orchestration`, `web_search`, `web_navigate`, `web_fetch`,
`delegate`, `task`, `plan`, `collaborate`, `question`, `skill`, `workflow`, `schedule`,
`artifact`, `tool_discovery`, `mode`, `finding`, `notification`, `structured_output`,
`external`, and `unknown`.

Live, progressive, corrected, and out-of-order records use closed request/outcome patches
parallel to this union while normalizing. They have no text/JSON/generic variant and wait only
in bounded process RAM when their opener has not arrived. Missing fields never clear proven
facts. Evidence rank plus source order resolves corrections deterministically; duplicate
snapshots are idempotent. Only the resolved `ToolInteraction` crosses into SQLite. The store
rejects a known-family change, while an `unknown` row may upgrade once when later request
evidence establishes the registry-selected family.

Each family keeps only the data necessary to answer its user-facing question. In
particular: reads keep path/range but not file content; file changes keep path plus exactly
one canonical diff when provable but not whole old/new files, and leave create-versus-update
absent when the source cannot prove it; successful shell calls keep command/cwd/
status but no stdout or stderr; web fetches keep URL/status but no page body. A failed,
denied, interrupted, or timed-out shell call may keep a typed failure and at most 4 KiB / 40
lines of deterministic diagnostic text. User-critical large text (prose, commands, diffs,
collaboration bodies, and structured answers) becomes a content-addressed member rather
than being silently truncated. Members are verified and durably renamed before a
referencing canonical row commits; the detached search worker resolves their full text only
after that commit. They remain part of the disposable canonical projection, not a third
source of truth.

Native parsers stay permissive and drift-aware. An adapter-owned semantic projector may
narrow native values into the common union, but narrowing failure **never** fails the raw
record. Unknown extra fields never erase proven semantic fields. A known typed request
survives an unfamiliar completion: reliable status/timing may still merge, the new outcome
is omitted, and drift is recorded. Unprovable optional facts remain absent. Only an
unregistered namespace/name or an unclassifiable record emits `unknown`. Either case records one aggregated
drift shape plus bounded ledger provenance and stores none of the rejected object. Replaying
the unchanged ledger after adding a projector recovers the richer row.
Registered MCP/plugin projectors may emit at most bounded scalar display fields and resource
references; arbitrary nested JSON cannot cross the boundary.

The projector registry is versioned adapter-owned Rust code, keyed by agent, writer-version
range, namespace, and native name. Each entry has typed request/update functions plus explicit
status, search, and bounds policies. It is neither runtime JSON configuration nor another
ground-truth file. In particular, Codex `exec` becomes an honest orchestration action when no
executed-child trace exists; static JavaScript references can never fabricate child actions.

The detached search projection accepts only five semantic lanes: `prose`, `target` (path,
URL, recipient, resource), `intent` (command, query, objective, subject), `change`
(canonical diff), and low-weight `tool` (canonical kind plus native namespace/name for unknown
actions). A typed exhaustive extractor produces these lanes; the worker never traverses stored
JSON. Read bodies, successful shell output, fetched pages, success
acknowledgements, injected prompts/environment, opaque external values, and empty thinking
are neither stored nor indexed.

**Coverage is prompts and replies (product decision, 2026-09-09).** Only `user` and `agent`
rows become search documents — their prose plus attachment names and citation titles/sources.
Tool activity, thinking, summaries, collaboration traffic, and notices remain canonical and
render in the transcript but are not indexed; the extractor keeps its lanes for them so the
policy is one predicate (`rosetta_store::queries::SEARCH_KINDS`) shared by the document
visitor, the build denominator, and the legacy in-projection path, and the sidecar schema
(4) forces an index built under the broader coverage to rebuild. Measured 2026-09-09 on a
clonefile copy of the organic nine-runtime projection: 584,002 message rows become 151,705 search
documents, the published generation shrinks from 1,043,517,440 to 340,185,088 bytes, and the
forced rebuild reports `building` with live document progress from the first second and reaches
`ready` 35 s after daemon start (indexing ≈13 s, then optimize/validate/publish). Protocol clients receive
generated discriminated unions and render by their tags; key sniffing and best-effort JSON
parsing are forbidden.

The exact per-family keep/drop/search rules, nine-adapter native-name mapping, shared bounds,
target DDL, and activation tests live in
[`docs/canonical-model.html`](canonical-model.html#canonical-message-boundary), “The
canonical message boundary.”

IDs are deterministic: `SessionId = (agent_kind, native_session_id)`,
`EntryId = blake3(session_id, native_uuid_or_line_hash)`. Same input → same IDs, always —
that's what makes replay and dedupe trivial.

The `MetricSample` usage shape intentionally mirrors what chopsticks already reads from
`UsageRevisionV2Fact.buckets` (`input_tokens`, `output_tokens`,
`cache_creation_input_tokens`, `cache_read_input_tokens`).

### 4.1.2 Authored images (2026-09-09)

**Implemented.** The nine-adapter audit and remaining native-capture evidence
work are in [RESEARCH_PLAN.md §5.12](groundtruth/RESEARCH_PLAN.md#512-authored-image-audit-2026-09-09).
The interactive presentation is in
[the transcript record §06A](../clients/app/design/transcript-record.html#prompt-images).
This section owns the attachment contract. Its generated wire types, projection schema,
and affected adapter normalizer versions change together.

The unit remains one authored message: `User { text, attachments }` or
`Agent { text, attachments, citations }`. An image does not create another human
turn, response head, tool interaction, or compaction notice. Attachment-only messages
are valid. Classification happens before media extraction: an image inside a tool
result, delegated message, or injected environment does not become a human upload.

`AttachmentRef` and `ProjectionAsset` provide stored media and three reader-facing
facts: stable attachment identity for live updates; exact links from prose to images;
and a truthful tile when the
record proves an image existed but provides no usable source. The shape is:

```text
AttachmentRef {
  id: string,                       // stable within the owning message
  kind: AttachmentKind,
  label: string?,                   // source-proven reader label, if present
  name: string?,                    // filename; separate from the label
  media_type: string?,
  byte_len: u64?,
  dimensions: Dimensions?,
  message_ranges: TextRange[],       // exact mentions in final canonical text
  source: AttachmentSource
}

AttachmentSource =
  Asset { asset: AssetRef }
  | Reference { reference: ResourceRef }
  | Unavailable { reason: NotRecorded | Omitted | InvalidData | UnsupportedMedia }
```

`Asset` retains today's asset reference. `Reference` retains a bounded recorded
file/URL locator, not bytes and not a promise that today's resource matches history;
an asset cannot be nested inside that variant. `Unavailable` needs no invented URL,
file path, or asset digest. Its reason describes source evidence, never a transient
HTTP failure. Existing kind/metadata validation still applies; all new strings and
collections receive the core's corresponding scalar/id/collection bounds. A recorded
image is stored once, as its verified original bytes (2026-11-01); WebP display
renditions are a disposable cache derived from it after ingestion, and the raw ledger
keeps the native encoding. Rows normalized earlier name legacy WebP bundles, which stay
valid (see mixed representations below).

Since 2026-11-12 a `Reference { File }` on a tool row can also mean *sent, not captured*:
a file the agent sent the user by path whose bytes capture did not ledger. It carries the
file's name, declared type and recorded size, and stays what it always was, a locator and
not a promise. The same slot becomes an `Asset` when a captured frame projects (Sent files,
below). The row has only those two states. Why the bytes were not captured (missing,
changed, unsupported, too large) is in the ledger frame's status, never on the row and
never an `Unavailable` reason.

Attachment identity is derived from a stable native part identity, or a deterministic
source-block position when none exists. It is not a content digest: two uses of the
same image keep two attachment slots while sharing one immutable blob. An invalid
or omitted first image retains its slot; a later image never inherits its identity
or label. A late asset can update that same slot only through an exact source-proven
join in the same owning session/message. Joins and candidate payloads stay in RAM,
reconstructed by affected-scope ledger replay.

`label` is presentation metadata, not a parsing rule. The renderer falls back to
“Image 1”, “Image 2”, etc. when labels are absent. `message_ranges` are zero-based,
half-open Unicode-scalar ranges in the **final** canonical text (including text
externalized as `CanonicalText`); they are sorted, non-overlapping, bounded by that
text, and must not conflict across attachments. An adapter emits a range only when
the native representation proves the binding. Claude Code uses the recorded
`imagePasteIds` list in image-block order; Codex uses its native image delimiters.
Missing or ambiguous IDs leave the binding absent. No binding means ordinary text, not
an occurrence-order guess. The Markdown layer uses source positions to decorate
those spans without interpreting vendor syntax, creating nested links, or altering
code spans. A link to an unavailable slot focuses its explanation instead of opening
another image. This has a named consumer: both the transcript and full-message viewer
must open the same attachment from the same mention, including after a search landing.

**Normalization and storage (WebP pipeline 2026-10-01; recorded originals and deferred
renditions 2026-11-01).** Each native adapter recognizes its own content blocks,
transport delimiters, inline data encodings, and exact asset joins. The shared
adapter-support helper validates Base64/data URLs and MIME signatures, classifies the
image with the vendor-neutral, filesystem-free `rosetta-media` crate's header-only
`probe`, and keeps the recorded bytes as the member. Ingestion (cold, live, replay and
rebuild) never decodes pixels, resizes, encodes or enters the codec pool: a sampling
profile had put 86% of cold-import CPU in that work, with every capture worker queued on
its two codec slots. The probe runs `prepare`'s own header stage, in one shared function
and order (format allowlist, header decode, the 32-megapixel frame check, EXIF
orientation, ICC profile, the animation decoder and its limits), then counts frames from
container data alone: GIF frame descriptors, APNG `acTL` plus a chunk-header walk of its
`fcTL` frames, and WebP `ANMF` chunks. It applies `prepare`'s 32 MiB, 32 MP, 256-frame and
64 MP limits, its per-frame decoder allocation checks and its 16-bit loop-count check in
`prepare`'s order. Dimensions are the canvas after EXIF orientation, fitted to the
16383-pixel Full edge: exactly what the WebP pipeline recorded. The probed type must equal
the signature-checked MIME; the attachment's `media_type` and `byte_len` are the recorded
ones. Invalid data and oversized or unsupported inputs keep an unavailable slot
(`InvalidData` / `UnsupportedMedia`). Only what decoding or encoding alone can find
diverges: broken pixel data (a corrupt IDAT, LZW or VP8 stream, an ICO entry that disagrees
with its directory, an animation frame outside its canvas), APNG `fcTL`/`fdAT` chunks the
png reader rejects (CRC, sequence number, dispose/blend op), and an encoded rendition over
32 MiB. Such an image is now an `Asset` whose renditions answer 400, where the WebP
pipeline made it `Unavailable { InvalidData }`; with broken pixels the probe may report a
frame limit `prepare` would have reached only after the broken frame. Copilot's exact
asset joins validate the *native* MIME, byte count and digest; display metadata never
replaces that source proof.

Recorded video (2026-11-12) has its own entry points and is never an inline type.
`rosetta-media`'s `video_media_type` classifies a file from its container header alone, on
checked slices of the caller's bytes (no codec, no decode, no filesystem, no allocation),
and `probe_video` adds a display size when the header proves one.
The first box must be `ftyp`. A major brand of `qt  ` is `video/quicktime`; otherwise a
major or compatible brand in `isom`, `iso2`–`iso6`, `mp41`, `mp42`, `avc1` or `M4V ` is
`video/mp4`. Anything else is not a video here: HEIC and AVIF (image brands), WebM (no
`ftyp`), a `.mov` written without one. The brand list cannot tell an audio-only MP4 from
one with a picture, so a caller accepts a file only when the detected type equals the
declared one. Dimensions are a layout hint and never part of acceptance: the width and
height of the first track header (`moov` > `trak` > `tkhd`) that records both above zero,
found by a bounded walk of box headers and read through that header's matrix. An identity
matrix or a 180° turn keeps width by height. A quarter turn (90° or 270°: cells *a* and
*d* zero, *b* and *c* not) gives height by width, so a portrait phone recording reports
its upright shape. Under any other matrix (a scale, a mirror, a skew) there are no
dimensions, because the header alone does not prove what a player would show, and a later
track is not read in that track's place. A file whose `moov` is cut, missing or malformed
still classifies, without a size. Sample descriptions and edit lists are not read.
Adapter-support's
`presented_media_type`, `presented_kind`, `presented_limit` and `from_presented_bytes`
serve sent files only. The inline-media table (`canonical_media_type`, `from_bytes`) is
unchanged, so an inline `video/*` data URL is still `Unavailable { UnsupportedMedia }`.

Display renditions use one recipe for photos and screenshots: the Rust `webp` binding to
bundled libwebp, lossy quality 80, method 2, alpha quality 100, sharp YUV off, encoder
threading off. The raw ledger keeps the original native Base64; the projection keeps each
recorded image once as `<blake3(original)>.<png|jpg|gif|webp|bmp|ico>` (APNG is `png`).
A captured sent video is `<blake3>.mp4` or `<blake3>.mov` (2026-11-12): a member with no
rendition, never decoded by the daemon.
Every display resource is a WebP derived from its pixels, so the renderer never decodes a
recorded original. Images are fully decoded, EXIF-oriented and, for RGB ICC profiles,
converted to sRGB before resizing. The full rendition preserves the complete frame and
dimensions up to WebP's 16383-pixel edge limit; larger edges fit within that limit. No
rendition is upscaled. SIMD Lanczos3 resizing with premultiplied alpha produces these
display resources directly from the same decoded source pixels:

| Resource | Maximum pixels | Geometry | Consumer |
| --- | ---: | --- | --- |
| Rail | 160 on the longest edge | contain | viewer's bottom strip |
| Tile | 320 × 320 | centered cover | transcript row |
| Tile2x | 640 × 640 | centered cover | transcript row above 2× device scale |
| Preview | 1600 on the longest edge | contain | viewer Fit mode |
| Full | 16383 on the longest edge | contain only when required | viewer 1:1 |

Full and preview preserve GIF/APNG/animated WebP frame timing and loop count; rail and
tile resources are static first-frame posters. Limits are 32 MiB encoded input (and per
encoded rendition), 32 megapixels per frame, 64 megapixels across an animation and 256
frames; ingestion's probe enforces every one a header can show, and source data stays in
the ledger. Two process-wide codec jobs bound decode/resize/encode concurrency, in two
lanes: a foreground request (a viewer, the live-file cache) is admitted whenever a slot is
free; a background job only into an idle pool, with no job running and no foreground
request waiting. So at most one background job runs, beside at most one foreground job,
and never takes the second slot from a viewer. Ingestion never enters the pool. Live-file
`prepare()` jobs coalesce identical input bytes, with a 32 MiB compressed-result LRU; no
decoded pixel buffer is retained.

A new row names only the recorded original: one `<blake3>.<ext>` member per unique image,
with its recorded MIME and byte count and no `image_variants` map. The store materializes
and syncs every member before publishing its references; identical member bytes
deduplicate. It refuses a projection op that carries `image_variants` (renditions are never
ops), admits `image/bmp` (`BM`) and `image/x-icon` (`00 00 01 00`) beside PNG, JPEG, GIF and
WebP, admits `video/mp4` and `video/quicktime` through the kernel's `video_media_type`
(2026-11-12; the check runs on disk and in memory alike, before anything is written), and
remembers the members it wrote or hash-verified, so a repeated occurrence costs
one stat instead of a re-read and re-hash. A member pruned since is written again and one
whose type or length changed is re-verified; only a same-length overwrite of a file this
store already verified goes unnoticed until a later process verifies it. The set lives
with one open store, and publication reopens the store, so it never outlives an image GC
pass. No image table, Base64 column, rendition queue or normalization journal is added.

**Deferred renditions (2026-11-01).** Display renditions are
`<base-digest>.image-v<recipe>-<variant>.webp` files beside their base member
(`ImageVariant::file_name`; recipe 1, unchanged because the bytes are). A base is a
recorded original or the Full WebP of a legacy bundle. SQLite never references a
rendition and none is fsynced: a read accepts only a regular file whose RIFF size plus 8
equals its length (a torn or short file is a miss), and a write goes through an `.image-`
tempfile and a rename, so losing one loses nothing. Rail, tile2x and tile come from one
decode and are written as a set, tile last. When the oriented long edge is at most 1600
pixels (`rosetta_media::preview_is_full`), preview needs no downscale and is Full's
encoding: one file, hard-linked under both names (a copy where links fail). Full of a
larger image is encoded on its first 1:1 request. A rendition is byte-identical to the
same variant of the 2026-10-01 bundle for the same input, Full's 16383-pixel fit and the
reuse of Full's encoding for a variant that needs no resize included. A one-off
old-versus-new kernel comparison proved that; libwebp output is not guaranteed stable
across CPU backends, so no digest is pinned, and the comparison is re-run whenever
`image`, `webp` or `fast_image_resize` is upgraded. Committed tests
(`crates/media/src/tests/parity.rs`) pin probe/`prepare()` class and dimension agreement
and rendition/`prepare()` byte equality over an in-process synthetic corpus: GIF, APNG,
animated WebP, BMP, ICO, EXIF 1/3/6/8, ICC, an edge over 16383, alpha, an image under
160 px and a corrupt IDAT. One process-wide lock per base serializes its encodes: a
viewer takes the lock and then a codec slot; the sweep holds a slot first and skips a
locked base, so neither waits for the other.

On demand, `/api/assets/<digest>.<ext>?image=<variant>&v=1` (any of the six image member
types) answers a cached rendition on the blocking pool without a worker permit, so cached
tiles never queue behind encodes. Only a miss takes one of the four `Semaphore(4)`
permits, then the base's lock and a foreground codec slot: it reads and BLAKE3-verifies
the base, encodes the requested set (the three thumbs together, preview, or full), and
serves the bytes even when the cache write fails. `?retry=N` with N > 0 re-encodes and
replaces the cached files. Every rendition response is `image/webp` with a BLAKE3 ETag,
`nosniff`, immutable caching and 304 for a matching `If-None-Match`. `?image=full` is
encoded from pixels on every base, a `.webp` original or legacy bundle base included, so
no recorded bytes reach the renderer through a rendition URL. A missing base answers 404
(recover with a rebuild), a hash mismatch 500 with the bytes never decoded, and a base
the kernel refuses (invalid, unsupported or over a limit) 400. The plain URL is
unchanged: the verified recorded bytes with their own Content-Type, `nosniff` and
immutable caching, for opening, saving and downloading only. A video member (`.mp4`,
`.mov`; 2026-11-12) has only that plain URL, as `video/mp4` or `video/quicktime`, and
`?image=` on a video answers 400 like any non-image member
(`crates/server/tests/http/video_assets.rs`).

*Corrected (2026-11-28): the member route serves byte ranges.* This paragraph said the route
read and verified the whole file on every request and had no Range support. Since 0.1.12 the
member route (`crates/server/src/http/members.rs`) answers one byte range of a member from the
open file (RFC 9110 §14): `bytes=a-b`, `a-` or the suffix `-n`, the end clamped; 416 with
`Content-Range: bytes */len` for a range that holds no byte; several ranges, another unit or bad
syntax are answered whole. `If-Range` honours the range only for the member's strong ETag, which
is its digest; `If-None-Match` answers 304 and is weighed before any range. Every 200 and 206
states `Content-Length`, `Accept-Ranges: bytes` and the ETag. A member's content is checked
against its name once and remembered by its file stamp (device, inode, length, mtime, ctime),
trusted only while both times are at least 2 s older than that check; every request opens the
file again, so a member that left the disk answers 404 whatever was remembered. The server decodes
no media: a video's first frame is the client's to draw from small ranged reads, and no duration
is stored. The `?image=` renditions ignore `Range`. CORS exposes `Content-Range`, `Accept-Ranges`
and `ETag` to an allowed page's fetch in both access modes (`docs/AUTH.md` §3), so a page reads a
206 by `fetch`; a `<video>` element reads no CORS headers and plays a member either way. The
shared cases of `crates/server/tests/fixtures/ranges.json` hold the TypeScript client's
`parseContentRange` to the server's rules. The clients: TypeScript's
`readAssetRange(asset, { start, end })` reads one byte range (inclusive, at most 16 MiB) and
requires a 206 that covers the ask (a whole answer means the daemon does not serve ranges: the
read cancels it and throws), and `mediaAssetUrl(asset)` is a video member's address on the
daemon's own origin (mp4 and QuickTime), for a player that streams it by ranges; no address ever
carries a credential, a host adds the `Authorization` header. Swift's
`readMember(_:range:maxBytes:)` reads a stored member by byte range under every request rule of
its other reads (a 200 to a ranged ask is refused and its transfer cancelled, never taken whole);
`playableMember(_:renew:)` feeds a stored video to AVFoundation as an `AVURLAsset` at an address
of the loader's own scheme, `rosetta-member://<digest>.<ext>`, whose every byte the loader reads by
range through the client's own `URLSession`, credential header, protocol check and origin pin
(each ask read as sequential ranged GETs, the first 64 KiB and each next twice as large up to
1 MiB, so a transport that buffers a whole answer never holds more than 1 MiB); and
`firstFrame(_:maximumSize:renew:)` draws a video's first frame. For a video whose index is at its
front, the first frame of a 64 MiB member was drawn from 196,610 bytes in three GETs (65,538
through an image generator over a playable member), measured against a stub on one Mac, not over
a network. A 401 `expired` calls the host's `renew` once per GET: GETs in flight at one expiry may
each call it, and a host for which a renewal is costly shares one renewal among them. rosetta's
own app hands the room the daemon's address for an mp4 or QuickTime member.
`crates/server/tests/http/image_renditions.rs` holds the codec pool's background slot and
its other slot, and shows eight cached tiles return while the cold bases wait.

The background sweep (`rosettad::image_renditions`) starts in every serve mode after
publication and the initial live catch-up, beside ledger compression, and works only
while search is Ready, as compression does; finite `ingest` and `rebuild` never run it.
The hidden `--image-renditions on|off` flag (default on) turns it off for tests and
measurement; first views still render. One `rosetta-image-renditions` thread at macOS
utility QoS is paced to 50% of one core by its own thread CPU time, on the pacer
`rosettad::maintenance_pace` shares with ledger compression, which keeps its 10%. It
removes `.image-` tempfiles older than 10 minutes, then reads its work list on a
read-only connection that it closes before any encode: the distinct bases without a
rendition map that `message.detail` `$.attachments` and `$.event.attachments` and
`message.tool_detail` `$.attachments` name, newest session first. It reads in pages of
4,096 message ids, each one short statement with an `instr(…, '/api/assets/')` prefilter
before `json_each`, so no long read transaction holds back WAL checkpoints. The thread
reads that list at its own priority and lowers itself to utility QoS only once the list is
read: macOS throttles a utility thread's disk reads while a busier writer uses the disk,
and on a cold page cache one page's statement then waited as long as the live writer
kept writing, its snapshot open, so the writer's checkpoints folded nothing behind it and
the next stop folded the whole log. Workflow-run
and canonical-document image resources, and legacy bundles, are left to their first
view. A video member a row names is a reference like any other and never rendition work:
the sweep is handed image bases only.
A stat-only pass drops complete bases, so a warm start with nothing to do reads no
image bytes. Each remaining base gets one decode (`RenditionSet::All`: the thumbs and the
preview, plus the full link when preview is Full); Full of an image over 1600 pixels
waits for its first 1:1 view. The sweep never waits on the pool: `try_admit(Background)`
admits only into an idle pool, and otherwise the thread parks for 50 ms, checks stop and
retries. A base a viewer is making is counted `busy` and left to that viewer or the next
start. Stop is checked before each work-list page, before each base of the stat pass,
between bases, between encodes and between animation frames, so shutdown never waits for
a whole scan, and an encode in flight ends at its next frame or encode. Nothing is queued or persisted; images that arrive
later are made on first view and by the next start. A media error or hash mismatch is
`failed` and retried by the next start, a missing base is `missing`, and an IO error such
as a full disk ends the run `deferred`. Stderr receives
`{"event":"image-renditions","state":"started|finished|stopped|deferred","bases","complete","made","busy","failed","missing","files","bytes","cpuSeconds","wallSeconds","cpuBudgetPercent":50,"error"}`;
a stop before `started` emits nothing.

The adapter-support helper never reads paths or fetches URLs. Source-only references
remain references; recovering historical bytes requires separately ledgered capture. Sent
files (below) are the one such capture for media.

**Recorded tool images (2026-10-02).** `ToolInteraction.attachments` owns images
returned by a tool, including an opaque orchestration tool. Adapters classify only
their declared media fields and emit the same recorded-original `ProjectionAsset`
members as authored messages. Tool lifecycle updates and media patches have distinct
mutation indices; attachments merge by occurrence identity and evidence order.
Repeated bytes retain separate slots. A delayed binary asset corrects its existing
slot, including after a checkpoint resume. Merge evidence stays in RAM; SQLite's
existing `tool_detail` holds only the action and resolved attachment references.
Attachment collections allow up to 1,024 occurrences independently of the smaller
semantic-field list bound. No native output or new reconciliation table is stored.

**Sent files (2026-11-12).** An agent can send the user a file by path. The transcript
then names a path, a size and a type, and holds no bytes. A sent image or MP4/MOV video
becomes a `ToolInteraction` attachment in two steps.

1. *Reference and fact, in the adapter.* From transcript facts alone, the adapter attaches
   one path `Reference` per file to the tool row in one tool update (kind `image` or
   `video`, the file's name, its declared type and its recorded size) and states one pure
   fact per file, `IngestOp::PresentedMedia` (`core/src/presented_media.rs`): the session,
   the raw record's offset, the path, the recorded size, the type, the tool's correlation
   key, the reference slot exactly as attached, and the evidence of its upgrade.
   `adapter_support::presented_media::push` is the only producer. It examines the first 32
   files of a result, and a slot id uses the file's native index, so a skipped file never
   shifts a later one. It skips a type outside the eight presented types (PNG, JPEG, GIF,
   WebP, BMP, ICO, MP4, QuickTime), a zero size, an HTML path (the publication seam owns
   those), a network path, a path that does not resolve lexically to an absolute one, and a
   repeat. **A recorded path is presented as written or not at all**, because capture
   opens exactly the fact's path and a rewritten path would name a file the transcript did
   not: a backslash is a legal POSIX file-name byte, not a separator, and `..` after a
   symlinked directory is not its lexical parent. So a path holding a backslash is
   skipped, and so is an absolute path that is not already in normal form (a `.` or `..`
   segment, an empty segment, a trailing slash). A relative path is kept only when a
   working directory is supplied, both are in normal form, and the fact's path is the two
   joined by one `/`. It also skips any file whose finished fact fails
   `PresentedMedia::validate`, so nothing it emits can fail a store batch: that refuses an
   over-long path and any path that is `/dev` or `/proc` or lies under one, in any letter
   case (the default macOS volume resolves `/DEV` to `/dev`). Opening such a path can act
   on the daemon itself: `/dev/fd/N` duplicates its own descriptor N and shares its read
   offset. A skipped file gets no attachment and no fact. No file is opened.
2. *Capture and upgrade, in the pipeline.* The capture seam ledgers the file's bytes
   ("HTML review artifacts", *Sent media in the Document frame*). One pure `project()`,
   called by capture and by replay, turns a captured frame plus its fact into a
   `ProjectionAsset` and a tool update that replaces the same slot's source with that
   `Asset`, carrying the verified type, the byte count and, when the header proves them,
   the dimensions. The fact, the member and the upgraded attachment are validated before
   anything is pushed.

The store applies nothing for the fact itself; what a reader sees is the attachment. The
reference sits at mutation index `REFERENCE_MUTATION` and the upgrade of file *n* at
`REFERENCE_MUTATION + 1 + n`, directly below the two indexes reserved at the top of the
range, so a captured asset always outranks the reference it replaces. No table, column or
wire type is added and no version moves: the resolved attachment lives in
`message.tool_detail`, as recorded tool images do, and `AttachmentKind::Video` with an
`Asset` source was already on the wire.

Claude Code is the only producer today. It reads `toolUseResult.attachments[]` on a
`SendUserFile` result whose opener it remembered by name (checkpointed, at most 256 ids,
the oldest forgotten first; an opener seen again counts as the newest), that did not fail,
and that is the only `tool_result` on its line. It reads `path`, `size`
and `media_type` and nothing else, and passes no working directory, so a relative path is
skipped (`docs/groundtruth/claude-code.md` §3.1, which also records what the census does
not prove). `crates/adapters/claude-code/tests/presented_media.rs` covers the shapes.
`crates/pipeline/tests/presented_media.rs` and its submodules cover the capture, every
replay entry point, the snapshot driver, append growth and re-read passes with a
synthetic adapter, and `crates/pipeline/tests/presented_media_e2e.rs` and its submodules
cover the same paths end to end with the Claude Code adapter.

Schema 27 / protocol 26 and the seven image-producing normalizer versions land
together. Existing projections follow the established **explicit ledger rebuild**
contract, not an in-place migration: stop the daemon and run
`rosettad rebuild --db PATH` (include `--ledger DIR` if the archive uses a custom root),
then restart. Use the same enrollment file for unstamped enrolled runtimes. The rebuild
validates privately and atomically publishes before pruning unreferenced image members,
including old PNG/JPEG copies. Cleanup follows tool attachments, workflow resources,
and references inside externalized canonical documents, and is deferred if those
cannot be verified. A failed rebuild leaves the installed projection and its
referenced images intact.

**Mixed representations (2026-11-01).** Recorded originals landed with no
`SCHEMA_VERSION` bump, no `normalizer_version()` bump and protocol still 29, by design: a
normalizer bump makes every warm start re-stream all of that adapter's sources (for one
user a 21 GB background re-ingest), and a schema bump would fail every installed
projection closed, with no rebuild path in the app. So both forms are valid side by side,
in one projection and in one transcript. Rows normalized before the switch keep their
legacy WebP bundle refs (a WebP member plus four WebP leaf members), whose files stay
valid, readable and displayed. Anything the new binary normalizes (a fresh import, a
rewritten or replaced source, affected-scope replay, a rebuild) names recorded originals.
Copilot, Grok and OpenCode checkpoint states that persisted an `AssetRef` keep their
shape; a join resumed from an older checkpoint re-emits its legacy bundle ref. Core
validation, the store's rows, the server, image GC, the SDK and the room accept both forms,
through the same routes; only a new bundle *op* is refused. `rosettad rebuild --db PATH`
converts everything to originals and then prunes the old bundle members. The seven
image-producing adapters' version comments record why each version stays.

Sent files (2026-11-12) follow the same rule: the Claude Code normalizer stays at 39, and
no schema or protocol version moves. A `SendUserFile` tool row normalized before the change
keeps no attachment, and one normalized after it has a reference or an asset; both are
valid in one projection and one transcript. A row gains its attachment when its source is
next normalized (a new generation, affected-scope replay) or the projection is rebuilt.
A rebuild alone restores only what the ledger holds: with no media frame the slot is a
reference, whatever is on disk today. A source read afresh after the change (a new
generation, or the live pass that follows a rebuild) can still capture a file that exists
with its recorded size.

*Note (2026-11-05, MA-2a):* schema 30 takes the cost this paragraph avoided. Every
installed schema 29 projection fails closed on the 0.1.4 binary, and the app still has no
rebuild path: `rosettad serve` exits with `SchemaVersionMismatch`, and
`clients/app/electron/daemon-service.mjs` checks only the protocol and never runs a
rebuild. An operator or a supervisor must run `rosettad rebuild` (§ "Export, request
words and the library revision").

Image GC (`prune_unreferenced_images`) runs after a rebuild's atomic install and, since
2026-11-01, right after a fresh RAM or resumed publication, before any live runner writes
and before the sweep starts; that covers a user who deleted only the `.sqlite`. A failure
defers it in both places, and warm starts never prune. It removes an image member
`<64hex>.{png,jpg,gif,webp,bmp,ico}` that no row, rendition map or canonical document
names (a legacy bundle member a row still names is a reference like any other), and a
rendition cache whose base no row names or whose recipe or variant this build does not
make. Text, document and HTML members, `.live-images-v1/` and tempfiles are never
touched. Neither are video members (`<64hex>.mp4`, `.mov`; 2026-11-12): they are not image
bases, so the pass removes none, referenced or not, and nothing else collects them
(§11, image-member retention).
*Superseded (2026-11-28):* every member kind is collected now, not images alone: after a
reload's purge of a session that moved, after a store's rebuild, and after `rosettad rebuild` or a
fresh or resumed RAM publication, rosetta removes every member file (picture, video, PDF,
canonical document, text, HTML page) that no row, captured page or named canonical document
names, with the rendition caches this pass removes; a named document it cannot verify defers the
whole sweep, and warm starts still never sweep (§ "Stores", purge and rebuild).
Its reference walk is paged by 4,096 message ids with an `instr` prefilter before
`json_tree`, and caches that are all stale need no scan. It runs on the serve thread and
cannot be interrupted: a SIGINT during it waits for the scan, and that scan's cost on a
large corpus is unmeasured.

The generic file viewer still supports the admitted current-file read route and its
bounded mutable WebP cache. It is separate from transcript image presentation.

The adapter removes transport text only when structural evidence identifies it;
human-authored quotations of the same syntax survive. Human text blocks retain their
relative order, attachment slots retain their relative order, and the initial UI
presents images in a horizontal strip below the prompt’s text bubble. Agent replies
and full-message views use the same strip beneath their prose. That is an intentional
gallery layout, not a claim to reproduce arbitrary text/image interleaving. The raw
ledger remains available if a future consumer needs an ordered rich-content model.
Activity images come from recorded tool attachments and recorded image members in
canonical artifact/workflow/structured/external resources. One strip sits outside
both activity fold levels and keeps its DOM identity as the folds open. Transcript
thumbnails, inline image mentions and the full-message gallery accept a
content-addressed recorded original (PNG, JPEG, GIF, WebP, BMP or ICO, URL
`/api/assets/<digest>.<ext>` matching its type, no rendition map) or a complete legacy
WebP bundle; one transcript may hold both (2026-11-01). Both are drawn only through
daemon-encoded WebP: every variant of an original, 1:1 included, is
`?image=<variant>&v=1`, and a bundle keeps its own members. The renderer never decodes a
recorded original; its plain URL is for opening or saving. A path, filename, media-kind
hint, remote URL, mismatched member, or incomplete bundle cannot trigger an image
request or open the image viewer. Source-only/unavailable recorded occurrences keep
a placeholder. An asset-backed timeline-meta artifact that is a recorded image opens
through the same renditions and reads no bytes. Current-file reads cannot stand in
for a recorded transcript image; deleting the original temporary file has no effect
on an image whose bytes were captured. No arbitrary tool output or Markdown URL is
parsed into an image request.

A sent video (2026-11-12) has its own tile in the same strip. A captured one (a recorded
member `/api/assets/<digest>.mp4` or `.mov` of type `video/mp4` or `video/quicktime`, no
rendition map) is a tile with a play glyph, the file's name and its size, at the strip's
height and the video's own shape: 16:9 when its dimensions are unknown, never narrower than
1:1 nor wider than 21:9. There is no poster and no thumbnail, and the room requests nothing
for a video until the reader presses play. It then asks the host's optional
`AssetSource.mediaAssetUrl(asset)` for an address a `<video src>` can load. **A host
offers that door only for an address that honours byte ranges, and rosetta's app offers
none.** The daemon serves a member whole (a `Range` request answers 200 with every byte),
and a `<video>` loaded from such an address plays in Chromium but cannot seek: every seek
lands at 0 and no error fires for the room to fall back on (measured in this app's
Electron, 2026-11-12). So in rosetta's app, and on any host without that door, one that
answers null, or one whose address the element cannot load, the room reads the member's
bytes through the reading session's `readAsset` and plays an object URL it makes and
revokes itself, which seeks. The whole member (up to 64 MiB) is read before the first
frame and held as a blob until the tile is left. If that fails too, the tile says "Could
not play video" and offers Retry. A video that was sent but not captured keeps the tile's
shape, says "Video not captured" with its name and size, and is not a button; an image
reference says "Image not captured". A captured video the room cannot address (the host
answers no attachment address for it, or the member is not an MP4 or QuickTime file under
its digest) says "Video is not available here". A video is never passed to
`imageAssetUrl`, never opens the image viewer and is not in its gallery. Unlabelled tiles
are numbered among their own kind, so an image has the same "Image N" in the strip and in
the gallery it opens (`clients/room/README.md`; `clients/app/test/video-tile.test.mjs`,
and `video-tile.electron.mjs`, which records a short H.264 clip in the test window and
plays and seeks it through the bytes path and through a host address that answers 206).

Opening an image snapshots its visible row into the shared file viewer (2026-10-01).
For multi-image rows, a bottom thumbnail strip retains every occurrence in order,
including disabled unavailable slots; repeated asset bytes do not merge identities.
Previous/next buttons and Left/Right keys skip unavailable slots and stop at the row
ends; Home/End select the first/last available image. Switching preserves the modal,
Fit/1:1 and fullscreen state, while revealing only the selected thumbnail horizontally.
Closing restores the original opener without moving the transcript. Exact image
mentions use their owning row, including the outer activity row for folded team/peer
messages; a full-message popup opens its own image row in a nested viewer.
Transcript and gallery images use direct HTTP URLs: 320/640-pixel row tiles,
160-pixel gallery thumbnails, the 1600-pixel Fit preview, and the full-size WebP only on
1:1 (encoded on that first request for a recorded original over 1600 pixels). A tile is
`aria-busy`, in its loading style, until its rendition draws.
Content-addressed renditions use immutable browser caching. Nearby image elements
mount through continuous intersection observation and unmount offscreen; fixed tile
geometry and attachment occurrence identity remain stable. The renderer holds no
full-image Uint8Array/Blob merely to draw these tiles. The generic worktree/byte-only
viewer retains its 64 MiB dialog-owned fallback cache. Failures keep navigation and
Retry available; closing releases the viewer and visible rail resources. File formats
are not guessed from source filenames in the URL-backed viewer.

This feature adds no OCR, invented captions, or image-content search. Existing
authored prose and attachment filenames remain the search inputs; labels, source
wrappers, encoded bytes, and temporary-path transport are not injected into prose.

**Activation.** The core union, generated protocol bindings, seven affected adapters,
and shared renderer land together with projection/protocol/normalizer version bumps.
The Codex content-block facet is rebuilt from its pinned writer intermediate. The
other six use their existing canonical image fields; isolated native image captures
remain explicit watch gaps. Rebuild from the ledger; do not migrate old rows or repair
them with renderer regexes. Existing
ledgers containing inline media can recover the image without the original temporary
file. Evidence the ledger never captured cannot be recreated.
OpenCode authored prompt identities now derive from the owning native message instead
of a text part, so its old part-based prompt anchors change on replay.

Acceptance requires fixture replay for text+image, image-only, several images,
repeated bytes, missing first image, exact labels, literal markup, malformed encoding,
unsupported media, reference-only content, tool media ownership, and late/out-of-order
asset joins. Verify deterministic ids and source-generation replacement, asset durability
before publication, ledger-only replay, absence of encoded bytes from timeline/search
JSON, and no new canonical reconciliation state. The renderer must pass compact thumbnail strips and uncropped full-image
viewing at wide/narrow widths, long text with visible attachments, keyboard open/close
and focus restoration, failed-load retry, paging/search landing, light/dark themes, and
stable scroll geometry while images load. Runtime performance claims require the usual
frozen paired campaign; this implementation makes none.

`crates/pipeline/tests/warm_tool_images.rs` proves new-session warm admission, an
output arriving after restart, equality with cold ingest, image GC retention, and
ledger-only reconstruction. `recorded_tool_images.rs` exercises every established
tool-image encoding. `crates/pipeline/tests/authored_images.rs` exercises durability before publication and
rebuild into fresh assets after deleting the captured native files and original assets.
For recorded originals (2026-11-01), `adapter-support`'s `recorded_originals` tests show
normalization runs no codec job, `crates/store/tests/mixed_images.rs` and
`crates/server/tests/http/image_renditions.rs` cover a projection holding legacy bundles
beside originals, `crates/pipeline/tests/legacy_image_checkpoints.rs` resumes Copilot,
Grok and OpenCode checkpoints that hold bundle refs, `crates/rosettad/tests/image_cleanup.rs`
covers the post-publication prune, and `clients/app/test/recorded-images.test.mjs` shows
the room draws only renditions.
Adapter conformance tests cover occurrence identity, invalid/missing inputs, exact
bindings, checkpointed joins and replacement snapshots. These synthetic inputs are
tests of the pinned grammar, not substitutes for native fixture captures.
`clients/app/test/prompt-images.html` mounts the production transcript and nested file
viewer with synthetic authored-image and tool-activity cases. Run it from `clients/app` using
`npm run dev:web -- --config test/prompt-images.vite.config.ts`. It includes a one-shot
HTTP failure for Retry, inline and externally stored long-message links, an unavailable
first image and a theme switch. Opening an externally stored message reads its immutable
text member rather than presenting the saved preview as the full message.

### 4.1.3 Usage accounting and list-price USD (2026-09-22)

**Status (2026-12-22): schema 32, Claude Code normalizer 42 and Grok normalizer 14 count a reply
once, for the session that made it, and hold each cumulative counter against its own span
(rule 2 and "Reported cumulative totals" below). Schema 25 / protocol v24 added reported session
totals (2026-09-30).** James decided the four
product questions on 2026-09-22: exclusive buckets, the five new usage fields, a list-price
headline, and genai-prices plus an overlay. On 2026-09-23 he set the basis: the figure is an
estimate at each model's official per-token list price, as the provider publishes it and
Artificial Analysis and OpenRouter show it, not a reconstruction of any bill; multi-call
totals are estimated as equal requests, and dated prices stay. A nine-auditor review of every
agent on 2026-09-23 found the arithmetic exact (every record re-prices to the rollup, live
equals cold, every priced record matches genai-prices' own calculator) and the gaps in
coverage and counting; the fixes landed on 2026-09-24 with three more decisions: output an
agent never recorded is stored as unreported and counted (`unrecorded_output`), never guessed;
a session that vanishes from an agent's store keeps its last usage; a free or discounted
serving of a listed model prices at that model's list price. Still open:

- native fixture captures of the mock's `[usage]` scenario, and re-pins of the writers that
  moved during the audit (Kimi Code 2.0.2, Hermes 0.21.4, Pi 0.87.1, Copilot 1.0.88,
  OpenCode 2.x, Codex 0.155).

The frozen before/after pair is under **Performance budget** below. Per-agent bucket rules
and their evidence, including rebuilds of the real ledger, are in
[RESEARCH_PLAN.md §5.13](groundtruth/RESEARCH_PLAN.md#513-usage-accounting-audit-2026-09-22).
The concrete DDL is in [`canonical-model.html`](canonical-model.html). This section owns the
usage contract.

**What a usage record is.** One usage record describes one model request as the agent
recorded it. It rides on the response's timeline row, on a replacement `Usage` op for that
row, or on a `session_usage` sample when no response row can own it. Examples of the last
case: an invisible response, a per-session total, an extra attempt inside one response.
A timeline row that carries no usage makes no usage statement: re-emitting it (a replayed
record, or a Claude Code row whose usage travels as a `Usage` op behind it) keeps the usage
columns it already has, and usage returns to unknown only through an all-`None` `Usage` op
or the replacement generation that drops the row.
Requests without individual usage remain outside request-level coverage. A cumulative
session total can recover their aggregate usage and estimated cost (below). The product
reports an estimate, never "your bill".

**Buckets are mutually exclusive.** Every token lands in exactly one bucket, so sums never
double count and the existing `SUM` queries remain correct:

| bucket | counts | priced at |
|---|---|---|
| `input` | prompt tokens neither read from nor written to a cache | input rate |
| `cache_read` | prompt tokens served from a cache | cache-read rate |
| `cache_write` | prompt tokens written at the provider's default (≤ 5-minute) cache TTL | cache-write rate |
| `cache_write_1h` | prompt tokens written to a 1-hour cache | 1-hour cache-write rate |
| `output` | generated tokens, excluding reasoning | output rate |
| `thinking` | reasoning/thinking tokens | the model's reasoning rate, else its output rate |

A total is the sum of the six. A request's prompt size, which selects long-context tiers, is
`input + cache_read + cache_write + cache_write_1h`. `None` still means never reported,
never zero. The standards report inclusive totals: OpenTelemetry GenAI and genai-prices
put cache inside input and reasoning inside output. Langfuse and Helicone subtract at
ingestion, and so does Rosetta: each adapter maps its native fields into the exclusive
buckets using its rule in RESEARCH_PLAN §5.13, and a fixture proves the rule. A native subset
larger than its total is malformed: the adapter clamps the remainder at zero and emits drift.

**The five new usage fields** (iron rule 5 product decision, 2026-09-22):

- `cache_write_1h`: the bucket above.
- `web_searches`: server-side web search requests the provider bills per call.
- `service_tier`: closed `standard | priority | flex | batch | fast`. Absent means not
  recorded and prices as standard.
- `route`: the serving provider when the record names one that differs from the agent's
  default, as a short normalized slug (`openrouter`, `amazon-bedrock`), optionally with a
  residency qualifier (`anthropic/us` for Anthropic's US-only inference). Never a URL, key,
  or account id.
- `billed_pico_usd`: the provider's own billed amount for this request, when the provider
  reports one. Examples: xAI `cost_in_usd_ticks`, Copilot nano-credits, an OpenRouter
  `usage.cost` passed through. Amounts an agent computes from its own price table
  (OpenCode's `cost`, Pi's `cost`, Claude Code's cost state) are estimates, not billing.
  Reported session estimates have their own explicit contract below; they never populate
  `billed_pico_usd`.

Every usage record also carries `scope` (`request | aggregate`): whether it is one request
or a total the agent reports over several. Examples of totals are a Grok turn, a Copilot
shutdown interval, and a Hermes per-model session row. Pricing needs it because a long-context
tier can only be decided per request. A message row stores `usage_scope` only when it is an
aggregate, and a `session_usage` sample stores `scope`. An aggregate also carries `requests`,
its request count, when the agent reports one: Grok's `modelCalls`, Copilot's interval
`requests`, Hermes' `api_call_count`, and the number of Claude `message` passes.

**Counting rules for every adapter.**

1. *One record per request.* Cumulative counters become per-request deltas once, in the
   adapter. A counter that goes backwards starts a new epoch and counts its whole reading;
   there is no per-component reset (the pre-2026-09-22 Codex fold re-added a component's
   whole running total after any dip).
2. *Replayed history is not usage.* A row that a child, forked or resumed file copies from
   another session keeps its timeline role and drops its usage: a reply counts for the session
   that made it, and a fork counts its own replies only. The adapter decides from the record
   itself wherever the agent says enough there (Codex subagent rollouts before
   `subagent_history_start_ordinal`, Pi and Kimi Code forks, OpenCode fork copies, and Claude Code
   and Grok copies since 2026-12-22). A copied Claude reply names its maker: `requestSessionId`,
   else `forkedFrom.sessionId`, and in a subagent's file the line's own `sessionId`, which is
   otherwise the root whose folder holds the file. When the maker is another session the line
   carries no usage, no iteration sample and no unrecorded output, whichever file lands first and
   after any restart. Its rows say so (`response_derivation = 'copied'`), because its time is not
   the fork's either: a fork's file opens with its origin's turns, so a session's own work begins
   after its last copied reply, with the first prompt or reply of its own. (17 forks of 30 days,
   2026-12-22: 3.3 times the time that each line says with the copied turns, 0.2% over it by this rule.
   The rest is copied turns that ended without a reply: nothing marks those.) A resumed Grok
   subagent's file opens with the earlier one's turns, restamped and under its own session id; only
   their event id, `<session id>-<n>`, still names the maker. What is left for the store is one
   response twice inside a session tree, which
   no line says (older Claude Code subagent transcripts replay their parent's history): the
   adapter stamps every usage op of a
   response with the response's native identity (Claude Code: `message.id:requestId`) and
   the store keeps one owner per identity — the earliest-started session, then the lower
   session id (`apply::UsageOwners`) — dropping later copies on arrival. The verdict is
   order-free (R1, 2026-11-02; `apply/usage_owners.rs`, `apply/usage_claims.rs`): each owner keeps
   a touched set of every row and `session_usage` sample its records wrote, and when an
   earlier-started session's copy lands, a *Displace* undoes all of them. A row gets NULL usage
   columns, and its prior model and time come back only while it still holds what the usage wrote
   (compare-and-restore; a later message upsert's values are what a dropped copy shows, so they
   stay); a sample row is deleted. Every non-owner copy then equals a dropped copy and the owner is
   the earliest-started session whatever order the sources land in, which is what lets trees land
   in any interleaving (one source applied across Stage, resolved-row and terminal transactions
   converges the same way, since no provenance sweep ever follows a slice). Three residuals
   remain: `session.updated_at` only rises, so a displaced copy keeps a usage time that exceeds
   every other time its session reports; a message re-upsert that writes back exactly the stamp
   the usage wrote cannot be told apart and is undone too; and a row that two identities' usage
   both targeted loses its usage when either owner is displaced. The index is process-local like
   the RAM reconciliation buffer: a rebuild replays the raw ledger through it, and a daemon that
   opens a complete projection starts empty, so a copy whose origin was projected in an
   earlier run is caught at the next rebuild. Copies never persist anything (iron rule 5).
   `ApplyStats` counts every claim's outcome: `usage_identities_owned` (an identity's first
   record, or its owner's correction), `usage_copies_dropped` and `usage_copies_displaced` (a
   displacement can lower a visible session's usage later). Of the displacements that actually
   undid a row or sample, `usage_displaced_sessions` names the sessions, and
   `usage_displaced_visible` (with `usage_displaced_visible_rows`) counts those in a session that
   had already left `Pending`; a displaced owner whose records never matched anything is left out.
   A fresh build resyncs such a session when it is readable (decision U-1; status checkpoint,
   "Newest trees first"). `usage_owner_bytes` gauges the owner index's resident bytes (merging
   keeps the larger). A cold build claims as live ingest does: usage with an identity is never
   folded into its dated tool row (`FoldState::finish`) but applied behind it on the ordinary
   path. Until 2026-12-22 it was folded in unclaimed, so a cold build neither registered nor
   dropped a copy that stood on a tool row. All these counters reach the profiler and the
   `usage-copies:` line at canonical readiness.
3. *Extra attempts are separate records.* A fallback, compaction or advisor call inside one
   response (Claude `usage.iterations`) becomes its own `session_usage` sample with its own
   model.
4. *Multi-step messages sum their steps* (OpenCode step-finish parts). A message never keeps
   only its last step's counts.
5. *Internal sessions still cost money.* Usage from sessions hidden from the timeline, such as
   Codex guardian reviews, attributes to the parent session as `session_usage` when the parent
   is source-proven. Otherwise it is reported as out of coverage. The store admits only such
   samples and drift from a session-less source; they carry the hidden source's own cursor as
   provenance, so a rewrite of the review retracts them like any other generation.

**Cost is computed in the rollup, not the adapter.** Adapters extract facts only. Because
`normalize()` never sees a price, a price update never invalidates a checkpoint or forces a
ledger replay. The store prices each usage record inside the existing hourly rollup, in both
the live `rebuild_bucket` and the cold set-based fold, through the deterministic SQLite scalar
function `rosetta_list_cost(...)` backed by the `rosetta-pricing` crate. It returns pico-USD,
or NULL when the record cannot be priced. `usage_bucket` gains five columns:

- `cache_w1h_tokens` and `web_searches`, summed like the other components;
- `cost_pusd`: the list-price-equivalent cost of the priced records, NULL when none priced;
- `billed_pusd`: the sum of provider-billed amounts, NULL when none were reported;
- `unpriced_tokens`: tokens in records the catalog could not price.

A live direct write or append that projects exactly one newly inserted message into one
bucket prices only that message and sums its contribution with the recorded bucket.
SQL `SUM` preserves NULLs and integer overflow checks. Corrections, drained usage,
replacements and compound batches refold the affected buckets from the source rows.
Both paths reconcile reported totals afterward.

Any aggregate's coverage follows from those columns. It is complete when `unpriced_tokens = 0`,
partial when priced and unpriced records mix, and unavailable when `cost_pusd` is NULL with
tokens present. The transcript's per-response cost is computed at read time from the stored
facts, at tens of nanoseconds per row; it is never stored per message.

**Reported cumulative totals (James's product decision, 2026-09-30; per counter since
2026-12-22).** Consume Claude Code's `cost-state` alongside the request facts and use the higher
reported/calculated estimate per model. That choice is made for each counter over its own span,
not once for a session's whole life. A counter is a session and the time the counter started
(`startTime`): each run of the CLI counts from zero, and may write its count more than once.
`SessionUsageTotals` is one *reading* of one counter, over the session and everything beneath
it, from `since` to `ts`; `session_usage_total` keeps every reading. The adapter checks the
native session identity, ignores copies in child transcripts, and emits facts without consulting
prices. A `cost-state` line is undated: the reading's time is the latest transcript timestamp
before it (checkpointed), or the native start time. A Grok turn that took finished subagents in
is a reading too, of a counter that ran from the turn's first line to its end: its sum holds
calls the subagents' own files record, and says how many of them are the session's own
(`numTurns` below `modelCalls`).

The ordinary `usage_bucket` rows have `source = recorded` and price each request independently.
For each reading, in order, the store takes what the counter says, less what the session's
subtree recorded in the counter's span up to that moment, less what the same counter's earlier
readings already added. Only the positive rest is written, as `source = reported` rows on the
reporting session at the moment of the reading. So nothing recorded is ever replaced, and work
after a reading, or in another run, takes nothing back. Nested sessions' readings reconcile from
descendants toward ancestors. A model is one model under each of its names: catalog aliases,
and a name with its context window behind it (`claude-opus-5-5[1m]`). Cost, input, inclusive
output, cache reads, combined cache writes and search counts each follow the rule by themselves.
Thinking fills only the missing inclusive output, never adds another copy of those tokens. Known
1-hour writes retain their TTL; additional writes with no TTL use the general cache-write bucket.
A reading without an estimate of its own (Grok) has its addition priced from the catalog, as that
many equal requests; the provider's own charge follows the same rule as the tokens. The original
request facts and per-response costs remain untouched.

Until 2026-12-22 the store kept only a session's last reading and held it against everything the
session had ever recorded. A second run's small count then hid the first run's missing requests,
and every new request ate into a total that had already been shown. In the 744 sessions with a
counter measured that day it added half of what their counters know of.

Live updates (including later-arriving children), source replacement, cold folding and
catalog re-pricing all rebuild the differences; a change after a tree's last reading leaves them
alone. Only an hour that a start or a reading falls into is read request by request; elsewhere
the hourly rows say the same. Provenance retracts a replaced source's readings.
`reported_cost_adjustment_micro_usd` exposes the added estimate separately from list-price
request cost and provider billing; the app describes both parts. Unknown prices and missing
per-response output retain their coverage markers: a cumulative reading does not prove every
response complete. An addition is dated at its reading; it cannot say when the missing requests
occurred or their cache TTLs.

**Money is an integer.** Inside Rosetta every amount is integer pico-USD (10⁻¹² USD; Langfuse
stores the same unit, Helicone 10⁻⁹). Catalog rates are integer pico-USD per token, which is
exact for any price with at most six decimals per million tokens. A record's cost is then an
exact integer product, and sums never drift. `i64` pico-USD covers $9.2M per sum. The wire
carries aggregates as integer micro-USD, rounded half-up once at the boundary, which
JavaScript represents exactly up to $9 billion.

**The price book.** `crates/pricing` compiles a static table that `tools/pricing`
generates. The source is pydantic/genai-prices v2 data (MIT), vendored at a pinned commit
with its license and SHA-256, plus a repo-owned overlay. The generated table is committed, so
every price change is a reviewable diff. The same run writes the same book as a file,
`crates/pricing/src/prices.json`, one line for each price period. A book has a date, its last
change, and a hash.

- *Basis:* the model creator's first-party API list price ("API-equivalent"). Reseller
  tables (OpenRouter, Copilot, Bedrock) never feed the headline figure.
- *Exact matching only:* the pricer removes a trailing date stamp (`-YYYYMMDD`,
  `-YYYY-MM-DD`) and a context tag (`[1m]`), and the result must equal a catalog id or an
  explicit alias. genai-prices' prefix rules are not used; its `starts_with: claude-opus-5`
  would price `claude-opus-5-5` as Opus 5.
- *Dated:* each model carries effective-dated price periods (genai-prices' `start_date` and
  time-of-day windows). A record prices at the period in force at its own UTC timestamp:
  `gpt-5.6-sol` is $5/$30 before 2026-08-21, $4/$20 until 2026-11-30 and $5/$30 again from
  2026-12-01.
- *Long-context tiers* reprice the whole request when its prompt size exceeds the tier start.
  The comparison is strictly greater-than, genai-prices' convention, which encodes xAI's
  inclusive 200K boundary as 199,999.
- *Overlay:* cited additions only, in five entry kinds. `[[alias]]` adds an exact spelling
  of a catalog model (`k3` → `kimi-k3`; the dotted `claude-fable-5.1` and `claude-opus-5.5`
  that Copilot, OpenRouter and Hermes record; Kimi Code's plan ids); an alias may re-point an
  upstream spelling only by naming what it displaces. `[[model]]` adds a model genai-prices
  lacks (Grok 4.7 Fast as its own price table), with dated periods where the price changed.
  `[[patch]]` corrects or completes an upstream model's rates (Moonshot's K3 cache writes),
  because a same-id `[[model]]` would be shadowed and is rejected. `[[tier]]` and `[[route]]`
  carry multipliers, optionally dated (`from`/`until`), and a tier entry may name both
  spellings a provider accepts. A cache rate is never derived
  from the input rate unless the provider documents the multiplier. Free or discounted
  servings of a listed model alias the listed model — Grok Build's `grok-4.x-build` (xAI's
  charge equals list to the tick until a mid-August 2026 discount), OpenCode Zen's `*-free`
  ids — because the figure is what the usage would cost at list. A model with no published
  list price, such as Zen's stealth `big-pickle`, stays unpriced, and any billed amount is
  still shown. `codex-auto-review` (Codex's automatic reviewer) is a name and not a model:
  OpenAI says which model answers to it, so it costs what that model lists, GPT-5.4 until
  2026-07-29 and GPT-5.6 Luna from the 30th, dated like any price.
- *Multipliers scale tokens only:* service-tier and residency rules multiply the token cost,
  as their sources cite. Per-call search fees and per-request fees stay flat. Anthropic fast
  mode is 2× on Fable 5.2 (from 2026-11-09), Opus 5.5 (from 2026-09-22), Opus 5 and Opus 4.8
  (from 2026-05-28), and standard on Opus 4.6 from 2026-05-29 (its earlier research-preview premium is uncited, so
  those records stay unpriced); `inference_geo: "us"` is 1.1× on every Claude 4.6+ model as
  the route `anthropic/us` (from 2026-02-05). OpenAI Fast mode (Priority until 2026-07-30,
  both spellings accepted) is per model: 2× on gpt-6.3-astra, gpt-6.2-astra/sol,
  gpt-6.1-sol/terra, gpt-6-astra/sol/luna, gpt-5.6-sol/terra/luna,
  gpt-5.4, gpt-5.4-mini, gpt-5.2 and gpt-5.3-codex, 2.5× on gpt-5.5; Flex and Batch are 0.5×.
  Gemini's Priority tier is 1.8× and Batch/Flex 0.5× provider-wide. A model-specific rule
  beats a provider-wide one; a dated rule needs the record's timestamp, so an undated record
  that only dated rules could price is ambiguous.
- *Counted aggregates:* an aggregate with a request count is estimated as that many equal
  requests. Each carries the average prompt, which selects the long-context tier, and a
  per-request fee applies once per request. On James's Grok history this estimate is about
  $2.3K, against $1.4K at base rates and $2.9K if the summed prompt picked the tier.
- *Unpriced, never zero:* the causes are an unknown model, no price period at the timestamp,
  an unsupported tier or residency, a non-zero bucket without a rate, and an uncounted
  aggregate whose prompt tokens exceed a tier start. A record without a time is ambiguous on a
  model whose price changed, or when only a dated tier or route rule could apply. Usage ops
  write that "no time" as `ts = 0`, which the store never prices as 1970-01-01. The resolver
  also reads Amazon Bedrock's inference-profile grammar (`us.anthropic.claude-opus-4-6-v1:0`
  is `claude-opus-4-6`) and treats a leading `@` (Cloudflare's `@cf/…`) as a prefix, not a
  version suffix.
- *Unrecorded output:* a streamed response that never got its final usage record has a known
  prompt and an unknown output (Claude Code writes a 1–99-token placeholder on every block
  record and the real figure only on the last; 15.7% of James's responses, 30% in September
  2026, never get it). The adapter stores such an output as not reported, never the
  placeholder and never a guess (decision, 2026-09-24); the record prices for its prompt, and
  `usage_bucket.unrecorded_output` counts these records so every aggregate holding one reads
  as partial, a lower bound. The transcript head marks the reply the same way.
- *Version:* `pricing_version()` is the date and hash of the book in use, plus the
  calculator's revision, bumped with any change to what a record costs under an unchanged book
  (3: dated tier and route rules, Bedrock and `@` spellings). The hash covers the whole file,
  so any change to a table re-prices projections.
- *A newer book while the daemon runs:* `POST /api/pricing` takes a price file as its body. The
  daemon checks it, puts it in use, and keeps it as `prices.json` beside the projection, where
  the next start finds it before any store opens. The built-in table is the floor: the newer of
  the two is used. A file is refused, and the book in use stays, when it does not parse, its
  hash is not that of its text, it is not newer or is dated more than a day ahead, it has lost
  a name, or it holds a price of zero, no price where there was one, or a price ten times or a
  tenth of the one in use, at any moment either book names. The file is not signed: a forged one
  could show a wrong estimate and nothing more. A true tenfold change therefore reaches people
  with a release.
- *Keeping the file current:* every six hours `.github/workflows/prices.yml` runs
  `tools/pricing/update.py`. It reads three public lists (genai-prices, models.dev, LiteLLM)
  and changes the file on the branch `prices` where two of them say the same, each changed
  model in a commit of its own. A price that moved gets a period from that day; a price or a
  model nobody knew is taken to have been so before. These change nothing and become an issue:
  what no two lists agree on, a move to ten times or a tenth, and a step this repository dated
  ahead that the lists still deny in its first week (on 2026-12-01 two of them kept GPT-5.6
  Sol's old price until 15:49 UTC). Tier and route multipliers, search fees and models priced by
  the hour stay as this repository has them. When its own book changes, the job starts from
  that and carries over what it has found since genai-prices was last taken. It never takes a
  name or a price away, because a daemon refuses a file that has lost one: a wrong price is
  corrected by stating the right one, not by removing it. Before it publishes, it asks the
  daemon's own check, for a daemon with the built-in table and for one with the last published
  file (`crates/pricing/examples/takes.rs`): a daemon that refuses one file refuses every later
  one that keeps the fault.
- *Coverage report:* `/api/pricing` lists every model in the open projection with unpriced
  usage — id, tokens, first and last hour, and whether the id is unknown to the catalog — so
  a model launched yesterday shows up the day it is first used, before anyone notices a low
  figure. Re-vendor genai-prices weekly and on any unknown id; the vendored copy went stale
  by one day when Opus 5.5 launched (3.49B tokens, $1,061, unpriced for a day). Like the
  other aggregates it answers 503 `not_ready` while a fresh RAM build is unpublished: the
  rollup it reads does not exist before finalization, and an empty list would read as
  complete coverage.

**Re-pricing never replays the ledger.** `projection_state.pricing_version` records the
pricing version the rollup costs were computed with. A writer compares it with the book in use
when it opens a complete projection and on each tick of its live loop. On mismatch, one
transaction recomputes the cost columns from the stored facts and stamps the new version; this
took about 0.65 s for 327,520 usage rows on the 2026-09-11 corpus (diagnostic). A connection
prices by the book it was bound to and stamps that book's version, so no rollup mixes two: a
cold build that a new book overtakes finishes by its own and is priced again once it is live.
Until then `/api/spend` prices what it reads beside the hour rows by their book too.

**Pricing runs only for consumers that use it.** The general message decoder reads and
validates stored facts without computing USD. Transcript pages, exact-row lookups, team
timelines and report work explicitly add row costs; live mutations and usage rollups retain
their existing pricing. Search document builds/repairs, task/plan metadata, file targets and
Workflow attempt summaries skip the calculation because their outputs do not contain costs.

**Metadata readiness does not imply usage readiness.** The bounded metadata phase admits
session/project identities, titles and ownership, before complete transcript records are
streamed. Accurate cold totals need the streamed usage records, per-request model/tier facts,
and cross-file duplicate reconciliation. Moving that scan into metadata would delay metadata
readiness and duplicate stream work. A completed projection already serves stored totals on
warm startup; a fresh projection keeps aggregate readiness at final publication. Earlier
partial totals would need explicit coverage semantics and a writer-produced snapshot so
aggregate readers do not contend with cold ingestion.

**The headline is list-price equivalent.** The app leads with one basis across every agent:
what the recorded usage would cost at API list prices. Most usage runs on subscriptions, so
there is no bill to compare against. Provider-billed amounts appear as a secondary figure where
present. Partial or unavailable coverage is always visible — the `+` marker on any figure that
is a lower bound, `n/p` on a reply with usage but no priced part, the treemap's note for
projects it cannot size — and unpriced usage never reads as $0.

**Aggregates attribute a session tree to its root.** The heatmap, per-model days, hour
profile and lifetime contribution all scope the same way: every member of a tree whose root
belongs to the project, provided any member of the tree has been indexed. A subagent that
resolved another cwd still counts for the project its parent ran in, and a root whose own
transcript is gone (Claude Code's 30-day cleanup left 538 such roots) still carries its
indexed subagents' $277. The two paths can no longer disagree.

**One spend read (2026-12-22; protocol 30 still).**
`GET /api/spend?since_ms=&until_ms=&step_ms=&sessions=&split=kind&members=&worked=` answers
what root sessions and their subagents used and cost: each one's whole life, and its part of a
window by model and, when asked, in steps, by member, by kind and with its working time
(`rosetta_store::spend`). It adds no schema.

- *Where a figure comes from:* a session's whole life is its `usage_bucket` rows. They also
  answer each hour that lies whole inside the window and inside one step. The window's edges,
  finer steps and the split by kind read the usage records of just those hours, through the two
  `*_bucket_key` indexes, and price them as the hour rows were. What a saved total adds is no
  record: it is one amount, in the step that holds the moment its row names.
- *The parts add up:* what was read is one cell per member, step and model, and every figure is
  a sum of cells. Dollars are rounded once, in the cells: a running total of the exact amounts
  is written in micro-USD, and a cell gets what that total grew by. So steps, models, members
  and kinds each add up to the figure above them to the micro-dollar, and the window's own
  figure is the same however it was split. A part's can differ by some micro-dollars between
  two asks that split differently.
- *By kind* there are five parts: input, cache write (both lifetimes), cache read, output with
  thinking, and `other`. Web searches, per-request fees and a saved total's one amount belong
  to no token kind; without them the kinds would not add up.
- *Members* are the root, then the subagents that hold anything in the window, the costliest
  first (then by tokens). After 40, the rest are one last member, `others`: a session on the
  reference machine has 3,443.
- *Unknown is never zero:* a cost is absent only where tokens were used and none has a price.
  `unpriced_tokens` or `unrecorded_output` above 0 makes the figure beside it a lower bound.
- *Working time* is each turn's first to last moment, by the outline's own opener rule, laid
  over each other, so subagents side by side count once. It is the one figure whose members do
  not add up to the whole, and it is not `/api/activity`'s groups.
- *Bounds:* steps of a second or longer and at most 10,000 in a window; at most 256 named
  sessions, and 1,000 answered, the newest activity first. A store that is still being built is
  left out and `truncated` says so, also when a named session was not found and may be in it;
  with none built the answer is 503 `not_ready`. The route spans sessions, so a grant never
  opens it.
- *What it costs:* one statement reads the hour rows of a whole tree and one the records of its
  cut hours, however many subagents it has. On 30 days of sessions (a 1.3 GB store for Claude
  Code) a usual session's totals take 0.2 ms, and those of the largest tree, 3,446 members and
  49,665 records, 20 ms; its last day in 5-minute steps 28 ms. The split by kind reads every
  record of a session's whole life, about 3 µs each, and working time every message row, about
  1 µs each: together 4 ms for a usual session and 0.2 s for one with 50,000 records. A reader
  that asks for them after each `usage_moved` should wait longer as its session grows.

**`usage_moved` on `/ws/meta` (protocol 30 still).** It names a root session whose usage, or the cost
of it, is another figure now, its subagents' included. It carries no figure: a reader asks
`/api/spend` again.

- *Raised where the hour rows are written:* `MetaEffects::usage` holds the sessions whose
  `recorded` rows or saved totals hold other values than before the batch. A prompt or a record
  read twice says nothing. Claude Code's `cost-state`, a reply's final record and Antigravity's
  samples change no row of the metadata mirror, so before this no reader heard of them.
- *Named by root:* the hub maps each session through its merged view. A session that comes under
  another root, or that another store now owns, names every root whose sum it changes.
- *`root_session_id: null` stands for every session:* after a build is published or a store
  joins, after stored usage is priced again, and after each `resync`, because the moves queued
  before it are gone and its snapshot carries no usage.
- *At most twice a second:* each socket says a first move at once and holds the next ones for
  half a second, so a root is named once for all of them and the last move is always said.

**Protocol v21, then v22, then v23.** `TokenSnapshot` gains the new fields, v22 adds
`requests`, and v23 adds `unrecorded_output` beside every spend figure and the coverage report
on `/api/pricing`.
Heatmap days, model days, hour totals
and contribution rows gain `cost_micro_usd`, `billed_micro_usd` and `unpriced_tokens` beside
`tokens`, so contribution rows can be ranked by spend. Timeline responses carry each
response's read-time cost. `GET /api/pricing` reports the book in use (its version, its date,
and whether it is the built-in one), its sources and coverage.

**Performance budget.** Diagnostic measurements on the 2026-09-11 projection, taken on a loaded
M1 Max: pricing costs 36–39 ns per usage row. The cold fold grows by 68–72 ms, from 545–582 ms,
and the busiest live bucket rebuild from 217 to 260 µs.

Cold profiling also distinguishes closed-plan preparation, reconciliation-tree cleanup,
complete bulk finalization, and publication's RAM release/reopen. Reconciliation preparation
and cleanup sit outside the canonical SQL timer, inside the enclosing apply timer. Consumed
source batches now release incrementally inside closed source application rather than in a
separate post-reconciliation destruction phase.
`serve --json --profile` emits discovery timing and a `serve-cold` profile at canonical
readiness, before live catch-up changes the counters, and per-runtime `census` and 1 s
`memory-sample` events (see "Cold-build measurement" in the status checkpoint at the top).
Detached search readiness is a later boundary and must be measured separately; `--ticks 0`
does not guarantee it completes.
The `live-catch-up` stage exposes the handoff; the search worker was woken at publication and
builds beside it. Its
`live poll time` contains filesystem walking and committed-evidence lookups, with separate
nested timers, a count of physical sources considered, and `live poll cursor reads` for the
sources whose cursor row had to be read and decoded; `live hint mapping time`, `live admission
time` and `live stream time` split the rest of a tick. Inventory-only layout streams
do not consume the live poll's stat work or source cap; admitted path lookup uses one
temporary index per poll. Watcher hints, cursor-relative recovery, snapshot membership,
normalizer expiry, and rotating audits retain their existing semantics.
The deferred partial `message_searchable(id, type)` index contains only the same user/agent
kinds selected by the search visitor. It covers the build's exact document count and supports
its id-ordered scan, avoiding a progress-only pass over the much larger message payload table.
It is built with the other cold secondary indexes and maintained normally in live mode;
query-plan tests bind it to the production search-kind predicate.

The frozen cold-ingest pair is campaign `usd-cost-abba3-2026-09-22`:

- *Setup:* `main` e8d907a against this branch, both release builds. The command was
  `rosettad ingest --agent claude-code --agent codex` at `nice 10`, run ABBA three times.
- *Corpus:* the read-only 750-file synthetic corpus, manifest sha256 `ed8d6a521b44763f…`.
- *Machine:* an Apple M1 Max (10 cores, 64 GiB). Other work kept the load average between 60
  and 400 throughout.
- *Logical counts* are equal: 315,168 messages and 2,464 buckets. The branch adds 472 usage
  samples, and its token total is 0.26% lower because thinking is counted once.
- *Medians:*
  - CPU time (user + sys) went from 35.4 s to 36.4 s (+3.0%).
  - Wall time went from 50.2 s to 49.8 s, within noise.
  - The set-based bucket fold went from 1.10 s to 1.35 s.
  - The projection file stayed at 672 MB.

The pair also caught a cost. Claude checkpoints were keeping each response's full usage snapshot,
which grew them by 50%. A live append rewrites the file's whole checkpoint, so that cost
recurs at runtime. They now keep a 64-bit fingerprint instead, and end 4% smaller than before.

The audit fixes (schema 24, 2026-09-24) were paired the same way, campaign
`audit-fix-abba3-2026-09-24`: `main` b85866d against this tree, the same corpus, command and
`nice`, ABBA three times, load average 33 to 455. Logical counts are identical on both sides
(315,168 messages, 2,464 buckets, 472 samples, the same token total: the corpus has no cross-file
copies and no placeholder responses). Medians: CPU time 38.0 s to 39.8 s (+4.8%); wall 60.2 s to
60.6 s, within noise; the bucket fold 1.37 s on both; canonical apply 15.5 s to 15.8 s; peak RSS
1.27 GB to 1.48 GB, the process-local usage-owner index plus the Claude adapter's per-response
state; the projection 672 MB to 688 MB, usage now on rows plus the `session_root` index;
checkpoints 44.0 MB to 48.8 MB. On the real 2026-09-23 ledger the checkpoint growth is 2.4%:
Claude Code +1.8%, Codex 1.47 MB to 2.33 MB for its per-file thread, parent and last-record
state, Grok unchanged.

**Prior art.** genai-prices (dated prices, the exactly-one-bucket rule), LiteLLM's Rust
`litellm-cost` (a compiled plan with explicit prompt-convention and threshold policies, and
Missing ≠ Null ≠ 0), Langfuse and Helicone (exclusive storage, integer money, cost stored at
ingestion), ccusage (the Codex request rule and replay skipping) and agentsview (dated rates and
integer microdollars priced from stored raw usage).

### 4.2 Normalization is a pure, versioned function

```rust
fn normalize(&self, raw: &RawRecord) -> Vec<CanonicalFact>   // no IO, no clock, no rand
```

Each adapter stamps a `normalizer_version`. Determinism + the ledger buys the core
doctrine:

> **The canonical store is a cache.** Bump the normalizer or the projection schema →
> rebuild derived state from the ledger. There are no migrations because there is
> nothing to migrate — the ledger is the truth, the DB is a materialization.
> (Spaghetti "drops the DB on mismatch" as a failure mode; rosetta does it as a
> designed, lossless operation.)

Differential replay is also the safety net for normalizer changes: run old and new
versions over the same ledger, diff the canonical output. That is what spaghetti kept
20k LOC of legacy TypeScript around to do — here it's a subcommand.

### 4.3 Analyzers (distilled data)

Derived/calculated data (token activity time series, per-session/per-day rollups, tool
usage stats, activity heatmaps) are **incremental fold functions over canonical facts**,
computed inside the same commit as ingestion (they're cheap) and stored in rollup tables
stamped with an `analyzer_version`. Same disposability rule applies: rollups rebuild
from canonical facts, canonical facts rebuild from the ledger. List-price cost is one such
fold: `usage_bucket` cost columns are stamped with the price catalog's version and are
recomputed from the stored usage facts when it changes (§4.1.3).

---

## 5. Layer 3 — Service provider

### 5.1 Transport decision: one daemon, localhost HTTP/WS

**Proposed lifecycle extension (2026-10-05):**
[Daemon ownership, control, and recovery](DAEMON_LIFECYCLE_PROPOSAL.md) specifies
host supervision, private process shutdown, and HTTP ingestion control. It is a
design proposal; the current transport and access behavior below remains the
implemented contract.

`rosettad` is a single daemon owning the store (single writer). Consumers connect over
`127.0.0.1` (axum: REST for queries, WebSocket for streams) — optionally a Unix domain
socket for the latency-obsessed. Why not NAPI like spaghetti: multiple consumer apps
(agent-view, chopsticks, future TUIs) shouldn't compile a native addon into every host
process, and localhost round-trips are microseconds — the speed argument never favored
in-process coupling enough to pay its build-matrix and lifecycle-coupling costs.

Escape hatch for bulk analytics: the SQLite file is WAL-mode and read-only-openable by
tools (sqlite-viewer style), explicitly documented as *unstable internal format*.

**Access (2026-09-30).** The listener is open by default, as it always was. `serve
--token-file` makes every route and WebSocket upgrade demand a bearer, and
`--grant-key-file` adds per-session expiring grants: a supervisor-minted capability
(HMAC-SHA256 over canonical JSON) for one session's recorded history, in place of the
bearer; a grant that also carries the `files` scope reads the session's recorded files
(`/read/{target_index}`), which its minter grants per principal (2026-10-04). The
browser Origin rule (loopback origins, the Tauri and Electron shells, `--allow-origin`)
guards against web pages and is never a credential, since any other process can send
any Origin. A browser's WebSocket carries the credential as a
subprotocol pair, because it cannot set `Authorization`. The rule, the grant's canonical
form and the threat model are in `docs/AUTH.md`. Since 2026-11-12 the asset route a `read`
grant opens (`/api/assets/{name}`) also returns captured sent files: images and MP4/MOV
video an agent sent the user by path, copied from the daemon's disk into the ledger at
capture. They are captured bytes, so `read` opens them without `files`, by digest and with
no session comparison, like every other member (`docs/AUTH.md` §5.4).

### 5.2 The three services

**Search (job 1):**
`GET /api/search?q=&agent=&runtime=&project=&session=&after_ts=&before_ts=&kind=&is_error=` → FTS5 match
with snippets and rank, with structured filters applied inside the ranked query. `q` uses the
backend-neutral product grammar: whitespace-separated required terms plus double-quoted required
phrases (4,096 bytes and 64 clauses maximum). Engine operators and field selectors are ordinary
text and never cross the wire. Any explicit time bound excludes rows whose timestamp was never
reported; unknown is not coerced to epoch zero. Unsupported kinds (anything but `user` and
`agent`, the indexed kinds), a set `is_error` (tool status is not indexed), blank selectors,
oversized selectors, and inverted ranges are HTTP 400 errors rather than successful empty
searches.
Each hit carries its row's canonical `kind` and reported timestamp beside the snippet
(protocol v17, 2026-09-09), read from the detached sidecar's own document table — so the
app's search sheet can say who said it and when without a second read per hit.

Protocol v18 (2026-09-09) adds the live-monitor shape of a search, driven by Godview's
"find the agent by what was said" sheet, which names the sessions it can jump to and
asks one question per keystroke: `sessions=` is a comma-separated set of at most 256
canonical ids matched as one `IN` scope (the server widens each id to every session that
rolls up to it, so a hit inside a delegated child answers for its root; an alternative to
`session`, never combined); `prefix=true` widens each term of three or more characters to
the tokens it begins while phrases stay exact (`puppet` finds `puppeteer`; the `*` is
appended outside the quoted token, so user text still never reaches FTS5 unquoted); and
`GET /api/sessions?native_session_id=a,b` resolves provider-native ids to canonical rows,
children included, without listing history. A sidecar generation that is merely behind the
canonical watermark now answers with its consistent snapshot labelled `catching-up`
instead of an empty page; only another projection epoch, an unpublished canonical, or a
failed/absent generation is `unavailable` with no hits. Blank selectors and oversized
sets remain HTTP 400.

**Observe (job 2)** — the flagship contract, successor to `observeSession`:

```
WS /ws/sessions/<id>?epoch=<epoch>&seq=<seq>
  server → { frame: "hello", protocol_version: 17, stamp }
  server → { frame: "timeline_snapshot", stamp, entries, timeline_meta, cursor, watermark }
  server → { frame: "mutation", stamp, mutation } …
  server → { frame: "timeline_meta_snapshot", stamp, timeline_meta }
  server → { frame: "resync" }                # gap/epoch change → replacement snapshot
```

On a resumable reconnect, the snapshot is replaced by unstamped replay mutations,
an optional unstamped metadata replacement, then `caught_up { stamp }`. Even an
empty replay ends with this checkpoint. `hello` advertises the replay target; the
client advances its resume stamp only after applying a snapshot, a stamped live
frame, or the complete replay. A disconnect halfway through replay repeats the
unacknowledged gap safely. Registration, replay capture, and its endpoint share
one hub lock. Async subscribers wait on `Notify`, with transport keepalive pings;
no thread or periodic polling bridge is allocated per socket.

The snapshot's cursor fetches the preceding page directly. HTTP timeline pages
and exact-row envelopes carry a generation watermark, read in the same SQLite
transaction as their rows. A session's watermark is read on every timeline page and entry
read; it seeks the session's cursors on `ingest_cursor_session`, so its cost does not grow
with the number of sources the projection holds. The index is in the base DDL, kept through
cold loads, and added to a projection of an earlier build at its next writer open, with no
schema version change (2026-11-28). The read by turns pages under the same watermark
(§ "Reading a conversation by turns"). The TypeScript subscription owns visible rows, held
history, and anchors in one cache, applies live patches to all loaded identities,
and aborts outstanding reads on replacement. A stale watermark requests a fresh
snapshot. Notifications coalesce over 16 ms; ordered metadata caches update only
the changed collection and retain unaffected published arrays.

The contract lives in `rosetta-protocol`; `ts-rs` generates its TypeScript types.
Both HTTP's exposed `x-rosetta-protocol-version` header and WebSocket's `hello`
are checked before the client accepts data. Golden tests pin the JSON shapes
and check the Rust and TypeScript version constants. HTTP requests have a 30 s
default deadline and accept caller cancellation; changing the daemon origin
aborts requests and reconnects active subscriptions. Search cancels superseded
requests and ignores their late results.

`GET /api/runtimes`, `/api/projects`, root-only `/api/sessions`, and addressable
`/api/sessions/{id}` serve the metadata/browse side of the agent-view app; `/ws/meta`
streams the complete topology so descendant timelines can be embedded recursively.
`GET /api/sessions/{id}/timeline/{timeline_id}` resolves one exact canonical landing row;
scoped plan and file routes resolve bytes only after an explicit open action.

`GET /api/activity?since_ms=&until_ms=&sessions=&gap_ms=&limit=` (protocol 27, 2026-10-09)
answers which top-level sessions were active in a window of at most seven days, newest
recorded activity first, each with its tree's turns: one span per message group that touches
the window, its first and last activity, and its gaps — stretches between consecutive activity
instants longer than `gap_ms` (15 minutes unless asked; at least one minute). Instants rather
than merged row bounds: a tool row's bounds are its request and its completion, so a wait
inside it is a gap, never presumed work. Sessions come from the mirror's activity bounds; turns
from one read per tree over `message`'s existing activity indexes, so the route adds no
schema and reads no payload. A monitor (VibeField's Godview timeline) draws a day of lanes
from one ask instead of paging every timeline. Before publication a Pending session is behind
the admission barrier here too (2026-11-02): the mirror withholds its activity bounds, so it is
not selected, and an admitted root's turns skip its Pending members; a Pending root that is
selected anyway still answers with `turns_withheld` and no turns. The route spans sessions, so a
grant never opens it.

The expanded project activity calendar (2026-09-30) selects a recorded day, then
reads `GET /api/projects/{id}/usage/day?day=YYYY-MM-DD&offset_minutes=N` for its
24-hour model lines. This additive route uses the heatmap's session-tree scope,
timezone offset, and six token buckets; hourly models sum back to that day's
heatmap total. It reads existing `usage_bucket` rows without changing ingestion
or the projection schema. Cumulative session adjustments retain their recorded
hour rather than inventing a distribution through the day. Calendar hover only
previews a date; selection fetches the detail, cancelling superseded requests.
Streaks are marked on calendar dates; model shares and peak hours are drawn in
the selected-day chart instead of duplicating the compact summary's metric cards.
Hourly curves pass through their samples with bounded cubic tangents, so the
gradient fills and line glow do not introduce extra peaks or negative values.
For today's unrecorded hours, faint dashed guides continue the current level
without a fill or numeric value; the readout labels them as awaiting usage.

The project calendar and models chart open one shared detail dialog (2026-10-01),
with centered Activity / Models tabs and one set of fullscreen and close controls.
Each launcher selects its corresponding tab; switching keeps the same modal,
original opener, fullscreen state, selected day, model filters, and scroll positions.
Tabs support arrow keys, Home, and End. Each view mounts on first visit and stays
mounted while hidden, so opening Models does not request hourly activity and
returning to Activity does not refetch its selected day. Model usage still loading
when reached through Activity has an explicit loading state.

The Models tab enlarges the same 30-day streamgraph. Both sizes share the date domain, model
colors, wiggle baseline algorithm, and smooth paths. The summary groups models
after the top three under `other`; the detailed view retains every model as
its own band, legend entry, and hover row. The expanded presentation adds fading
gradient fills, subtle glowing outlines, and larger date labels and legend.
It stays a single plot, fits the viewport, and makes no hourly usage requests.
A vertical inspection guide snaps to recorded days, with markers at the band
centers from that same layout. Its tooltip shows the date, total, and each
model's tokens and daily share. Empty days show zero tokens and no calculated
shares or markers. Pointer hover and
keyboard arrows, Home, and End read the loaded values without interpolation;
the tooltip stays inside the plot and the period-total legend remains stable.
The legend uses compact columns; large model lists scroll within their bounded
legend or hover card while the plot and dialog remain in the viewport.

`WS /ws/collaboration/{id}` carries a complete collaboration-boundary snapshot,
content-free response model/effort observations, then filtered live changes. It
does not send private transcript windows or timeline metadata. Team roster
changes add/remove only the affected subscriptions. Opening a report's work
disclosure calls `GET /api/sessions/{id}/timeline/{timeline_id}/work`; the daemon
resolves the source session, response, and inclusive bounds from that canonical
report and returns only the proven range. Pending or missing evidence fails closed.

The transcript renderer keeps one covered history window (2026-09-28). Complete
team boundary subscriptions stay cached, but delivered events enter the document
only inside loaded parent coverage, never before its beginning or across an exact
anchor's unloaded gap. Undated shared events wait for complete history. Ordinary
worker fallbacks use that same coverage; exact invocation ownership takes priority.
Initial display starts at a primary chat boundary when one exists. Earlier reads
seek six primary messages with a five-page/1,000-row bound, hold the section until
reveal, and leave a clipped leading prefix in the subscription cache. Oversized
activity-only sections explicitly offer loading/retry inside their fold. Searching
for an older team delivery loads its surrounding parent history before landing.
Sitting and activity React identities survive overlapping prepends while canonical
anchors remain unchanged; image rails stay outside disclosures and retain their
scroll position. Full observed team histories, including currently undisplayed
rows, establish live-arrival baselines so paging cannot count old messages as new.
This is renderer composition over existing canonical pages, with no new projection
or protocol. Acceptance lives in the transcript history-window unit and Electron
fixtures alongside generation/resync tests for the data hooks.

Opening a session (2026-10-01) keeps its title visible and covers the reading
surface with a neutral conversation silhouette and an indeterminate meter. The
real document stays mounted, measured and inert underneath. Its first authoritative
snapshot and initial team boundary histories determine readiness; a failed team
read releases available chat with an inline retry, and a slow team read offers
“Read available messages.” Two render frames finish preview clamping, disclosure
layout and scroll placement before an opacity reveal. Initial layout changes snap
under the cover; ordinary live arrivals retain their existing smooth follow.
Search opens at its requested anchor, with an explicit escape to available chat.
There is no minimum loading time, invented progress, or wait for image downloads.

The timeline hook scopes rows, metadata, readiness and errors to the selected
session even in the render before subscription cleanup; late callbacks and earlier
pages from a closed subscription cannot publish into its successor. The column is
keyed by session, disposing its disclosures, pending viewers and scroll controller.
Only an authoritative empty snapshot can claim emptiness. Initial failures expose
retry through a fresh subscription (including a previously closed connection).
Ordinary reconnects and later roster additions keep a readable document visible;
a discarded authoritative snapshot re-enters opening. Loading is announced once,
its placeholders are decorative, and hidden controls cannot receive focus. Reduced
motion disables the meter and reveal animation. The design is recorded in
[transcript record §06B](../clients/app/design/transcript-record.html#session-opening);
`pnpm test:transcript-loading` runs delayed synthetic snapshots through production
hooks and Electron layout, covering the first visible position, team readiness,
retry, rapid switching, search, focus, themes and narrow columns.

Electron owns one managed daemon generation at a time. `serve --json` emits a
versioned readiness event with its bound loopback origin. `serve --announce` additionally
publishes `{schema: "rosetta-daemon/1", origin, pid, protocol_version, db, started_at}` as
`<pid>.json` under `~/Library/Application Support/rosetta/daemons` (macOS) or
`$XDG_STATE_HOME/rosetta/daemons` (`--announce-dir` or `ROSETTA_ANNOUNCE_DIR` override),
owner-readable, removed on orderly shutdown, and named in the ready event as `announce`.
It exists for sibling apps that did not spawn the daemon and therefore never saw its
stdout; a reader treats the file as a hint and probes `/api/status` before believing it,
because a killed daemon leaves its file behind. The app passes `--announce` (2026-09-09). Startup failure and
shutdown send SIGINT, escalating to SIGKILL after a grace period; replacement
waits for actual child exit and retries with capped backoff. Main sends revised
daemon state through the preload so the renderer reconnects when a new child
binds another port. Quit waits for daemon exit. Explicit external daemons remain
externally owned. Built renderers load from the registered `rosetta://app` origin,
which shares the daemon's HTTP and WebSocket origin allowlist with development;
opaque `null` origins remain disallowed. `--allow-origin` extends the list; with a bearer
configured, an allowed origin still presents the token (`docs/AUTH.md`).

**Metrics (job 3):**
`WS /v1/metrics?families=usage,lifecycle&agent=…` — live distilled feed. Hot path is
memory-first: capture → normalize → `tokio::broadcast` fan-out happens in parallel with
the DB commit, so monitor latency doesn't wait on fsync. Frames carry seq numbers and
the stream is at-least-once; anything display-critical reconciles via a durable REST
read. Slow consumers get coalesced updates + overflow signal rather than back-pressuring
ingestion.

#### Supervisor-enrolled runtimes (2026-09-12)

A sibling product runs one rosettad per user and manages agent *personas*: one vendor
data root per persona under the user's own directory, bound to the agent process through
the vendor's root variable (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, …). A user therefore has
SEVERAL runtimes of one kind — the OS-native `~/.claude` (discovered on the roll call,
consented by the user) plus N managed roots the supervisor owns. The projection side
always admitted this (`agent_runtime.id = runtime_id(kind, data_root)`); the serve side
now does too, through a start-time **enrollment file**:

- **`serve --enroll FILE`** (also `ingest`, `watch`, `rebuild`). FILE is JSON the
  supervisor writes, read once at start, tolerant of unknown top-level fields:
  `{"format": 1, "enabled_kinds": ["claude-code"], "runtimes": [{"kind": "claude-code",
  "data_root": "/abs/users/u1/agents/roots/claude-code/9a3d", "label": "Kim"}]}`.
  `enabled_kinds` is consent for DISCOVERED kinds given at start — the headless stand-in
  for the roll call, like `--agent`, but it never narrows the adapter registry the roll
  call shows; an unknown or uninstalled kind is warned about, never fatal. It is also the
  WHOLE of that consent, so dropping a kind from it revokes (see "authoritative" below). `runtimes`
  are explicit roots: `data_root` MUST be absolute (`~` forms are refused), `kind` a
  registered adapter; a duplicate, a root nested with another enrolled root, a root equal
  to or nested with the kind's native root, and a missing or non-directory root are each
  a startup refusal naming the entry (a missing root is a refusal, not a skip: the
  supervisor enrolls a root after creating it). `label` is presentation only.
- **Folder exclusions (issue #26).** The same format-1 file optionally carries
  `"exclude_cwds": ["/abs/work/client"]`, defaulting to an empty list. It applies to
  every consented runtime, discovered or enrolled, in `serve`, `ingest`, and `watch`.
  Entries must be absolute; empty, relative, `~` and NUL-containing paths refuse startup
  before binding. Folders need not still exist. Matching uses the canonical cwd's lexical
  normalization (separators, dots, and trailing slashes), with component boundaries:
  `/work/client` includes its descendants, never `/work/client-other`. It is case-sensitive
  and does not resolve symlinks; the rule names the path recorded by the agent.

  Admission settles after the bounded skims have contributed their facts, before any
  metadata batch is journaled or applied. A matching cwd from any sibling metadata source
  or retained session metadata withholds the whole session, every source for it, and its
  dependent children. A child cannot recreate an excluded ancestor as a placeholder;
  placeholders needed only by excluded children are dropped too. Unknown cwd alone is
  not an exclusion. While a file that may say whose a session is cannot be read, that
  session waits for it ("Unreadable files"). Shared databases/documents retain their
  allowed virtual members.
  User exclusions also stop raw capture of adapter-internal sessions (`ledger_only` would
  still capture them, so it is not the mechanism). Census counts remain physical inventory
  estimates; post-skim source rosters and session counts contain only admitted work.

  The supervisor changes the file and restarts the daemon, just as for enrollment. An
  already admitted session is **retired**: its metadata, timeline, search results, and
  archived raw records stay readable, while new metadata and payload capture stop.
  Removing the rule admits the source again and catches up from its existing identity.
  Live admission, changed known sources, and rotating JSONL audits recheck folder policy;
  a later metadata fact also removes pending cold work for that session.

  Known-source hints and audits recheck only the candidate sessions' sibling sources and
  ancestors, following newly skimmed parent links before capture. The full skim carries a
  RAM-only source/parent index through cold, resumed, and warm handoffs, including sources
  withheld from capture; retiring a parent must not hide its metadata from a later child.
  Each relevant physical transcript, document, or shared database is skimmed once per
  check. Ordinary appends neither reskim unrelated history nor journal metadata batches.
  Coalesced directory hints first stat their transcript nominations; unchanged-stamp
  rewrites still reach the same policy check through the rotating audit.
  New sources and changed source identities still use full metadata admission. A caller
  handing over only an admitted roster bootstraps the missing dependency index once.

  Rebuild retains retired history. The raw prefix of an excluded first capture that was
  interrupted is never sealed as complete;
  a payload-free checkpoint reserves its generation so re-admission allocates a newer
  one, including after a rebuild, whatever its `--enroll` file excludes (until 2026-12-22 a
  rebuild refused every unsealed source its own file did not exclude).
  A legacy disk cold load may already have a staged cursor when the rule is added.
  Its rows and generation watermark remain intact; a process-local set of explicitly
  retired cursor ids removes only that work from the publication gate. Capturing the
  source again revokes that exception, and its next generation exceeds the saved fence.
  This is retirement, not deletion or a forget operation; no canonical schema or public
  protocol change is required.
- **Consent by construction.** Enrolled runtimes are never on the roll call
  (`/api/discoveries` lists native layout roots only), never part of the one-shot consent
  gate, always ingested and watched — an enrolled root that is still empty is watched
  from the first start, so the persona's first session appears live. With at least one
  enrolled runtime the daemon never waits in `awaiting_consent`; the roll call still
  publishes for the app. Every serve mode iterates one list of runtime **targets**
  (`{adapter, runtime, root, label, provenance}`; the census walk is the same for both
  kinds of target), and `consented` is a set of runtime IDS: a roll-call grant, a file's
  `enabled_kinds`, or (without a file) a persisted `enabled` flag for a kind maps to that
  kind's discovered target.
- **The file is the truth for enrolled runtimes on every start.** An enabled
  row with an absolute `data_root` is an enrolled runtime from an earlier start; if this
  start's file no longer names it, it is not watched and its rows stay public ("retired"
  for now). The predicate is the existing invariant that layouts never embed machine
  paths: a `~`-relative `data_root` is discovered, an absolute one is enrolled.
  (Errata 2026-09-12: this bullet also said "consent for discovered kinds still persists
  as `agent_runtime.enabled` on their `~`-rooted rows". That was true only without a
  file — with one it made the flag a second consent source, which could add but never
  revoke. Corrected by the next bullet.)
- **The file is AUTHORITATIVE for discovered consent too (2026-09-12).** With `--enroll`
  this start, consent for DISCOVERED kinds is exactly the file's `enabled_kinds` ∪ the
  command line's `--agent`/`--all-agents`. The projection's `enabled` flags are NOT a
  consent source — neither is the set carried over from an archived incomplete
  projection — because the supervisor's file is its record of what the user chose, and a
  union with the projection could only ever ADD: a kind un-checked in the app would be
  written out of `enabled_kinds`, and the restarted daemon would keep watching it from
  its own cache. Without a file, nothing changes: the persisted flags plus the one-shot
  roll-call gate remain rosetta's own app's consent, and `ingest`/`watch` already took
  the file and the command line only (`rebuild` is whole-projection from the ledger and
  takes no consent at all).
  - **The flags become a projection of the file.** At start (and again after a roll-call
    grant) every persisted runtime row is re-derived from this start's consent: not
    consented → `enabled = false`, consented → `enabled = true`, so `/api/discoveries`
    and `/api/runtimes` never advertise a consent nobody is acting on, nor hide one that
    is. Re-enabling is not symmetry for its own sake: the identity upsert deliberately
    never resets `enabled` (re-discovery must not revoke a user's choice), so a row an
    earlier start retired would otherwise read disabled forever while being watched.
    Retiring touches the flag only — sessions, timelines and ledgers stay public, and an
    explicit `rosettad rebuild` still re-enables every runtime it replays.
  - **A pending cold generation gives way to the file, and never blocks the start.** The
    generation is durable evidence, not standing consent. A runtime it holds that this
    start's file no longer consents — a discovered kind un-checked mid-backfill, or a
    persona the supervisor retired — is DROPPED from the resume, named on stdout, and the
    daemon starts and finishes the generation for everything still consented. Its staged
    evidence is never touched: it publishes with the ledger and `rosettad rebuild`
    recovers it, so the drop costs rows, not bytes. This replaces the fail-closed refusal
    for a retired enrolled runtime ("add it back, or run `rosettad rebuild`"), which
    stranded every other runtime behind a manual step whenever the supervisor did an
    ordinary thing. With nothing consented at all, the cold gate still applies: the roll
    call publishes and the daemon waits in `awaiting_consent` rather than exiting or
    publishing a projection it has no consent to build.
- **Ledger directory per runtime, backward compatible.** A discovered runtime of kind K
  keeps `<projection>.ledger/K/`; an enrolled one uses `<projection>.ledger/K~<digest>/`,
  `<digest>` = the first 12 hex characters of blake3 over the absolute `data_root`
  (`~` never occurs in a kind id). Opening a runtime's ledger writes
  `<dir>/runtime.json` = `{"format": 1, "id", "kind", "data_root"}` when absent
  (identifiers only; discovered runtimes are stamped additively too), and `rebuild`
  reconstructs each runtime's identity and root from the stamp. A directory without a
  stamp is the legacy per-kind convention (kind = directory name, root = the layout's
  `~` form). The cold-generation manifest is format 2: it adds
  `runtimes: [{id, kind, data_root, ledger_dir}]` and still reads format 1.
- **Labels and provenance are serve-time facts, never persisted.** `RuntimeRow` carries
  `label` and `provenance` (`discovered | enrolled`) on the wire, both omitted when
  absent/default so an undecorated row — and every ledger meta frame — serializes as
  before; `/api/runtimes`, the `/ws/meta` snapshot and its runtime mutations fill them
  from the in-memory enrollment for enrolled rows. `DaemonStatus.runtimes` and the
  backfill meters are keyed by `runtime_id` and carry `label` beside `kind`. All additive
  (serde defaults): `PROTOCOL_VERSION` stays 20.
- Deferred to §11: live mutation of the enrolled set, and rediscovery without restart —
  the supervisor restarts the daemon when the set changes.
  *Amended (2026-11-28):* this still holds for a format-1 file. A record in format 2 (a record
  of stores, each a set of sources with filters by project and by session) is reloaded while
  the daemon serves (`POST /api/enrollment/reload`), and one store is deleted with the daemon up
  (`POST /api/stores/{name}/delete`). Both, the record's numbered rules, and what a store is on
  disk are in § "Stores: a record of stores, source filters, one engine per store" at the end of
  this document.

---

## 6. Storage

- **SQLite** (rusqlite, bundled), WAL, `synchronous=NORMAL`, single-writer daemon,
  batched transactions. One live ingest transaction applies resolved canonical rows, rollup
  corrections, minimal cursor/provenance watermarks, and coalesced search repair keys.
  Live writes record search keys for both the old and new searchable row and for
  changes to indexed timestamps, including usage transfers between sessions. Thinking
  and tool updates alone can leave the search revision unchanged. Generation activation
  still repairs the whole session, including when a replacement removed its last reply.
  Changes to a runtime kind or a session's runtime or project also trigger repair.
  Normalized operations, pending joins, opener copies, evidence winners, and replacement payloads
  stay in RAM. Canonical rows, rollups, joins, and the generation watermark remain atomic; after a
  crash the ledger recreates the discarded accumulator instead of SQLite acting as an event log.
  Ranked session titles follow the same boundary: SQLite retains one selected title and bounded
  winning provenance, never the losing candidate set.
  Session cwd/project ownership is admitted once from bounded adapter metadata. Adapters
  may provide an agent-neutral checkout-group root or a same-project native-session edge;
  the meta resolver closes those edges before journaling. Otherwise it falls back to the
  local Git common directory, which merges linked worktrees but deliberately keeps ordinary
  clones of the same remote separate. Stream normalization may retain a current execution
  cwd in checkpointed adapter state solely to
  resolve relative tool arguments; it cannot write that state to canonical tables, consult today's
  checkout to enrich history, create a project, or reassign a session. Filesystem-derived project
  identity is captured during meta ingest and written into the ledger before it becomes canonical.
  The store rejects `SessionMeta` in every source-scoped stream batch, making this a write-boundary
  invariant rather than an adapter convention.
- **The shared-cache RAM generation has one lock order** (R1, 2026-11-02;
  `store/src/lock_order.rs`, `server/src/http/shared_reads.rs`). A fresh `serve` builds the
  canonical projection in a named shared-cache memory database while HTTP/WS readers attach to
  it. Shared cache holds table locks until a transaction ends, and `unlock_notify` answers a
  waits-for cycle with an immediate `SQLITE_LOCKED`: source transactions lock `ingest_cursor` →
  `message` → `session` and readers `session` → `message`, and `projection_state`, which
  artifact-list and watermark reads open with and the finalize refold writes, would close
  another. Retrying the writer is not an option, since usage ownership, assets and reconciliation
  mutate RAM inside its transaction. On the shared generation only, therefore: **W1** — every
  writer transaction opens through `Store::writer_tx` (`lock_order::writer_tx` inside the store),
  whose first statement is a zero-row `session` UPDATE bound to `''`, taking the `session` write
  lock; Stage-slice, resolved-row, terminal, flip and remainder transactions all do. **W2** — a
  DDL transaction opens through `ddl_tx`, runs DDL first and never takes W1 or writes `session`,
  because DDL waits out every open read, including one parked at its prologue behind W1; so
  `finish_bulk_load` runs tx A (the refold, under W1) and then tx B (indexes, `ANALYZE`,
  canonical readiness), and readers between them see refolded rows without indexes, while private
  and disk rebuilds keep one transaction. **R1** — every reader runs `SELECT 1 FROM session WHERE
  id = ''` right after `BEGIN DEFERRED`, so its first table lock is `session`. A reader can then
  wait on the writer but never close a cycle; SQLite takes a statement's table locks in its
  prologue, before any row matches (`store/tests/shared_cache_lock_order.rs` pins it). A pending
  W1 stops new read transactions, so a stream of readers cannot starve the writer, and a read
  that starts mid-transaction waits for at most one apply transaction (≤ 16 MiB), one flip batch
  or one finalize transaction. A single autocommit statement holds no lock while it waits, so the
  single-row readiness, consent and audit writes need no W1. The discipline rules
  `SQLITE_LOCKED` out, so a refusal is a counted bug: one at the prologue retries once on a
  fresh connection and then answers 503 `not_ready`, and one inside the read — which cannot be
  retried — answers a counted 503 too. A session socket's first snapshot keeps that
  `not_ready` code in its closing error frame (any other failure stays an opaque internal
  “snapshot read failed”), so the SDK reconnects quietly and the room keeps its “Preparing
  messages…” cover (2026-11-03). A durable file target is a WAL reader and runs no
  prologue. `--json --profile` reports the waits (Cold-build measurement, `shared-cache-locks`).
- **Content-addressed image members** are part of the one canonical projection, not a third
  representation. An adapter may recognize a verified native inline image and decode its
  Base64, but only the store writes the recorded bytes to `<projection>.assets/<blake3>.<ext>`.
  Live ingestion makes the immutable
  file durable before committing its `/api/assets/<blake3>.<ext>` URL. Private builds sync all new
  members before database publication; monotonic content-addressed additions let the final
  SQLite file remain the only atomic swap. The raw ledger keeps the original inline form.
  Display renditions beside members (`<digest>.image-v1-<variant>.webp`) are a disposable
  cache, not members: never referenced, never synced, recreated on demand (2026-11-01).
  A sent file (2026-11-12) is a member of the same kind: `<blake3>.<ext>` for an image, or
  `<blake3>.mp4` / `.mov` for recorded video, written by the store under the same durability
  rule. Its bytes were never inline, so the ledger's lossless copy is the `Document` frame
  capture appended (below, "HTML review artifacts"), and a rebuild recreates the member from
  that frame without reading the sent file. `core::assets::MEMBER_TYPES` is the one table of
  member types and extensions; tests hold the store's signature check and the server's
  extension map to it.
- **A generation this daemon cannot use is no generation.** A well-formed `CURRENT` manifest
  whose search schema or format differs reads as absent (2026-09-09): the worker rebuilds, status
  reports `building` with the rebuild's progress, and a query answers unavailable — a schema
  bump is a routine rebuild, never a `failed` install. After a generation publishes, every other
  regular file in `generations/` (superseded generations, their WAL/SHM, the temp file of a
  build that died) is pruned; the sidecar is disposable and a reader still holding a superseded
  file keeps its inode until it closes.
- **Detached SQLite FTS5 sidecar today**, behind the backend-neutral search/readiness
  seam. A worker builds private immutable generations, atomically selects one with
  `CURRENT`, repairs complete sessions by epoch/revision, and acknowledges only after the
  search commit. Search loss or corruption never blocks canonical reads and triggers a
  rebuild. The disposable Tantivy prototype clears latency/build/filter/determinism gates
  but not relevance, product-mix, or storage acceptance, so it is not production.
- **On-disk layout:** `<projection>.ledger/<agent>/` (`RLZ1`/`RLG1` segments plus the derived
  `.segments` index, and since 2026-09-12 a `runtime.json` identity stamp; a
  supervisor-enrolled runtime of the same kind uses `<projection>.ledger/<agent>~<digest>/`,
  §5.2) + the configured SQLite file +
  optional canonical `<projection>.assets/` members; `--ledger` can relocate the segment root.
  An adopted search backend owns a disposable `<projection>.search/`. Ledger is precious; the
  canonical projection and search index are rebuildable.
- Keep the schema compact rather than chasing a numeric table target. Entities, rollups,
  drift, cursors, generation staging, and the proposed search revision/repair set each
  need a named consumer; a new table without one is not justified.
- Two optional indexes are built at cold finalization or the next writer open of a
  completed schema 32 projection. `message_session_source` checks for another cursor
  on either side of the appending source before a session renumber. `message_turn_end`
  holds just the recorded turn ends. Readers and writers retain the same answers
  without either index while a progressive build is underway.

### Managed History storage

Only a supervised `--capacity-stdio-v1` process installs the
[managed SQLite VFS](../crates/rosettad/src/admission/sqlite.rs). The parent
admits 64 MiB of startup and metadata headroom before the child opens a store.
SQLite and other storage writers then share grants in 8 MiB windows, with a
larger request when one operation needs it. A grant stays live through the
native write. Both serve and rebuild emit `@vf-capacity/2` records with
the request sequence, byte count and any retired sequence IDs. Version 2
requires managed SQLite admission and build verification. Pair it with a
supervisor that rejects earlier records before granting startup space.
The launch switch and `vault_capacity: 1` describe the stdio transport.

The shim keeps the bundled Unix or Windows SQLite file, locking and sync
operations. It charges writes, growth through truncate and WAL shared-memory
extension. That includes backup destinations, journals, checkpoints and
private FTS5 builds. SQLite's own unnamed temporary files use exclusive names
under the checked scratch directory. The shim declines optional preallocation
and covers gaps and rewrites. These conservative estimates support cooperative
admission. Filesystem allocation, concurrent writes by other programs and
media removal can still cause I/O errors. A refused grant stops the pending
operation and fences the supervised process.

The projection uses WAL with automatic checkpoints and can run TRUNCATE
or PASSIVE checkpoints while readers pin old frames. The search worker
builds privately with journaling off and maintains published generations in
WAL mode. Keep the [WAL reset fix](https://www.sqlite.org/wal.html#the_wal_reset_bug)
and the [fix for mismatched WAL page sizes](https://rustsec.org/advisories/RUSTSEC-2026-0459.html)
in the bundled engine across targets. Restored stores may include a WAL
created outside this process. The current
[rusqlite 0.41.1 bundle](https://docs.rs/crate/rusqlite/0.41.1)
links [SQLite 3.54.1](https://sqlite.org/releaselog/3_54_1.html).
Before opening a managed store, query
`sqlite_version()` and `sqlite_source_id()` in memory and compare the result
with the build headers. The managed JSON ready event reports both values.
When updating SQLite, review the native VFS methods, check the source ID
against the upstream release and run `cargo test --locked -p rosettad
--test managed_capacity --test sqlite_capacity --test managed_scratch` on
each supported OS. Check the packaged binary's ready event too.

## 7. Performance playbook

> The detailed implementation design — the pure op-stream pipeline, crate seams,
> stream-phase concurrency, and the bench/profiler infrastructure (bench-corpus
> generator, per-stage criterion benches, `rosettad ingest --profile`, the rebuild
> headline bench) — lives in [`docs/ingest-engine.html`](ingest-engine.html)
> (rendered design doc, 2026-08-27). Where it and this section disagree, the HTML
> is newer.

### 7.1 Cross-adapter applicability checkpoint (2026-08-27)

The store hot path is shared, but the evidence used to optimize it must not be. The
committed canonical-op goldens and restart tests currently establish this matrix:

| adapter | driven source | tool-result merge | usage representation in fixtures | restart proof |
|---|---|---:|---|---|
| Antigravity | 1 JSONL + metadata SQLite snapshot + per-conversation SQLite snapshot | yes | `session_usage` samples from the conversation database | split/resume + ranked-title ledger/snapshot replay |
| Claude Code | 2 JSONL streams | yes | separate identity-stamped `Usage` merge behind each response row | split at every fixture line |
| Codex | 1 JSONL + metadata SQLite snapshot | yes | separate `Usage` merge | split/resume + native-title snapshot replay |
| Copilot | 1 JSONL + metadata document snapshot + session-store SQLite snapshot | yes | `session_usage` samples (per-model shutdown intervals) | split/resume + metadata rename replay |
| Grok | 1 JSONL + metadata document snapshot | yes | separate `Usage` merge | checkpoint/one-shot + document replay |
| Hermes | 2 SQLite snapshots (state + profile state) | yes | `session_usage` samples (per-model session rows) | stateless snapshot replay equality |
| Kimi Code | 1 JSONL + metadata document snapshot | yes | inline on messages | split/resume + document replay |
| OpenCode | 1 SQLite snapshot | yes | separate `Usage` merge (one per step-finish part) | split at every snapshot record |
| Pi | 1 JSONL | yes | inline on messages | split/resume state test |

“None observed” is fixture evidence, not a claim that a future release cannot report
usage. [`adapter_optimization_matrix.rs`](../crates/rosettad/tests/adapter_optimization_matrix.rs)
fails if the roster, stream-driver contract, checkpoint round trip, or canonical op
classification changes. Every adapter has full canonical-op goldens; Hermes' snapshot
projection is frozen alongside the eight existing golden corpora.

The newer frozen-source campaign adds private real-source evidence for Antigravity,
Claude Code, Codex, Grok, Hermes, and Kimi Code. Copilot, OpenCode, and Pi were not
installed and remain fixture/restart evidence rather than real-source performance
evidence. Hermes now supplies a non-empty SQLite snapshot lane, although its 25 messages
are too small to extrapolate snapshot-driver throughput. The six non-empty runtimes
produced 773,375 messages with exact FTS, usage-bucket, tool-call, and token aggregates,
zero generation/topology/ordinal/staging defects, and ranked-search-digest-equivalent
cold and ledger-rebuilt projections. Semantic backlog remains explicit: 550
Claude metadata-only sessions are Pending and 79 result records are unmatched. Seven of
those results have a call only in their parent/root session, so cross-session correlation
is not yet closed. The stream also retained 195,484 unknown-type/no-op outcomes plus
parsed-record unknown-field drift; the newer snapshot retained 195,959 unknown outcomes.
Zero hard errors means preservation succeeded, not that every current native shape has
canonical semantics. This paragraph is the retained pre-closure performance baseline;
the 2026-08-28 semantic audit subsequently closed document metadata admission, current
writer/type vocabularies, session-scoped usage, project identity, and client visibility.
Evidence-blocked and intentionally non-canonical rails are listed in
[`docs/ADAPTER_AUDIT.md`](ADAPTER_AUDIT.md), rather than being implied by a raw unknown count.

This makes the optimization boundary explicit:

- Presentation renumbering is below the adapter boundary. A retained frozen replay
  showed 5,918 per-session window/sort passes consuming 220.410 s. Private first
  generations now keep collision-free provisional ordinals and canonicalize every
  session once at finalization; live and replacement swaps retain transactional
  per-session ranking. On the same ledger this reduced wall from 513.58 s to
  317.49 s (−38.2%) and comparable canonical-plus-ordinal work from 302.092 s to
  88.671 s (−70.6%). Exact logical and ranked-result equivalence passed. Peak RSS
  rose from 190 MB to 502 MB, so partitioning that finalizer is a future measured
  memory/speed tradeoff, not a free follow-up.
- Batch session timestamp touches and RAM-only late-arrival reconciliation are roster-wide:
  all captured adapters exercise the shared message/tool/usage store paths. A batch orders
  openers before updates, folds each tool correlation once, and writes the resolved row once.
  Cross-file orphans wait in process-local maps indexed by relation target and source
  cursor/generation. Openers look up only matching pending fragments; activation and
  abandonment look up only the affected source generations. Ordinary append/stage batches
  never scan unrelated pending state. All index updates happen after the SQLite commit,
  including changes in ownership when a newer usage snapshot replaces an orphan. A restart
  intentionally discards these maps and replays the affected ledger scope.
- Same-batch tool-result folding is roster-wide in semantics, but the measured SQLite
  implementation is rejected. On the frozen mixed ledger it safely folded 358,790 of
  360,052 tool results plus 149,755 of 151,298 separate usage snapshots (99.45% overall)
  and retained exact logical counts. Fully populated message inserts nevertheless raised
  message-write time from 9.327 s to 17.113 s and canonical apply from 36.923 s to
  42.805 s (+15.9%). The candidate was reverted at `0d5796d`; schema 11 instead performs a
  single RAM fold before canonical application without a persisted pending path.
  Inline usage remains part of message application, while separate usage ops currently
  come from Codex, Copilot, and Grok.
- Larger live JSONL tail batches may apply to seven adapters, but the analogous private
  ledger-replay experiment is rejected. Raising the replay boundary from 512 to a
  source-byte-bounded 2,048 ops cut batches from 14,301 to 12,275 and commits to
  3.754 s, while canonical apply regressed from 36.923 s to 48.171 s (+30.5%) and
  peak RSS rose from 511 MB to 673 MB. It was reverted at `93a2ece`. Hermes and
  OpenCode still require a separate SQLite snapshot-query batch/memory experiment;
  no JSONL or ledger-replay result may be projected onto them.
- A generation seal already durably checkpoints activation/abandon, but removing the
  second clean final checkpoint is not a retained performance optimization. Exact
  post-seal dirty tracking skipped 5,918 of 14,301 replay batches while preserving a
  byte-identical `ingest_cursor` table and exact projection totals; commit time still
  measured 9.715 s inside its retained 8.5–11.4 s range. The candidate was reverted at
  `52a533e`. Replay batch count is not a performance proxy on this storage configuration.
- Payload-light ledger election is below the adapter boundary and therefore roster-wide,
  but the RLG1 implementation was rejected. Paired frozen scans saved only 0.19–0.34 s
  (0.9–1.6%) of wall time even though one pair reduced user CPU from 8.66 s to 0.28 s;
  seek-heavy variants regressed. Do not carry the extra two-pass safety surface. Any future
  shortcut needs a writer-produced authenticated control index or footer that the full
  checksummed replay verifies.
- Raw ledger framing and buffering are also below the adapter boundary, and the latest
  frozen-source pair separated them. Borrowing payloads removed the temporary raw-frame
  allocation but moved total ledger time from 18.237 s to 18.394 s, so it was reverted.
  Raising only the writer buffer to 1 MiB reduced buffered write plus explicit flush from
  7.950 s to 6.522 s and total ledger time to 16.988 s; `25d18e9` retains that change.
  Source checksums, projection aggregates/integrity, segment shape, all post-meta ledger
  bytes, and 100-cycle ranked-search results matched. The measured cost is about 5 MiB peak
  RSS across six open runtime writers; the 7.41 s whole-wall delta is not attributed because
  FTS alone varied by 6.406 s.
- WebP projection and display renditions (`webp-image-pipeline-20261001-cpu`)
  use one permission-read-only, SHA-256-checked synthetic source corpus: 20 Codex
  sessions, 20 images (photo, UI, dark/light text, alpha, four variants each), and
  the same eight-query suite. On Apple M1 Max / macOS 26.5.2, release builds, three
  fresh ingests per side, baseline `18270fd` versus the final implementation,
  median process CPU moved **0.205 → 2.134 s**: the intentional one-time image
  preparation cost is about 96 ms extra per image in this sample. Median elapsed
  ingest was **0.531 → 2.898 s** in that pair; an earlier final-build pair under
  heavier system load took **0.986 → 14.114 s**, so elapsed time alone must not
  be attributed to codec work. All runs are retained, including the earlier
  **0.334 → 2.207 s** pair before the final cache-retention review.
  Cache disk usage including every rendition moved **15,663,606 → 2,825,420 bytes
  (-82.0%)**; a row of 20 tiles requests **285,070 bytes instead of 15,663,606
  (-98.2%)**. Five alternating Electron 43.4.1 / Chromium 150 fetch+decode runs
  (four concurrent loads, browser cache disabled) moved median row resource loading
  **248.4 → 45.1 ms (5.5×)** and decoded pixels **27,097,600 → 2,048,000 (-92.4%)**.
  The earlier identical-image Electron sample measured **238.3 → 29.1 ms (8.2×)**.
  These isolate resource loading, not end-to-end scroll FPS; the PNG-heavy sample
  is not a universal compression ratio. Every ingest retained counts 1 runtime /
  1 project / 20 sessions / 40 messages and identical ordered search results
  (SHA-256 `3413f05ecba4b47ed779190af023791f11695bd360fcd5256ad28ff2320712de`).
  A schema-25 fixture ledger rebuilt to 26 with unchanged message IDs/text and
  byte-identical read-only ledger files; obsolete originals were reclaimed.
  Cleanup retains workflow-owned assets and images inside externalized documents,
  and skips the JSON scan altogether for archives without image cache members.
  [Retained evidence and reproduction commands](../tools/image-bench/results-2026-10-01.json)
  include source/query/binary checksums, every run, machine/configuration, and
  the local raw artifact directory. The scripts live beside that evidence.
- Deferred image renditions (`image-defer-cold-20261101`, §4.1.2) use a
  permission-read-only, SHA-256-checked snapshot of the 12 largest admitted Claude Code
  JSON-lines sources (4 transcripts and 8 subagent transcripts, 1,022,216,033 bytes,
  manifest SHA-256 `a3227cd8ab2216f7be809d8a48356a8e102511f33d7f4ae00f1acfe89d400d84`) on
  one Apple M4 Mac mini (16 GB, 4P+6E) with macOS 26.7.2: release builds, the default 9
  capture workers, zstd-frames level 1, fresh projections, `serve --ticks 0` and finite
  `ingest`. Before (`be2fe71`, binary `58c7126f…`) → after (binary `1ef19a10…`): serve
  wall **39.1 / 39.6 s → 2.43 / 2.47 s**; `ingest` wall **57.2 s → 4.75 s**; an
  interleaved control pair on the same snapshot gave serve **41.8 → 2.46 s** and `ingest`
  **59.2 → 4.17 s**; serve user CPU **58.5 → 3.9 s**; serve normalize summed over workers
  **152 s → 0.90 s**; first-readable **38.9 s → 2.2 s**; peak footprint **1,199 → 936
  MiB**; `.assets/` at publication **4,459 files / 138,211,388 B → 1,084 files /
  238,557,045 B** (recorded originals), after the sweep 5,951 names / 5,248 inodes /
  341,973,413 B (the 703 Full names for ≤1600-pixel images are hard links to their
  previews), and a rebuild of the after projection prunes 0 (a rebuild of a before
  projection with the after binary prunes the 4,416 legacy WebP members and lands on the
  after census exactly). The sweep made all 1,041 bases (0 failed, 0 missing) in 68.5 CPU-s
  over 240.5 s wall — about 28% of one core against its 50% budget, because utility-QoS
  timer coalescing makes the pacer oversleep — and a second warm start made 0 in 0.08 s.
  Search-ready was 0.229 s with the sweep and 0.231 s with it off. First views of an
  unswept image (50 bases, sequential): tile p50/p95 17.7 / 27.1 ms, preview 20.9 /
  40.1 ms, an on-demand Full over 1600 px 38.7 / 64.6 ms; cached 0.13–0.23 ms; before-side
  bundle reads 0.32–0.54 ms.
  Required equalities: the logical TOTAL
  `7bfbcb752c7d16c3b673c270650753203247f5b394c455255cfbe0ade6e88438` over 80,956 rows and
  the separate attachment identity, dimensions and source-type digests; every count; per-mode
  ledger-verify source digests; the pipeline counters; ordered ranked-result digests for
  the 10-case `product-diagnostic-v3` suite (SHA-256
  `12e38e5ecc9a0e3d89bdd15b4c9fcc429defd07325f685cb108e91a97465aee7`); and byte equality
  of every swept rail, tile, tile2x and over-1600-pixel preview with the before side's
  bundle members. Result: every equality held in every run (ordered hits
  `a0d0e470…3b152` on both sides; rail, tile, tile2x, preview and Full byte-equal for
  1,076/1,076 attachments). Real-data parity covers stills only; animations, BMP, ICO and
  EXIF orientations are pinned by the synthesized media corpus. The intended differences
  are attachment media types, byte lengths and digests (now in original space) and the
  absence of rendition maps. [Retained evidence](../tools/image-bench/results-2026-11-01-defer.json)
  records the binary, manifest and suite checksums, every run, the machine and its load.
- Inline-image recognition is adapter-specific; content-addressing, durability, and serving
  are shared projection facilities. The retained `image-assets-2026-08-29` pair used the same
  checksummed, permission-read-only 88,498,056-byte Claude transcript on one macOS/aarch64
  machine. Its 56 image records decoded to 54 unique original PNG/JPEG files (15,489,826 bytes).
  SQLite fell from 43,712,512 to 22,622,208 bytes (-48.2%); SQLite plus image members was
  38,112,034 bytes (-12.8%), because decoded binaries avoid Base64 expansion. `tool_payload`
  fell from 29,220,858 to 8,184,806 bytes (-72.0%). Canonical application moved from 1.074 s
  to 1.017 s (-5.3%) even after 40.3 ms of image materialization; tool-result writes moved
  from 45.7 ms to 19.0 ms. The raw ledger remained 89,294,939 bytes and therefore lossless.
  Every decoded byte and every non-image payload field matched. A frozen 100-cycle product-query
  campaign retained exact hit counts and ranked-result digests; p95 moved about +1.1% in both
  search lanes, which is treated as run noise because detached FTS does not read `tool_payload`.
  This is one payload-heavy file, not evidence for whole-roster wall-time extrapolation.
- Private-cold relational reconciliation is now a generation-scoped RAM fold rather than a
  per-fragment SQLite loop. The `cold-tool-ram-reconcile-2026-08-30` pair used that same
  permission-read-only 88,498,056-byte Claude transcript (SHA-256
  `7ecfbffce129ee8c0fc07e2b0b28325f569227cc32cb1894aa9c67327dc02c96`) on the same
  macOS/aarch64 machine, release builds, and identical CLI/configuration. Baseline `d4abca8`
  versus the final, retry-hardened candidate moved canonical apply from 4.079 s to 0.171 s
  (-95.8%), total store apply from 4.172 s to 0.349 s, and process wall from 5.02 s to
  1.29 s. The candidate spent 26.3 ms folding 2,566 correlations in RAM and 32.1 ms
  inserting 5,132 reduced facts;
  tool-result lookup/write timers fell from 1.799 s/59.6 ms to zero because each final tool
  row was inserted once. One max timestamp touch per affected session reduced touch attempts
  from 8,011 to 2,880. Deferring tool rows moved 3,926 provisional ordinals into the global
  38.1 ms renumber pass, which is included in the wall result. Both sides retained 24,854
  parsed records, 12,557 ops, 3,934 messages, 2,566 tool rows, 5,132 reduced inputs, 868 edits,
  equal usage/aggregate rows, zero logical `EXCEPT` differences after mapping
  surrogate message IDs, and passing quick/foreign-key checks. Frozen search campaign
  `67b44f4c6ec55edea241aaeb6760b725580d8d1c52fae599b2e00b6fbc9a6b2a` used the
  checksummed `product-diagnostic-v2` suite (BLAKE3
  `00dcab42b607869ed696fe70caed9ab16c7ffe3507453e8f3ffc2ebccbc4fbe1`), 5 warmups and
  100 cycles; the comparison passed equal schema/configuration, logical counts, filters, hit
  counts, and ordered-result digests. This optimization applies to every adapter emitting the
  universal `Message::ToolUse` / `ToolUpdate` / response-usage / file-edit vocabulary. The later
  schema-11 storage-boundary change removes the reduced-fact writes too; its performance claim
  requires a new frozen before/after pair rather than reusing this earlier measurement.
- Enforcing CHECK constraints while private cold rows are written, so that the final
  `quick_check` could skip CHECK evaluation, is store-wide and rejected. SQLite re-checks a
  CHECK on every write that touches its columns, so the gate would hold, and on the
  2026-08-26 frozen snapshot the final `quick_check` fell from 4.4–4.8 to 1.0–1.9 CPU-s. But
  cold rows are written through single-row prepared INSERTs, and every execution of the
  message INSERT rebuilds nine ephemeral b-trees for the CHECKs' `IN (...)` lists of three or
  more constants (53 keys): about 7.0 CPU-s for 357k tool rows and 1.1 CPU-s for 153k other
  rows. Claude's tool-row writes sit in its admission on the critical path; at load ~190 they
  went from 7.6 s to 36.0 s while validation fell from 16.9 s to 5.9 s. The candidate is the
  last commit of `cold/t1-final` (2026-09-27), not merged. It needs batched cold inserts or
  CHECKs without long `IN` lists first.

The applicability is general; unpaired saving estimates are not. Always-on split counters
attribute replay cost by adapter and canonical statement family. The former target-aware SQLite
pending gate at `8fc0b50` was useful historical evidence (7.905 s to 0.424 s on the frozen
ledger), but schema 11 deletes that SQL path entirely. A new frozen campaign must measure the
RAM-only implementation before any further wall-time claim is merge-admissible.

The schema-11 storage-boundary validation replayed the same permission-read-only 26-segment
Claude ledger twice after the final code change: 1,241,440 records, 5,445 sources, 5,933 sessions,
329,955 messages, 208,124 resolved tool rows, and 41,786 file edits. Final release wall was
95.43 s (the preceding run was 95.90 s), with 24.818 s canonical apply, 9.346 s normalization,
6.645 s global renumbering, 17.959 s detached search build, passing `quick_check`/foreign keys,
and zero private reconciliation objects. The canonical SQLite file fell from the retained
schema-10 artifact's 1,344,462,848 bytes to 666,062,848 bytes (-50.5%); detached search stayed
effectively flat at about 394 MiB. `tool_update_fact` plus its two indexes had occupied about
447 MiB, while removing opener/merge state from `message` cut that table from about 503 MiB to
274 MiB. Public message/tool/title/file-edit/usage rows matched after excluding surrogate ids and
source-provenance keys. The audit also found 6,415 historical `workspace_obs.git_repo` values that
the old live path had inferred from a checkout but never captured in the ledger. Schema 12 removes
that relation entirely: one primary cwd and its meta-settled local checkout identity are captured
in the ledgered meta phase, and stream projection has no ownership mutation op. Peak RSS was 3.64 GB, so partitioning the disposable cold RAM
fold is the next measured memory target. There is no speedup claim here: an exact same-machine
schema-10 rerun is still required before attributing the roughly 95-second absolute wall.

The private-generation insert-first candidate at `207bc37` exercised all 786,004 message
attempts and fell back on 17,724 legitimate repeated timeline identities. Message identity
lookup plus write moved from 22.601 s to 20.859 s (−1.742 s / −7.7%), but total canonical
apply regressed from 36.923 s to 38.065 s. SQLite still probes the unique timeline index
inside an insert, so the explicit 13.275 s lookup timer was not an independently removable
cost. The five campaign cardinalities matched exactly; the performance gate failed before
ranked-search comparison, and `c6319e6` reverted the candidate. The current path therefore
retains measured ceilings of 13.275 s for message identity lookups, 9.327 s for message
writes, 4.286 s for tool-result writes, and 1.034 s for session touches. These are costs,
not additive saving
promises. The corpus now has one non-empty SQLite snapshot source, but it is not large
enough to transfer JSONL batching or throughput results to Hermes/OpenCode; those claims
still require a driver-specific frozen pair or a declared production-weighted agent mix.

- sonic-rs (or simd-json) for JSONL; rayon parallelism across files for backfill;
  blake3 for content hashes and ledger-frame checksums.
- Batched writes; prepared-statement caches; mmap reads for big transcripts.
- Private cold loads capture adapters into independent RAM planners, precompute presentation
  order, and feed closed runtimes to one canonical writer. A normal fresh `serve` streams instead:
  each source enters the canonical writer as a closed source while capture continues; a root-tree
  runtime (Claude Code, Codex) walks newest trees first and admits each closure-proven tree (fold,
  final tool rows, Pending flip) once its sources have committed, and everything else is admitted
  when its runtime's capture closes. Fresh serve
  places that canonical schema in named shared memory: metadata is immediately public and each
  flipped tree or completed runtime becomes transactionally readable before the global set-based
  gate. It then
  installs one validated disk copy and atomically retargets readers. Cross-session aggregates are
  unavailable until that retarget, and the app bounds their post-publication fan-out. Existing
  complete projections enter live maintenance immediately and run only bounded metadata plus forced
  cursor-relative catch-up; legacy incomplete disk projections keep the per-file WAL resume path.
  FTS is always a detached generation. Live batches
  and replacement swaps remain transactionally canonical and rebuild each distinct affected usage
  bucket once.
- Detached search construction resolves message/tool column positions once per SELECT and reuses
  the ordinary typed decoder and its validation. Single-row callers retain named-column decoding;
  cached positions are derived from the actual statement, including session-scoped repair scans,
  and so are the document's id, runtime, agent, project, timestamp and kind columns (by-name
  lookups had cost more than decoding the entries). The canonical snapshot keeps ordinary reads,
  not a memory map: the map saved little and would turn a read I/O error into a crash. The
  unpublished FTS generation uses a 512 MiB pager
  cache, released when its build connection closes, so a whole generation (about 250 MB) never
  spills and is never read back from the file during its index, check and commit. The generation
  carries one metadata index, `search_document_session`, for live repair's per-session deletes:
  with no planner statistics every filter combination the backend accepts plans from the FTS
  match and joins documents by rowid (a unit test checks all 384 shapes), so the runtime, agent,
  project, ts, kind and error indexes and the database-wide `ANALYZE` were pure build cost.
  Generations built before 2026-09-27 keep those indexes and statistics and remain valid under
  search schema 4; with statistics, only five-or-more-filter combinations mixing API-only runtime,
  session or time filters with a very rare value ever planned through them. Publication is gated
  by one `PRAGMA quick_check` on the read-write build connection: in the bundled SQLite (3.44 and
  later) it also runs FTS5's integrity method, the same checksum verification as the
  `'integrity-check'` command, which the build used to issue as well, re-tokenizing every
  document twice; a unit test pins that `quick_check` reports FTS5 index damage. Search
  extraction, member verification, the page walk, the FTS5 verification, syncs, and atomic
  generation publication remain part of the measured work. SQLite documents this
  [connection-local, demand-allocated cache setting](https://www.sqlite.org/pragma.html#pragma_cache_size).
  Frozen campaign `rosetta-cold-ingest-20260906` compared the retained `7e6b873` working-tree
  binary with this change on an Apple M1 Max / 64 GiB, macOS 26.5.2 arm64, Rust 1.97.1 release,
  system volume, warm filesystem cache. It reused 200 read-only Claude Code/Codex JSONL files,
  200,000 records / 316,975,655 bytes; source manifest SHA-256
  `f7c85b319eeb1779a0e29f3dba39bc6be29a221cda09a082109c37b3a3b2fb93`.
  Three alternating pairs used `ingest --experiment-parallel-cold
  --experiment-cold-completion-order --experiment-async-ledger --experiment-sqlite-in-memory`
  with identical enrollment, source snapshot, and profiling. Full-command median elapsed fell
  **13.718 → 11.677 s (−14.9%)**, with ranges 13.510–15.258 and 11.021–12.548 s;
  detached-search median **8.175 → 5.710 s (−30.2%)**; median peak RSS
  **1,448.9 → 1,421.4 MiB**. An additional ordinary fresh-`serve` pair, polled through
  `/api/status` every 50 ms without a renderer, reached search-ready at 12.852 → 10.577 s;
  canonical-ready was 5.801 → 5.292 s. This is corroborating evidence from one readiness pair.
  All six finite builds, both fresh
  serves, and a candidate replay of the frozen baseline ledger have identical normalized digests
  across 17 canonical tables and all five search lanes: 120,151 messages/search documents,
  200 sessions, 5,485 file edits, 836 usage buckets, zero drift. Normalization excludes only
  process-time/audit/checkpoint bookkeeping and maps surrogate IDs to stable identities.
  The required `search-bench` comparison passes with 16 product-grammar diagnostic cases
  (six return hits), five warmups and 100 measured cycles in each shared/fresh backend lane:
  6,400 measured queries across the pair, identical counts and ranked-result digests. Its frozen
  campaign is `bedd27c9d6e301126edcdcce72b1d09ece99328318bcf980ef85ce2955fa3f27`;
  query-suite SHA-256 is `9ce28aa99fe0eeda42a3769872b46deb993200b1e696424e3b40f4ee076ace44`.
  This diagnostic mix does not establish production query weighting. Workspace validation passes
  842 tests (one opt-in watcher test ignored); formatting passes, and workspace/all-target Clippy
  passes with only the existing `large_enum_variant` category excluded.
  Initial exploratory runs that exhausted disk headroom were discarded and both sides rerun;
  retained repeat databases are losslessly archived with verified per-file hashes.
- *Amended (2026-11-29):* a stop ends the detached build within one part's commit, whatever the
  generation's size. The private build commits after every 4,096 documents, and each commit pushes
  its part to the disk with a plain sync (`synchronous = NORMAL`), so no commit writes more than a
  few megabytes and the pager cache still holds every page for the index and the check. It keeps no
  rollback journal (`journal_mode = OFF`): a stopped or failed build is discarded whole, and closing
  it writes nothing. The stop is looked at every 1,024 documents, after the last one and before the
  `quick_check`, and a watcher interrupts the build connection within 10 ms of a stop, so a statement
  under way ends with `SQLITE_INTERRUPT`; the generation's own full sync runs on a helper thread that
  a stop does not wait for. Before, the build's one commit wrote the whole generation, and a stop
  waited for it and for the check: 5.3 s on a USB disk for 122,153 documents (about 200 MB), which
  held a store's delete (it joins the store's search worker) and the daemon's stop. A first build
  now spends about 30 plain syncs on 122,000 documents; the search-ready figure of a large snapshot
  has not been measured again.
- A first cold projection now requires both the projection and ledger destination to be
  absent. It buffer-flushes into a same-filesystem named `<ledger>.staged` tree whose durable
  manifest preserves enrollment/root binding across process exits, syncs every staged segment
  plus child-to-parent directory entries, atomically promotes the whole tree,
  syncs its parent, and only then installs the validated SQLite file. A missing projection
  beside an unmarked existing ledger normally fails closed to `rebuild`, preventing generation
  collisions. A marked staged/public cold generation instead replays sealed evidence into RAM and
  finishes raw-only sources at a strictly newer generation (sealing the staged prefix of one whose
  file is gone, as a fresh build seals a source cut short), holding every session Pending until it
  publishes. `--restart-incomplete` archives only
  explicit legacy artifact sets under the projection lock.
  Existing/live projections retain ledger-sync-before-visible-SQLite ordering. The frozen
  pair measured segment syncs at 7,435 → 66 and ledger time at 96.64 s → 18.02 s; twelve
  directory barriers cost 0.0005 s. The zstd container's pair (2026-09-04; synthetic
  claude-code corpus of 400 files / 113,006 records / 1.114 GB with a sha256 manifest, seed
  20260904; release builds of de8f074 vs ac4f142 in separate worktrees; Apple M1 Max carrying
  unrelated load 67→15; three alternating rounds, page cache warmed): ledger on disk
  1,118,207,122 → 199,120,503 bytes (5.62×); ingest wall 42.2/39.6/43.7 s → 47.9/40.1/42.8 s
  (rounds 2–3 within ±2%), ledger worker time 2.4–4.0 s → 4.5–5.3 s, user CPU +3.5 s,
  peak RSS 2,410 → 2,408 MiB; rebuild 34.9/35.8/37.8 s → 54.5/37.4/38.9 s with ledger read
  2.4 s → 3.7–5.1 s per replay (the decode; the raw side read from cache); 113,807 frames,
  146,636 ops, and every projection table equal on all six runs. So: storage 5.6× smaller,
  ingest unchanged within noise because the work lands on the ledger worker, and a
  warm-cache rebuild a few percent slower — the cold-cache case, where 5.6× fewer bytes
  come off disk, was not measured. Search is independently disposable and may never
  delay canonical correctness validation.
- Frozen campaign `cold-topsteps-20260925` covers the owned cold-batch transfer,
  borrowed opener selection, driver-only indexed live polling, and deferred partial search
  index described above. It reuses the permission-read-only Claude/Codex snapshot from
  `cold-sources-20260826`: 57,175 files / 10,993,320,551 bytes, manifest SHA-256
  `7428042f111a62a3b0214f92e0345eb8b2e786661201a3ae3bf5c5d4e7b69e1c`; query-suite SHA-256
  `12e38e5ecc9a0e3d89bdd15b4c9fcc429defd07325f685cb108e91a97465aee7`.
  Serial single-agent release `serve` pairs on the M1 Max/64 GiB Mac, with SamsungRed outputs
  and un-evicted filesystem caches, match all 17 normalized canonical tables, every asset,
  and 8,000 measured ranked-search queries. Source hashes and file sets were reverified.
  Claude's publication-to-observed-indexing interval fell 13.70 → 1.57 s. On the same
  candidate database, forcing a payload-table count scan took 5.419 s versus 0.00937 s
  through the covering partial index (Codex: 2.417 versus 0.00337 s); the full visitor also
  uses that index in id order. Whole-startup percentages are deliberately unclaimed:
  Claude reached full readiness at 129.46 → 124.85 s, Codex at 41.85 → 57.87 s, and an
  unchanged-binary Codex control later took 182.48 s on identical input as host load reached
  424. RSS is likewise confounded by compression/paging. The ordinary regression suite
  passes 256 tests (one opt-in test ignored), and affected-crate/all-target Clippy passes
  with warnings denied. Exact binary/code hashes, commands, stage/resource observations,
  equality results and harnesses remain in `/private/tmp/rosetta-cold-topsteps-20260925/`;
  derived data trees were removed only after the pair and query checks passed.
- Frozen campaign `capture-opt-20260925` reuses that same read-only snapshot and query suite
  for bounded raw-ledger grouping and private async checkpoint coalescing. Small records share
  the existing batch-frame format with a 1 MiB body cap; large records remain direct. Private
  intermediate compression flushes coalesce until metadata, a source seal or rotation, while
  the final joined sync barrier and ordinary live durability remain intact. Claude/Codex frame
  counts fall 1,221,418 → 24,130 / 885,677 → 6,754; flushes fall 11,572 → 8,206 / 1,890 → 783.
  Alternating synchronous ledger-only probes on frozen large files measured mean time reductions
  of 12.5% / 21.5%, with identical decoded records. A delimiter-scanning experiment was reverted
  because warmed-cache results did not establish a robust improvement. Full fresh-serve readiness
  was 93.01 → 1,583.37 s / 54.19 → 286.47 s under sharply different host pressure, so no full-startup
  speedup is established: load reached 737 on ten cores, and Claude capture averaged only 0.12
  CPU cores versus 0.92 in the baseline. Ordered raw/seal digests, all 17 canonical tables,
  every asset and 8,000 measured ranked-search queries match; all source checksums were reverified.
  The affected suite passes 230 tests (two existing opt-in tests ignored), Clippy with warnings
  denied and formatting. Evidence and harnesses remain in `/private/tmp/rosetta-capture-opt-20260925/`;
  the [capture investigation](COLD_START_INVESTIGATION_2026-09-25.md#capture-investigation-and-ledger-optimization)
  records all timings, hashes and limitations. Derived output trees were removed after validation.
- Frozen campaign `apply-opt-20260925` uses the same read-only snapshot, checksummed query
  suite, M1 Max/64 GiB machine, and serial fresh release-serve configuration above. Cursor-local
  generation eviction replaces whole-buffer scans; borrowed fields and patches avoid repeated
  payload copies; cold session touches coalesce; tool activity bounds enter the initial insert.
  Session-touch SQL calls fall 397,583 → 10,574 for Claude and 48,849 → 568 for Codex.
  Ordered raw/seal digests, all 17 logical canonical tables, assets, and 8,000 measured ranked
  searches match, with source checksums reverified. Store/pipeline tests pass 240 cases (one
  opt-in ignored), and affected-crate all-target Clippy passes with warnings denied.
  Full readiness was 137.20 → 105.30 s / 77.62 → 61.77 s, but Claude apply itself was
  24.75 → 26.88 s and Codex 8.83 → 8.41 s under different host pressure: these results do
  not establish a code-only startup speedup. Binary/source hashes, stage/resource data,
  equality reports, and harnesses remain in `/private/tmp/rosetta-apply-opt-20260925/`;
  the [application investigation](COLD_START_INVESTIGATION_2026-09-25.md#applyreconciliation-optimization--2026-09-25)
  includes the later full live-history measurements and their limitations.
- Every `src_cursor` reconciliation predicate has a matching index. Query-plan tests pin
  these indexes because one missing provenance index turns source activation quadratic.
- A performance optimization is merge-admissible only with a frozen before/after pair
  from the same permission-read-only checksummed source snapshot for cold-write work or
  the same ledger for replay work, plus one checksummed query suite, campaign ID, machine,
  configuration, logical projection counts, and ranked-result digests. Estimates and
  unpaired organic runs remain planning evidence. The first search step is the FTS5
  p50/p95/p99 baseline; a Tantivy bake-off starts only if the declared or observed query
  mix misses the product objective or relevance/availability requires it.
- Memory-first fan-out for live streams (§5.2); DB commit is not on the notify path.
- Budgets asserted in CI-able bench: full `~/.claude` cold backfill < 5 s per GB of
  transcripts; watch-event → subscriber frame p99 < 20 ms; search p99 < 50 ms warm.
  *Amended (2026-11-28):* the 20 ms watch-to-frame budget is still unmeasured. The live
  budgets below are measured and held.

**The live budgets (2026-11-28).** `crates/rosettad/tests/live_budgets.rs` holds six:

| Budget | Limit | What is measured |
|---|---|---|
| `append-readable-p99` | 100 ms | from the write to the first timeline read that holds the line, nearest rank over 100 appends |
| `restart-append-readable` | 2,000 ms | a line appended to the newest conversation while the daemon was down, readable after a warm restart's `ready` line |
| `restart-known-session-readable` | 1,000 ms | the same measurement, judged against the known-session limit |
| `added-root-listed` | 2,000 ms | from the `ready` line until every conversation of a root enrolled at that restart is listed |
| `stop-honoured` | 1,000 ms | SIGINT to exit at six points: mid first import, the ready line, inside the inventory skim, once a restart's line is readable, during an added root's first reading, quiet live; a cold build's reported ledger sync is recorded apart and not charged |
| `turns-open-one-request` | 1 request | a session of 10,000 rows opens at its end in ONE request of the read by turns (the newest 20 turns, its last prompt and reply inline); its record says `limit` and `measured` (requests), never `_ms` |

How they are held: every leg runs at a small scale on every `cargo test`, timing-free (a ceiling
means broken, never slow), asserting what holds on any machine (the watcher carries appends, a
warm start over an unchanged inventory admits nothing, an added root is listed, every SIGINT
exits 0, a 10,000-row session opens in one request). The timed legs are `#[ignore]`d,
release-only, and fail once listing every miss:
`cargo test -p rosettad --release --test live_budgets -- --ignored --nocapture --test-threads=1`,
on 30,000 conversations with no child session, on 6,000 whose 600 children arrived after the
first import, on a snapshot of a real history (`ROSETTA_BUDGET_SNAPSHOT`; unset, it prints a
`skip` record), and on 30,000 Codex rollouts. Knobs: `ROSETTA_BUDGET_WORK`,
`ROSETTA_BUDGET_KEEP=1`, `ROSETTA_BUDGET_DAEMON` (a control daemon the harness runs). Each run
prints `budget`, `warm-start` and `stop` JSON lines, a `figure` record for a measurement no budget
judges, and notes led by `# `: each append's own account read in process (the live runner the
daemon runs, over its projection and ledger), with the raw ledger's sync said apart; every counter
a measured restart's stages moved; the cursor table's plans, statistics and page runs; the
daemon's footprint; the log's length at each stop. Timing gates stay local: shared CI runners make
them liars.

**Budget 1 is held on a quiet disk.** The daemon makes each batch of lines safe on disk (the raw
ledger's sync) before it says they are there, and keeps doing so. `append-readable-p99` is held by
the timed test on a quiet disk, with the sync time reported apart; a run on a shared or busy drive
records it and is not held for it. The restart promise (`restart-*`) holds for an agent that keeps
a session as one plain file (the 128 most recent, read by the warm start's first tail); a Codex
session, or one kept across several files, is readable once its folder has been looked over, and
its figure is recorded, judged by no budget.

The last figures (2026-11-29, release builds, one run each, on a laptop with the work folder on a
USB drive shared with other work; the 30,000 corpus was read with a cold page cache, its measured
restart's skim reading 1.6 GB in 42.2 s):

| Leg | Append p50 / p99 | Restart readable | Added root listed | Stops | One request |
|---|---|---|---|---|---|
| 30,000, no child | 41.4 / 161.0 ms (miss) | 218.9 ms | 1,644.7 ms | 112.3–681.7 ms (the quiet-live stop 681.7 ms) | 2.5 ms |
| 6,000, children after import | 33.1 / 229.7 ms (miss) | 101.0 ms | 490.3 ms | 15.2–408.0 ms | 3.2 ms |
| Codex, 30,000 rollouts | | 7,478.8 ms (`figure`, 2026-11-28) | | | |

Every budget but the first holds on both legs. On 2026-11-28 the 30,000 leg also missed
`added-root-listed` (2,505.4 ms) and `stop-honoured` (the quiet-live stop, 4,521.6 ms). A slow
quiet-live stop is SQLite folding the projection's whole log at the stop. The one cause found, the
rendition sweep's list read at utility QoS holding a read snapshot open on a cold page cache, is
mended (the sweep reads its list at its own priority, under image renditions above), and the stop
then took 681.7 ms with 8.8 MiB of log before it.

On the same drive the raw ledger's sync is p50 11 ms and p99 17 to 20 ms an append, read in
process. Budget 1's tail is not the sync: committed less the sync, its p99 is 309.3 ms at 30,000
and 290.3 ms at 6,000. At 6,000, in process, two or three appends in a hundred carry SQLite's WAL
checkpoint inside their commit (about 300 ms each, once in about 33 appends), and the black box's
slow appends sit near the projection file's writes rather than inside them (2026-11-28); at 30,000
the daemon's own tail is not located: two of its three appends over 100 ms (2026-11-29) wrote no
projection file. At join time (2026-11-26) the two restart budgets and the added root were green
twice each on the 30,000 leg after the first tail read only the newest transcripts' cursors (0.22 s
after the write with a cold page cache). Budget 5's request takes 2.2 to 3.2 ms (about 83 KB).
An old page of a 10,000-row session whose agent records no ends costs 7 ms, 2.5 ms with ends.

## 8. Workspace layout

```
rosetta/
├── Cargo.toml                # Rust workspace; every member is under crates/
├── CLAUDE.md                 # project rules for Claude sessions
├── rust-toolchain.toml       # pinned toolchain
├── docs/
│   ├── ARCHITECTURE.md       # this document (living)
│   └── groundtruth/
│       ├── RESEARCH_PLAN.md  # per-agent sourcing plans + survey (living)
│       └── PATTERNS.md       # Phase-2 cross-agent synthesis (future)
├── crates/
│   ├── adapter-support/      # permissive raw-parser + replay-test primitives
│   ├── core/                 # canonical model (hypothesis), ids, versions   (L2 heart)
│   ├── capture/              # watcher, tailers (tail-append JSONL / whole-file
│   │                         #   JSON / SQLite WAL), cursors, raw ledger     (L2 runtime)
│   ├── adapters/             # one production parser crate per captured agent
│   │   ├── claude-code/
│   │   └── codex/
│   ├── pipeline/             # ingest orchestration, analyzers, replay       (L2 runtime, Phase 3)
│   ├── store/                # canonical SQLite projection + search repair log (L2 persistence, Phase 3)
│   ├── search/               # detached FTS5 sidecar + publication worker   (L3 search boundary)
│   ├── protocol/             # wire types (serde + ts-rs), versions          (L3 contract, Phase 4)
│   ├── server/               # axum REST + WS services                       (L3 runtime, Phase 4)
│   ├── search-bench/         # frozen-input search percentile campaigns     (evidence)
│   └── rosettad/             # binary: daemon + CLI (run, backfill, probe,
│                             #   replay-diff, search, doctor)
├── groundtruth/              # DATA ONLY; one directory per roster agent
│   ├── claude-code/          # layout, sources, fixtures, canonical JSON+HTML
│   ├── codex/
│   └── …                     # watch.toml first; evidence added breadth-first
├── tools/groundtruth/        # stdlib Python evidence pipeline               (Phase 1)
├── clients/                  # generated consumer packages, e.g. typescript/ (Phase 4)
└── .github/workflows/        # ci.yml; prices.yml (§4.1.3); release-watch.yml when
                              #   automation is enabled
```

Dependency rule (enforced, not aspirational): `adapters → {core, adapter-support}`;
`pipeline → {core, capture, store, adapters}`; `server → {core, protocol, store}`;
**`core` and `protocol` depend on almost nothing**; nothing depends on `rosettad`.
Python tools read and write ground-truth data but are outside the Cargo graph.
Production crates never import development tooling or intermediate evidence.

## 9. Testing strategy

1. **Fixture corpus** per agent per version, replayed in CI (parse → normalize → golden).
2. **Differential replay**: new normalizer vs old over the full ledger, diff report.
3. **Tailer property tests**: random truncation/rewrite/partial-line torture.
4. **Contract goldens**: recorded observe/metrics WS sessions per protocol version.
5. **Probe in anger**: run `rosetta probe` against the live home dirs after every agent
   update; drift report drives fixture refresh.
6. **Streamed cold-build harness** (R1, 2026-11-02): `crates/rosettad/tests/streamed_*.rs` over
   shared `tests/support/` (fixtures and the cross-tree reference adapter generated in each test's
   own temp home; the path-walk harness; a logical projection dump that maps cursors to paths and
   message ids to timeline ids; a copy of the round-robin writer loop for in-process builds).
   Every fixture corpus is built under path, recency, reversed and seeded tree orders, serial and
   on a chaos pool, and must equal the path walk logically and in `sourceSetDigest`; a commit
   observer audits visibility after every writer commit; grep tests list every `ORDER BY` over
   message rowids and every store `transaction()`, failing on a new one. What needs a hidden knob
   of the real daemon — the walk probe, the writer's counters, scaled budget classes — runs in
   the crate against the real `serve` and writer (`rosettad/src/serve/resume_kill_tests.rs`,
   `command_stage_tests.rs`, `cold_stream/writer_e2e_tests.rs`), reusing `tests/support/`. A
   test's comment names the mutation it must catch, so a reviewer can repeat it.

## 10. Roadmap — layer by layer, breadth-first

Vertical feature slices built on one agent are how spaghetti overfit its canonical model
to Claude Code — every later adapter had to contort to fit. Rosetta is built **layer by
layer**, and each layer is validated across the whole agent roster before the next
layer's design is frozen.

- **Phase 1 — Ground truth (L1), across all mainstream agents.**
  Execute [groundtruth/RESEARCH_PLAN.md](groundtruth/RESEARCH_PLAN.md) over the roster
  (Claude Code, Codex, Grok, Antigravity, Copilot CLI, OpenCode, Kimi CLI, Hermes, Pi,
  …): per-agent layout manifests, versioned raw schemas, fixture farm, and release-watch
  automation.
  *Exit: every roster agent has a committed layout manifest, raw types, per-version
  fixtures, and green parse-replay in CI.*
- **Phase 2 — Pattern synthesis (L2 design).**
  A cross-agent comparison distills the common shapes (sessions, entries, tool calls,
  usage metrics, artifacts) and their per-agent variance; the §4 canonical model is
  revised from that evidence and ratified as v1, with per-agent mapping notes.
  *Exit: canonical model validated against the full roster's ground truth.*
- **Phase 3 — Runtime ingestion + normalizer (L2), across all agents.**
  Watcher/tailers, raw ledger, `normalize()` per adapter, analyzers, store
  projection, and differential replay.
  *Exit: the entire fixture corpus normalizes clean; goldens stable.*
- **Phase 4 — Service provider (L3).**
  Search, observe, metrics over the now-stable canonical store; generated TS clients;
  consumer migrations (agent-view app, chopsticks).
  *Exit: spaghetti decommissionable.*

## 11. Open decisions (defaults chosen, cheap to revisit)

| Decision | Default | Revisit when |
|---|---|---|
| FTS5 vs Tantivy | detached FTS5 sidecar today; Tantivy prototype remains benchmark-only | revisit with judged relevance + declared/observed query mix + accepted storage margin; FTS5 coherence/crash gates are already implemented |
| WS vs SSE for streams | WS (bidirectional subscribe/ack) | if consumers end up read-only-simple |
| Ledger retention | keep forever; segments zstd-compressed since 2026-09-04 (`ledger compact` for older ones); no segment GC yet | compressed ledger > tens of GB |
| Image-member retention | keep immutable content-addressed members; image GC prunes unreferenced image members and stale or orphan rendition caches after a rebuild and right after a fresh RAM or resumed publication (2026-11-01); warm starts never prune. Video members (`.mp4`, `.mov`; 2026-11-12) were never collected, referenced or not: up to 64 MiB each, and the ledger keeps a copy in every source generation that captured or carried one. *Superseded 2026-11-28:* every member kind is collected after a reload's purge, a store's rebuild, `rosettad rebuild` and a fresh or resumed RAM publication (§ "Stores", purge and rebuild); warm starts still never sweep | `.assets/` growth between those points justifies a ledger-derived mark/sweep under the projection lock, or the post-publication reference scan shows in large-corpus startup time; unreferenced video members (a source deleted or replaced without the file) take measurable disk |
| Grok/Codex priority | after M2 | chopsticks needs them sooner |
| UDS transport | not in v1 | localhost TCP shows up in profiles |
| Daemon access control | DECIDED 2026-09-30: open on its listener by default (unchanged); `--token-file` bearer on every route and upgrade; per-session HMAC-SHA256 grants over RFC 8785 JSON with `--grant-key-file`; the Origin rule is the browser guard and never a credential (`docs/AUTH.md`) | a supervisor needs revocation, one grant for a session tree, or UDS lands |
| Enrolled-set live mutation | the `--enroll` file is read once at start; the supervisor restarts the daemon when a persona is added or retired, or when a kind is checked or UN-checked — the restart re-derives consent from the file in both directions, including out of a pending cold generation (2026-09-12). *Amended 2026-11-28:* a format-2 record of stores is reloaded while the daemon serves, and a store is deleted with it up (§ "Stores"); format 1 keeps the restart | a restart per persona change costs the app a visible reconnect, or a persona is created faster than a restart settles |
| Usage outside transcripts | requests an agent never records (Claude Code background title/summary calls) are out of coverage and labelled so (2026-09-22) | an agent records them somewhere Rosetta already captures |
| Aggregate samples on tiered models | a counted aggregate is estimated as equal requests at its average prompt (2026-09-23); an uncounted one prices only when its prompt tokens cannot have crossed a tier start, otherwise it is unpriced (2026-09-22) | a producer starts reporting per-request usage, or an uncounted producer exposes a count |
| Residency and regional premiums | a `route` qualifier prices only through a cited overlay premium; otherwise the record is unpriced (2026-09-22) | such routes appear in real data |
| Rediscover without restart | roll-call discovery runs once at start; a kind installed later is seen on the next start (2026-09-12) | the app wants a "rescan" affordance, or the supervisor needs to enroll into a running daemon |
| Visible usage displacement (U-1) | DECIDED 2026-11-02: a fork copy's per-row usage badge may empty once, when its older origin imports after the copy's tree flipped; counted as `usage_displaced_visible` (with rows), the session resynced, no wire flag | more than 1% of 24h-horizon sessions are displaced-visible on the MacBook organic run |
| Root-tree determinism (U-2) | DECIDED 2026-11-02: a root-tree runtime's ledger frame order and message rowids may vary between runs, and on any walk so may which runtime's block of cursor ids comes first (as at 3ca7410); per-source ledger content (`sourceSetDigest`), cursor ids in path rank within each runtime, ledger file ids, the logical projection, ranked search, the walk digest and the publish-or-refuse outcome may not; runtime-admission adapters and `--experiment-cold-admission runtime` stay byte-identical | a consumer needs physical-order or rowid stability across runs |

## HTML review artifacts (2026-10-30)

An artifact is an HTML review/design deliverable explicitly presented by an
agent. Creating, editing, or reading an HTML source file is not sufficient.
Media attachments keep their existing ingestion and presentation path. Since
2026-11-12 a sent image or MP4/MOV video uses this section's capture mechanism,
the `Document` frame, and nothing else of it: it never becomes an artifact or a
library entry (*Sent media in the Document frame*, below).

The global Artifacts button sits beside global search. Its library lists
presented artifacts across admitted sessions, opens their captured HTML, and
links to the exact originating session and transcript entry. Display titles
and filenames are separate facts. Missing content remains a visible artifact
with an honest availability state, not a missing list entry.

1. Adapters emit typed HTML publication facts with their exact session and
   transcript anchor. Native artifact identity/version are retained when
   actually recorded; a path-derived identity is session-scoped.
2. Publication rows are canonical user-facing records, not a normalized
   reconciliation journal. They follow their source generation's ordinary
   activation, replacement, exclusion, and deletion rules.
3. Capture snapshots only explicitly presented HTML, from its recorded path
   or an identified recovery source, with bounded, stable regular-file reads.
   Filename equality alone never establishes identity. The raw ledger retains these bytes and their
   source coordinates before a projection can expose them. Rebuild never
   reads today's filesystem to invent historical content.
4. Snapshot observation time is distinct from publication time. Importing an
   old transcript can capture today's available file, but cannot claim those
   bytes are the original published revision. Missing, changed, oversized,
   or unsupported content must be represented honestly.
5. Captured HTML is a content-addressed canonical member. Open it through an
   isolated preview, without the app's privileged bridge, alongside source
   and session navigation. Do not execute artifact markup in the host DOM.
6. The global query is bounded and paginated, honors session admission and
   authorization, and includes the source session/agent/project information.
   Repeated publications retain revision history while the list shows the
   current entry for an artifact identity.

Recognition is deliberately evidence-based. Claude Code emits a publication
after a successful `Artifact` publish or `SendUserFile` result, and for explicit
local HTML links in authored assistant text. Native publish correlation survives
adapter checkpoints. `Artifact` read/list/watch/quickstart actions and failed
results are excluded. Direct `file_path`/`path` inputs and a files map with one
HTML `from` source are supported. A single inline HTML member is preserved
directly from the native request after publication succeeds; string values are
content, never paths to read. Inline content has no invented file-observation
timestamp and rebuilds from the original transcript records. Multi-page bundles
are not yet projected.

*Correction (2026-11-05, MA-2a, normalizer 39):* the files-map paragraph above
is wrong about strings. The Artifact tool documents the map as
`{"published/path": "source/path" | {from, contentType} | {artifact, path} | null}`,
with `root` as the base its relative sources resolve against: a string value is a
source path on disk, exactly as a typed `from` is, never inline content. The
recognizer now reads a string as a path (resolved against `root`, then the
working directory), observes that file like any `file_path`, and no longer
emits an inline capture. A `{artifact, path}` member names another artifact's
file and is never read. Normalizer 38's inline rows rebuild as path rows. Codex recognizes its exact `visualize` content reference and explicit
local HTML Markdown links in final assistant messages (including older records
without a phase). CommonMark parsing excludes code, quoted examples, images,
remote URLs and links with source-line anchors. Ordinary file tools do not
create library entries. These recognition rules currently cover Claude Code
and Codex; other adapters keep their existing media behavior.

*Sent files (2026-11-12, normalizer still 39):* a `SendUserFile` result now has
two readers that never overlap. An HTML attachment is a publication, as above.
An image or MP4/MOV attachment is a sent file: a path reference on the tool row
and one `PresentedMedia` fact (§4.1.2, "Sent files"). The sent-file producer
skips every HTML path, and markdown, PDF and untyped attachments present
nothing. The sent-file reader acts only on a remembered `SendUserFile` opener
whose result did not fail and is the only `tool_result` on its line.

The capture layer writes a `Document` ledger frame (tag 7) containing the
original bytes, status, observation time and source offset before checkpointing
or sealing the source. Plain, compressed, synchronous, asynchronous and pooled
capture use the same record. Adapters remain pure. A read is limited to a stable
regular file of at most 16 MiB, accepts UTF-8 or BOM-marked UTF-16LE, and rejects
symlink files, network locators and, since 2026-11-12, any path that is `/dev` or
`/proc` or lies under one (refused before the open). UTF-16LE is converted to UTF-8 only in the
disposable projection; the ledger preserves the source encoding. Projection
assets participate in the streamed queue's byte budget. Source-generation
election controls both publications and observations during replay.

**Sent media in the Document frame (2026-11-12).** The same frame carries the
images and video an agent sent by path (§4.1.2, "Sent files", for the fact and
the attachment). IO stays in the capture layer
(`crates/pipeline/src/presented_media.rs`); adapters and replay read no file.

*Frame.* The frame's metadata tuple has an optional fifth element, the media
claim `{media_type, expected_len}`: the type and size the transcript recorded.
**A frame without a claim is HTML**, and is written byte for byte as before, in
its three- or four-field form. `CapturedDocument::validate` is the one frame
contract: encode refuses exactly the frames decode rejects, because a
checksum-valid frame that decode rejects ends the walk of its whole segment. A
claim needs a non-zero size and a bounded type, a captured media frame holds
exactly `expected_len` bytes, and an uncaptured frame of either kind holds no
bytes and no recovery source. The ledger's prefix walk (`frame_prefix`) now
knows tag 7. Before, every segment holding a `Document` frame read as torn at
its first one, so it never verified clean and was never compacted or
recompressed; such segments, HTML ones in existing ledgers included, now verify
clean and are compactable. `rosettad ledger verify` tallies media frames by
status (§3.5).

*Capture, per fact, in this order.*

1. **The ledger first**, on a pass that can meet earlier frames of the source
   (below). It looks for a `Captured` media frame with the same path and claim:
   the one at this record's offset, otherwise the newest generation's, then the
   lowest offset. If that frame projects, it is used and the filesystem is not
   read. A frame already at this exact generation and offset appends nothing.
   Otherwise a copy is appended at this coordinate with the original
   observation time and `recovered_from = "ledger:<generation>:<offset>"`.
2. **The claim.** A recorded size over the type's limit, or one that would take
   the record's captured bytes past its budget, is `TooLarge` and the file is
   not opened.
3. **The filesystem, under an identity check.** The open is the HTML capture's
   (one shared helper, `open_regular`: absolute, not a `//` network path, not
   `/dev` or `/proc` or under one in any letter case, `O_NOFOLLOW`,
   `O_NONBLOCK`, a regular file). A device or process path is refused before
   any open, because opening one can act on the daemon: `/dev/fd/N` duplicates
   its own descriptor N, reports the regular file behind it and shares its
   read offset. The path's directory is resolved first and refused the same
   way, so a symlinked directory that leads into either tree is no way round
   (`O_NOFOLLOW` guards the last component alone). The producer already skips such a path (§4.1.2), so for a sent
   file this is a second guard; the HTML capture gets the same refusal. The
   file's current length must equal the
   recorded size before a byte is read, the read must return exactly that many
   bytes, and length and modification time must be the same before and after.
   The bytes must then pass the declared type's check: the image header probe,
   or the video `ftyp` rule (§4.1.2), with the detected type equal to the
   declared one.
4. **The ledger after all, on append growth only.** When step 3 captured
   nothing (`Missing`, `ChangedDuringRead` or `Unsupported`) and the pass is
   append growth of a source that already had an active generation (below),
   the ledger is asked the same question as in step 1. A capture it holds for
   this path and claim stands in for the failed observation: a copy with
   `recovered_from`, or nothing appended when the capture already sits at this
   coordinate. A `TooLarge` claim is not looked up, because no capture of it
   could be carried under the same two limits.

| Outcome | Frame status |
| --- | --- |
| Not absolute, a network path, a device or process path, an open error other than not-found, not a regular file | `Unsupported` |
| Nothing at the path | `Missing` |
| Length differs from the recorded size; a short or long read; length or mtime moved under the read | `ChangedDuringRead` |
| Recorded size over the limit or the record's budget (decided from the claim) | `TooLarge` |
| Bytes fail the signature, the probe or a limit | `Unsupported`, bytes dropped |
| Otherwise | `Captured`, with the bytes |

Limits: 32 MiB per image (the image kernel's input limit), 64 MiB per video,
128 MiB of captured bytes per raw record, and the first 32 files of a record.
Every status is kept in the frame. The canonical row has two states, an `Asset`
when a captured frame projected and the path `Reference` otherwise. Size plus
magic is not content identity: capture copies whatever file sits at the
recorded path today with the recorded size and the declared type.

*Which passes ask the ledger.* Only a serial pass that holds a ledger handle,
and only when earlier frames can exist. Three kinds of pass ask it **first**
(step 1):

- a **re-frame**: the JSONL pass resumed a checkpoint of generation above zero
  that has no tail. A rebuild or a stopped-source activation wrote it, so the
  next live pass re-reads the file from byte zero in the same generation, and
  its re-emitted opener rewrites the tool row. Without the lookup that pass
  would re-observe today's filesystem and could turn a captured video back
  into a reference. A fresh cursor never looks.
  **An interrupted re-frame resumes as a re-frame.** Its first committed batch
  writes a tail, so the tail alone would make the pass that resumes (after a
  stop, a kill, a cancellation or a conflict) look like append growth. The
  pipeline checkpoint therefore carries a boolean, `reframing`
  (`PipeCheckpoint`, `crates/pipeline/src/checkpoint.rs`): a re-frame sets it
  on every batch that leaves more of the file to read, the batch that reaches
  the end of the file clears it, and a pass that resumes a checkpoint with it
  set is a re-frame too. A generation restart leaves the re-frame. The field
  is absent when false, so every other checkpoint keeps its exact bytes, an
  older binary reads this one, and the checkpoint version does not move. It is
  cursor state: one flag, no payload;
- a **replacement**: the pass builds a generation above 1 that is not the
  active one (after a normalizer change, a sibling heal or an audit mismatch,
  for example). A capture is carried into the new generation, so the video
  survives its file's deletion;
- a **snapshot or document pass** at a generation above 1.

One kind asks it **afterwards** (step 4): **ordinary append growth** of a JSONL
source that had an active generation before the pass. It reads the file first
and looks in the ledger only after an observation that captured nothing, so a
send whose file is there costs no walk. This covers a record the agent wrote
twice (the repeated opener empties the tool row's attachments and the repeated
result names the same slot at a later offset) and a later call that sends the
same path and size again, each after the file is gone: the row is the asset,
live and rebuilt, and one carried copy is ledgered at the later record.

**A first generation and pooled cold workers never look**, before or after: a
first generation has nothing earlier to find (the one exception is the crash
case under *Accepted limits*), and a pooled worker holds no ledger reader. The snapshot and document drivers have no step 4, because a
snapshot pass is never append growth. **A sliced pass has no step 4 either**
(one carrying a slice budget, the legacy `ColdEngine` lanes): its first slice
activates early, so each later slice of a file never read before would look
like append growth and pay a walk for nothing. The cost is that a record
repeated across slices of that first read, whose file vanished in between,
stays a reference, live and rebuilt alike.

It is one scoped ledger walk per pass, through the pass's own generation: at
the first fact of a pass that asks first, at the first failed observation of
an append pass, and kept for the rest of that pass (dropped if the generation
restarts). It holds at most 256 MiB of earlier bytes. **That budget gives way
by age**: frames arrive in ledger order, oldest generation first, and a frame
that would take the held bytes past the budget takes the room of frames of strictly lower
generations, lowest generation first and then lowest offset. So the copies
earlier rewrites carried forward cannot crowd out a newer generation's only
capture of a file. A frame is refused only when the lower generations cannot
free enough room, and then nothing is given up for it. Lookup is unchanged: the
frame at this record's offset, otherwise the newest generation's, then the
lowest offset. The segment index only narrows the walk, a torn tail ends
its own segment's walk, and an unreadable index or segment gives an empty
answer, which only means the filesystem is observed, or that its answer
stands. Both drivers are
wired: the JSONL pass, and the snapshot and document drivers through
`apply_snapshot_records`. Each appends a record's raw bytes before its
documents, the order the replay join needs. A ledger-only source writes no
frame.

*Replay reads no filesystem.* Each replay entry point
(`rebuild_runtime_with_options`, `prepare_runtime`, `activate_stopped_source`)
notes the facts its raw records normalize to in a RAM map per source, keyed
`(source_offset, path)`, and a media frame joins the fact at its coordinate
through the same `project()` capture used. **The first captured frame that
projects wins** the coordinate, and a later frame there is ignored. A frame
that captured nothing emits nothing and leaves the slot for one that did. A
frame with no fact is ignored. The map holds 65,536 facts per source and evicts
the lowest coordinate; it is rebuilt from the same records on every replay and
never persisted. A ledger with no media frame rebuilds a reference, whatever is
on disk today.

*Switch.* `IngestOptions::observe_presented_media` is true by default.
`ROSETTA_PRESENTED_MEDIA=off` in the daemon's environment (any letter case; no
other value) sets it false in the options `rosettad` builds through
`Enrollment::ingest_options` (`crates/rosettad/src/enroll.rs`). Then capture is
not called: every fact stays
a reference and no media frame is written. It exists for frozen before/after
pairs (Cold-build measurement).

*Accepted limits.*

- **Crash window, what is left of it.** A hard kill can land between the
  ledger append and the store commit. The restart reads that record again as
  append growth, and step 4 closes the window for a file that is gone, has
  another size, or no longer passes its type's check: the capture is found at
  its own coordinate, the row is the asset the batch would have committed, the
  member is written from the frame, and nothing is appended
  (`a_restart_after_a_crash_between_ledger_and_store_finds_the_capture_in_the_ledger`).
  Two cases remain, and in both the next replay of the source shows the first
  capture, because the first captured frame at a coordinate wins:
  - *The path holds other bytes of the recorded size and the declared type at
    the restart.* The file is read before the ledger is asked, so it is
    captured as found: live shows today's bytes, and the ledger holds a second
    `Captured` frame at the same record
    (`documented_limit_a_file_replaced_before_a_crashed_batch_is_reread_shows_its_new_bytes_live`).
  - *The killed batch was the first the store would have committed for that
    source.* The restart then reads the source as a first generation, which
    never looks. If the file is gone or can no longer be captured, live shows a reference and a
    second, status-only frame is ledgered at the record
    (`a_first_generation_whose_file_is_missing_does_not_walk_the_ledger` shows
    the same pass over a ledger that already holds the capture).
- **Path and claim, not content.** A carried capture is matched on path, size
  and type. Two sends of one path with equal size and different bytes can show
  the earlier bytes: after a re-read, and, through step 4, live for a later
  send whose file is gone or no longer capturable.
- **Ledger growth.** Each new generation of a source re-appends its captured
  media, as it does its raw records. Within a generation, each record that
  sends a file ledgers its own frame, and a carried copy is a whole copy:
  nothing deduplicates one file sent by several records. A re-frame also
  appends one more status-only frame, with no bytes, for each sent file of the
  source that was never captured, because only captured frames are looked up;
  rows do not change.
- **Forward compatibility.** An older binary cannot decode a media frame, so
  the rest of that segment is invisible to its replay.
- **Exposure.** Any absolute path a proven sent-file result names (in normal
  form, outside `/dev` and `/proc`), with a matching size and magic, is copied
  into the ledger and served to every `read` grant that knows its digest
  (`docs/AUTH.md` §5.4).
- **Memory and time.** A step holds each captured file about twice (frame and
  member) until it is framed and applied. The 128 MiB bound is per raw record;
  nothing bounds the captured bytes of one batch. A re-frame or replacement pass holds
  up to 256 MiB of earlier bytes as well, and so does an append pass from its
  first failed observation. The lookup decodes whole segments on the writer
  thread, and a read on a slow volume cannot be cancelled.

Schema 29 keeps source-owned `html_artifact` rows and adds `recovered_from`,
the selected copy's location, without storing candidate lists. The `HtmlArtifact` and
`HtmlArtifactContent` ingest facts project publication and observation data;
there is no additional durable normalized-op journal. Normalizer versions are
Claude Code 38 and Codex 21. Existing databases require the usual schema rebuild.
Replaying an older ledger preserves embedded HTML and discovers file-based
presentation metadata, but leaves file content `not_captured` when there is no
document frame, even if the file exists today.
A fresh source capture can observe a still-existing file; its capture timestamp
is shown separately and does not establish the original historical revision.
Missing, oversized, unsupported and changed-during-read observations are retained.

When the original file is missing, capture can recover a copy through:

- Claude's recorded successful `Write` source: only its raw-record offset and
  checksum survive the adapter checkpoint. Capture re-reads that bounded record,
  verifies its checksum, and uses the same Rust parser to extract the HTML.
- Claude's exact `file-history-snapshot` / `file-history-delta` path-to-backup
  mapping, resolved under the enrolled data root and native session.
- The original repository-relative path in linked worktrees or Git history.
- A Markdown archive entry associating one local HTML link with the recorded
  publication URL. Claude supplies the older UUID URL alias when a short URL
  was recorded. Bounded Git history of those manifests preserves associations
  lost during republication, paired with the HTML from that same commit.

Copies with conflicting contents under an archive/worktree association are left
unresolved. Recovery never selects a file merely because its filename or title
matches. Recovery is a copy observation, not proof of the exact published revision;
the UI labels it accordingly. Selected bytes and `recovered_from` are ledgered in
the owning source generation, and replay makes no filesystem or network probes.
Legacy three-field document metadata remains readable and retains its encoding.

Discovery uses the recorded workspace and linked checkouts. Extra archive folders,
including SSD folders, can be supplied in `ROSETTA_ARTIFACT_ROOTS` (an OS path list;
colon-separated on macOS/Linux) when starting the daemon/app. The shared RAM index
is bounded to 16 roots per lookup, 20,000 entries / depth 12 / 128 Markdown documents
per root, 512 KiB per manifest, and four manifest histories of four commits each.
Git subprocesses have bounded output and a 750 ms timeout; dependency and build
directories are skipped. Indexes expire after five minutes and never become a
second durable catalog. This is bounded recovery, not a whole-disk search. A
fresh native-source capture can add recovery evidence; a ledger-only rebuild
cannot recover bytes that were never captured.

Protocol 29 exposes this recovery provenance and the publication URL in session
artifact metadata. `GET /api/artifacts` has text, agent, project and artifact
identity filters. It returns the latest presentation per identity by default;
an identity filter returns presentation history. Keyset pagination is bounded
to 100 entries and cursors bind the query, projection epoch and revision. A
changed projection expires the cursor. Results include agent, project, source
session, transcript anchor and capture availability, and honor pending-source
admission. A session read grant cannot enumerate the global library.

`GET /api/sessions/{id}/artifacts/{publication_id}/content` checks the owning
session and serves only captured, size- and digest-verified bytes as an inert
attachment. Session grants may read their own publications. Generic asset URLs
do not serve HTML. The library offers a responsive preview grid, filters, presentation history,
source text, interactive preview and navigation to the exact source session
(including child sessions) and transcript entry. The session artifact menu uses
the same publication facts; titles never replace the actual HTML filename.

Preview uses `srcdoc` in an opaque-origin `sandbox="allow-scripts"` iframe,
without the host bridge or same-origin privilege. A policy inserted before
captured markup blocks connections, frames, workers, forms and local resources;
inline scripts and selected public script/font CDNs support self-contained
designs. Images/media must be embedded. This does not emulate agent-host APIs,
local companion files or remote data services. Opening a page in the user's
browser is an explicit action using the captured bytes and recorded filename.

The library automatically drains the bounded API pages (100 entries per request)
and shows the complete matching list without a Load more button. Each scan owns
its abort signal, deduplicates publication ids, and restarts up to twice when
ingestion expires its cursor. Filter changes discard the old scan; persistent
failures leave a visible error and a Refresh action rather than silently
claiming a partial result is complete.

Grid cards contain static PNG images, never running HTML frames. Visible cards
queue one content read and thumbnail render at a time; cancelled offscreen jobs
are skipped. A shared 16 MiB / 256-entry image cache avoids repeated work when
scrolling or reopening the library. The desktop host keeps a disposable,
content-addressed PNG cache under `userData/artifact-thumbnails`, bounded to
32 MiB / 256 files. It renders at 1200×750 and stores 600×375 images. No captured
HTML or canonical metadata is persisted in that cache.

The host uses [Electron offscreen rendering](https://www.electronjs.org/docs/latest/tutorial/offscreen-rendering)
in a temporary, sandboxed window with no preload or Node integration. Its
separate nonpersistent session denies permissions, network requests, downloads,
new windows and navigation. The worker is destroyed after its snapshot or a
four-second deadline, so timers and animations do not survive in the grid.
Only trusted app main frames may request thumbnails. Static thumbnails render
self-contained HTML; remote dependencies are unavailable. Hosts without this
capability display a placeholder. Selecting a card loads the interactive,
isolated detail preview, whose HTML cache is bounded to 32 MiB / 20 entries.
Missing HTML displays
a published-link card when a recorded HTTPS URL exists. The library always offers
that URL, including after a failed local content read; the session artifact menu
opens it when local content is unavailable. Links open externally with no opener
or referrer. Hosted pages are not fetched by ingestion, embedded automatically,
or represented as captured HTML. File-only presentations retain `url: null`.
Later deliveries retain the known native artifact identity and published URL;
queries can fill a missing URL from another admitted presentation of that same
identity, never by matching a title or basename.

Hermetic tests cover recognition and exclusions, native checkpoint correlation,
source replacement, missing content, UTF-16 conversion, compressed/pooled raw
capture, replay after deleting source and projected assets, old-ledger behavior,
filters/cursor expiry, HTTP/session authorization and the generated wire contract.
The Electron fixture exercises the actual library UI, static thumbnail rendering
and cache reuse, worker isolation and timeout, interactive detail, history
navigation, search, automatic page loading, expired-cursor recovery and layouts.

### Export, request words and the library revision (2026-11-05, MA-2a)

Schema 30, normalizer 39, protocol 30, one release (rosetta 0.1.4; RO-32, RO-33,
RO-34a, RO-35). The schema bump is never migrated: a schema 29 projection fails
closed, and nothing in rosetta rebuilds it on its own. `rosettad serve` refuses it
with `SchemaVersionMismatch` and exits. The explicit ledger rebuild contract
applies, as it did for schema 27: stop the daemon, run `rosettad rebuild --db PATH`
(with `--ledger DIR` for a custom archive root, and the same `--enroll` file), and
restart.
VibeField's supervisor runs that rebuild itself when serve exits on the mismatch.
rosetta's own app does not (`clients/app/electron/daemon-service.mjs` checks only the
protocol), so every rosetta-app user who upgrades to 0.1.4 meets a daemon that will not
start until the rebuild is run by hand. The release notes must say so.

- **The request's words (RO-33).** A native `Artifact` publish keeps its
  `description` on the publication (`html_artifact.description`), trimmed and
  clipped at a character boundary to 4,096 bytes; an empty or NUL-bearing one is
  dropped. A delivery link, `SendUserFile` and Codex's presentations record no
  publish request, so theirs is null: unknown, never empty.
- **What a multi-file publish lost (RO-34a).** `dropped_files` counts the non-null
  members of the request's `files` map that the library did not keep beside the
  page: every member when `file_path` names the page, every member but the page
  when the map does. Zero means the request named none; null means the source
  recorded no request. Keeping those members is RO-34b, not this slice.
- **The library revision (RO-35).** `projection_state.artifacts_revision` steps
  once per writer transaction that changed what the library shows: a new or
  changed publication, a changed capture, a source sweep that removed rows, or a
  readiness flip across Pending of a session that holds a publication (the
  admission barrier hides a Pending session's publications, and every list leaves
  them out of version counts and links). A replay that restates held facts changes
  no row (the upserts compare before they write) and steps nothing. It steps in
  every mode, cold builds included: a fresh build's RAM generation and a resumed
  progressive file are readable while the library grows. The count follows how a
  build splits its transactions, so two builds of one ledger may hold different
  values, and the cold equality dumps leave the column out, as they leave out the
  epoch. The list cursor binds this revision instead of `search_revision`, so a walk
  outlives unrelated ingest; it also records whether it was read behind the
  admission barrier, because lifting the barrier reveals rows without a step.
  `/api/status` reports `artifacts_revision` once the projection is published (a
  resumed progressive file is published, so its value moves as the import grows).
- **The event (RO-35).** The hub's metadata mirror reads the revision with every
  pass it already makes (warm, refresh, meta refresh) and, when the committed value
  differs from the last one it announced, publishes one `artifacts_changed
  {revision}` to `/ws/meta` subscribers after the pass's row diffs. A mirror's
  first read is its baseline and announces nothing. Lifting the admission barrier
  (`reveal_pending`, at a fresh or resumed publication) announces once more, at the
  unchanged revision, when a still-Pending session holds a publication, since the
  lift shows it without a step. `finish_progressive_load` changes nothing the
  library shows, so it announces nothing. `meta_snapshot` carries
  `artifacts_revision`, the value the mirror last read: a subscriber resynced after a
  full queue (whose dropped events are never resent) or connecting late learns where
  the library stands.
- **The export door (RO-32; by digest since 2026-11-06).**
  `POST /api/sessions/{id}/artifacts/{publication_id}/export` `{into, shell?}` places
  one capture, its own bytes, as `index.html` in a directory another host serves
  from an origin of its own; the daemon never serves it. It needs
  `rosettad serve --export-root DIR` (admitted at startup: absolute, existing, a
  directory; without it the door answers 503 `not_ready`). `into` must be absolute
  and strictly below the root, by the configured or the resolved spelling, with no
  `..`. The capture is opened and held to its size and BLAKE3 digest
  (`assets::VerifiedMember`) before anything is made, so one that fails writes
  nothing (500) and a missing one 404s. Then `into` is walked from the root: a
  missing component is created 0700 and its parent fsynced, a symbolic link
  anywhere is 400, a file on the way is 400, and a file where `into` belongs is 409
  `export_conflict`. The answer is `{page: {path, blake3, bytes}, members: [],
  captured_at, method: "link" | "copy", environment, shell?}`; `members` stays
  empty until RO-34b keeps a multi-file publish's files. Bearer only
  (docs/AUTH.md §5.4): `rosettad serve` refuses `--export-root` without
  `--token-file`, so the door never opens on an open daemon. A body that is not
  JSON `{into, shell?}`, an unknown shell included, answers 400 `bad_request` in
  the error envelope.
- **Link or copy.** `assets::VerifiedMember::place` judges what already stands at
  `<into>/index.html` first: the member's own inode, or a file of the same bytes,
  answers as placed (the idempotent repeat); a different file is 409
  `export_conflict`, and a link or a directory there is 400, each untouched.
  Otherwise it hard-links `<projection>.assets/<digest>.html` and re-stats the new
  name: if it is not the inode that was verified (the member renamed over between
  the open and the link), the link is taken back and the export fails. Any refused
  link (another volume, a filesystem without hard links, a link count at its
  limit) falls back to a copy from the open file into a 0600 temporary file beside
  the page, re-read and hashed against the digest, fsynced and moved in with
  `persist_noclobber`; the parent is fsynced. `method` says which happened. A
  linked page is the asset store's own file under a second name: whoever holds it
  must never open it for writing, and replaces it by rename. Rosetta itself never
  rewrites an existing member (`verify_existing` only hashes it), so the link is
  safe from this side; a write through the other name would corrupt the asset
  (the content read then 500s, and a later batch that names the digest fails with
  `AssetInvalid`). A different page for the same `into` is a 409, never a replace:
  a host picks a new directory per page.
- **The environment.** Every answer carries `environment: {hosts: {<directive>:
  [host…]}, variables: {<name>: <value>}}`, the room's own tables as data
  (`SHELL_HOSTS.directives()`: `script-src`, `style-src` and `font-src`; the 21
  light `SHELL_VARIABLES`), with or without the shell, so a serving host builds
  its own policy headers and theme for the page without holding a platform's list
  or rewriting the page.
- **The room shell, on request.** `shell: "room"` writes
  `rosetta_core::html_artifacts::runnable_document` instead of the page itself: the
  room's preview shell (`clients/room/src/components/artifacts/preview.ts`)
  rebuilt as data for an origin of its own: no `<base>`; `'self'` beside the
  script, style, font, image and media sources; `connect-src 'self'` (L20: a page
  may fetch its own members, never another host); `base-uri 'self'`; a viewport
  meta; the room's 21 light variables and base rules; `color-scheme: light`. The
  capture is verified first and decoded as the room's `TextDecoder` decodes it
  (UTF-8 with replacement, a leading byte-order mark consumed). The document is a
  file of its own (`assets::place_bytes`: 0600, never over another file, the same
  bytes idempotent), so `method` is `copy`, `page.blake3` is the document's, and
  `shell` answers `{version, source_blake3, hosts}`. A meta policy cannot carry
  `sandbox`, `frame-ancestors` or reporting, so the serving host adds those. The
  shell is pinned in `crates/core/tests/golden/served-shell.json` under
  `SHELL_VERSION` ("1"), and `clients/app/test/artifact-shell-parity.test.mjs` holds
  the room's shell to it, differing only where the origin does. A shell of another
  version at the same `into` is a 409, like any other page.
- **Limits.** The symlink check is a walk, not a descriptor-relative open: a
  same-user process that swaps a checked directory for a link between the walk and
  the link or rename can redirect the write. The asset member is lstat'ed, opened,
  and its open file held to the lstat's identity, but it is linked by path; the
  re-stat after the link closes that window for the placed name. On unix the
  member and a standing page are opened with `O_NOFOLLOW | O_NONBLOCK`, so a name
  swapped for a link fails the open and one swapped for a FIFO fails the identity
  check after it, never stalling the door (it judges the page under its one export
  lock). The export root is the operator's directory and the daemon's own user
  writes it, so this is recorded, not closed. On Windows the cross-volume error's
  mapping is unverified; any refused link copies, so it degrades to a verified
  copy. The inode checks are unix-only. Elsewhere only the bytes decide: a new
  link's name is re-read and hashed against the digest, and taken back on a
  mismatch, and a repeat of a link answers `copy`, because nothing there tells a
  link from a file of the same bytes.
- *Superseded (2026-11-06):* the 2026-11-05 draft of this door wrapped every page
  in the room's shell, kept a `.rosetta-export.json` marker beside it, and replaced
  a directory by two renames (with a sweep of leftover siblings). VibeField's Drive
  record ruled that confinement is the serving host's policy and a stored page is
  never rewritten (its DR-D1 (b) and DR-D11 (a)), so the door places the page by
  digest and the shell became the option above. The draft never shipped.


### The publish's icon word (2026-12-04, RO-41)

Schema 31, normalizer 41 (Claude Code), protocol 30 still: one additive field, as
`DaemonStatus.storage` was. A schema 30 projection fails closed with
`SchemaVersionMismatch`, and the explicit ledger rebuild contract above applies
unchanged (VibeField's supervisor runs it; rosetta's own app does not, so its
users run `rosettad rebuild` once by hand, and the release notes must say so).

- **What is kept.** A native `Artifact` publish keeps its `icon` on the
  publication (`html_artifact.icon`): the Artifact tool's "one short generic word
  for the artifact's browser-tab icon", at most 40 characters. Where the request
  names no `icon` (absent or null), its deprecated `favicon` is read by the same
  rule. The rule (`html_artifacts::icon_word`): trimmed, lower-cased, clipped to
  40 bytes; null when empty or holding anything but ASCII letters, digits, a
  hyphen or a space (a NUL included). A present `icon` the rule refuses is no
  icon; `favicon` is not read in its place. It is the maker's word, kept as said:
  rosetta maps it to nothing. Evidence: the Claude Code census of 2026-09-28
  observes `icon` as an optional string of the tool's input (and of its result);
  those of 2026-08-28 and 2026-09-03 observe `favicon` (`groundtruth.json`, the
  `Artifact` tool-input facet).
- **A republish that names none.** The tool tells its caller to omit `icon` on a
  redeploy "so the artifact keeps its icon". The library answers the artifact's:
  an entry's `publication.icon` is its own publication's word, else the latest
  publication of the same artifact (not Pending) that named one, the way
  `publication.url` already falls back. The history of one artifact
  (`artifact_id` set) answers each version's own word where it named one.
- **Who has none.** A delivery link, `SendUserFile` and Codex's presentations
  record no publish request: their `icon` is null, unknown.
- **Older readers.** The field is optional on the wire (`icon?: string | null` in
  the generated types); an older client ignores it, and a newer one reading an
  older daemon reads it as unknown.

### Decoded transcript inputs and fixed history ranges (2026-11-12)

Adapters can declare a stable logical transcript path and an ordered set of
physical representations through `transcript_location`. Capture owns plain/zstd
IO, root-relative path validation, bounded headers, pinned file handles, anonymous
seekable spools, cancellation and decoded-size limits. The adapter owns native
filename rules, current-source selection and immutable history references. Metadata
resolves those references into transient ordered byte ranges; the canonical SQLite
schema contains neither the graph nor native selection rows.

All cursor offsets and prefix checks apply to decoded bytes. A changed physical
identity can continue only after verifying the complete committed prefix; legacy
checkpoints without a content chain replay safely. Ordinary quiet polls compare
physical stamps without decoding. A compressed source is decoded and checked to
EOF once per pass, not once per batch. A changed header forces metadata admission;
a changed body stages a replacement while the previous valid projection remains
readable. Native files are read without restoration or writer locks. Limits are
32 MiB for bounded headers and reference-boundary records, 64 GiB per decoded
source, and 128 lineage segments. Invalid, missing or truncated inputs are not EOF.

The selected header precedes the ancestral ranges and each range retains its
native header. The raw ledger therefore contains a closed, deterministic selected
view, even if native files disappear before rebuilding. Original record ownership
prevents duplicated inherited usage and artifact publications. Codex's SQLite
selector rows are also captured as raw records and emit no canonical operations.
This preserves its root-tree closure contract. Existing ordinary rollout cursor
paths remain stable across compression, archive moves and later reverts.
An older database may already have separate cursors for several branches of one
thread. Those existing cursors follow the same selected view, replacing each old
contribution and keeping later reverts and offline replay consistent. This bounded
compatibility case captures the selected view once per existing cursor when it
changes; fresh imports create only one logical transcript per thread.

Metadata journal schema 3 adds bounded required-source identifiers and availability
beside the ordinary metadata operations. Rebuild uses these obligations to avoid
marking a metadata-only session Indexed when its selected transcript was never
captured. Legacy metadata arrays (schemas 0 and 2) remain readable; the disposable
election cache advances to schema 4. This is an additive ledger change, not a
canonical database migration.


A release-mode frozen comparison on 2026-11-12 used 16 synthetic sessions,
4,136,966 decoded bytes and 8,000 canonical messages in both representations.
One paired run took 485.63 ms (plain) and 493.43 ms (zstd), with identical
projection-content digest `6dd1498dc98c2d5216ddca147574c7d2eb9d95ae7d0d59ef6539ce62b5f34d47`.
Twenty quiet polls took 9.86/10.32 ms and started zero capture passes. Corpus
creation/compression was excluded. This small warm-filesystem measurement is
not an estimate for a full user archive or long shared prefixes. Reproduce with
`cargo test --release -p rosetta-pipeline --test codex_storage frozen_representation_benchmark -- --ignored --nocapture`.

### Managed capture scratch

A supervisor can launch one daemon per attachment with
`rosettad serve --db D/data/rosetta.db --scratch-root D/work/history`. Both
directories must already exist and both paths must be absolute. The supervisor
owns the private directories and their permissions. The optional scratch flag
applies to legacy and named stores and is accepted by `rebuild` too. Startup
verifies the directory and a write probe before discovery. A managed
`serve --json` reports `capture_scratch: 1` in its ready event. A host that
requested capture scratch must refuse a child without this acknowledgment. All capture workers use this binding for decoded
transcript spools and private SQLite source snapshots. The existing 64 GiB
decoded-source limit still applies. A missing or replaced scratch directory
fails the next allocation. No fallback or root creation occurs. Standalone
invocations without the flag retain the platform temporary directory.

Hold the attachment private for the child's lifetime. Stop the child and
confirm exit before moving data or changing any root. The handle checks detect
persistent replacement. They do not provide a hostile-filesystem sandbox or
a disk reservation. Pass temporary-directory environment variables for other
libraries separately. SQLite internal spills and other growth still need
independent accounting. Keep enrollment, auth and announcements in the
supervisor's profile. The database location does not retarget source discovery.

### The daemon's footprint, and the room's import sign (2026-11-23)

`/api/status` carries two additive blocks on `daemon`, unknown from older daemons.
`storage` is what the daemon keeps on this machine, in bytes allocated on disk
(what `du` counts, each inode once, links never followed): `record_bytes` (the raw
ledger, a fresh build's `.staged` generation with it — the one part kept for good),
`archive_bytes` (the projection, its journal and a cold build's private copy while
publication writes it; zero while the RAM generation holds the archive),
`search_bytes` (`<projection>.search`), `media_bytes` (`<projection>.assets`) and
`measured_at`. `memory` is the process footprint (`ri_phys_footprint`, the resident
size elsewhere) and, while the canonical reader still serves the RAM generation,
`archive_bytes`: SQLite's allocator, that generation's pages with the caches beside
them. A status read never walks a directory (`rosettad/src/footprint.rs`): it takes
the last walk and, when that is due, wakes one utility-QoS thread. A walk waits
fifty times its own duration behind the last, never less than 5 s nor more than
60 s, so a walk of up to 1.2 s costs at most 2% of one thread (a longer one waits
60 s and costs more); nobody asking means no walk.

A named store also charges its own recovery archives to `archive_bytes`.
The format-1 store never walks unrelated siblings. A missing or replaced store
parent, or an I/O error during a walk, makes the next sample unknown. Missing
optional trees on a present store still count zero. Hard links across categories
within a store count once on Unix and Windows. Unix charges allocated blocks.
Windows queries FileStandardInfo on each regular file for its allocation and
link count, deduplicating multiply linked files by volume serial number and
128-bit FileIdInfo. It excludes directory overhead and reparse points. A file
system error leaves the sample unknown. Other targets use file lengths.

The tailer also obtains FileIdInfo from the opened Windows transcript handle.
It reopens the current name to detect replacement during a read. A legacy
path-only cursor remains decodable and replays once to establish native
identity. An unavailable or invalid ID fails the read before cursor advance.
The checkpoint keeps the released opaque Windows key (a NUL, win32, the
big-endian volume serial and the 16 file ID bytes). Reading also accepts the
early vault tag 3 for the same ID. Neither format forces a replay when the
file is unchanged. Synthetic segmented input continues to use a representation
stamp.

A separate inventory must account for scratch and files shared
between stores. The legacy split's remnant and copy estimate retain logical
lengths. An incomplete measurement leaves the remnant size unknown and blocks
a measured split. The split probes caller-available bytes on the destination
with statfs on macOS, statvfs on Linux and GetDiskFreeSpaceExW on Windows.

The room's R11 host input (`importSign`) hands a host that draws the import's sign
in its own chrome the room's reading of it as plain data (`ImportSign`: tone, step,
the step's own fraction, the card's words, each step and agent, the space). With
it the projects column draws no card. While reading, the step's fraction counts
the agents whose size is known and names the ones whose size is not (a database or
document store reports none, a resumed build none at all), where it used to draw no
fraction when any one was unknown.

## Stores: a record of stores, source filters, one engine per store (0.1.12, 2026-11-28)

Until 0.1.11 a daemon served one projection: every consented runtime read whole into one
index at `--db`. 0.1.12 lets the enrollment record name **stores**, each a projection of its
own built from **sources** (an agent kind and a root) with **filters** by project and by
session. A store is a folder: it is built, served, reloaded, rebuilt and deleted alone, and a
record of one format-1 store still runs byte for byte as before. The code is in
`crates/rosettad/src/stores/` (the record, paths, the set, reload, delete, rebuild, the
split), `crates/pipeline/src/selection.rs` (the model) and `crates/pipeline/src/meta/`
(what a pass opens), and `crates/server/src/{stores.rs,hub.rs,health/across.rs}` (the
serving side). Every route below is in the API pages (`docs/site`).

### The record, format 2, and its rules

`--enroll FILE` may name a record in a second format, read by `serve` alone:

```
Record  = { "format": 2, "stores": Store[], "delete"?: StoreName[] }
Store   = { "name": StoreName, "sources": Source[] }
Source  = { "kind": string, "root"?: string, "label"?: string, "include"?: Filter | null, "exclude"?: Filter }
Filter  = { "projects"?: string[], "sessions"?: string[] }          // both default []
StoreName matches ^[a-z0-9][a-z0-9-]{0,62}$
```

Unknown fields are ignored at every level. The rules are numbered, and code and tests cite
them by these numbers (`selection.rs` cites rules 1, 3, 4 and 7):

1. **Order is precedence.** A session belongs to the FIRST store in `stores` order with a
   source over its runtime that selects it. Each store reads its own selection less what
   earlier stores select over the same (kind, root).
2. **`kind`** is a registered adapter kind. **`root`** absent is the kind's own root, whose
   runtime id is minted from the layout's `~` form, so its ids equal a format-1 discovered
   runtime's. A spelled root is absolute, with no `~`.
3. **Selection**, judged on the session's ROOT session (a child goes where its root goes):
   `(include absent or null OR id ∈ include.sessions OR cwd under include.projects) AND
   id ∉ exclude.sessions AND NOT (cwd under exclude.projects)`. `id` is the agent's own
   session id; "under" is `CwdExclusions`' rule, lexical and on component boundaries, as
   `exclude_cwds` matches. A root session with no recorded working folder matches no
   project clause, in `include` or in `exclude`. While a file that may
   say whose a session is cannot be read, that session waits for it ("Unreadable files").
4. **`include` absent or `null` reads the whole root; `include` present reads exactly its
   lists.** `{}` and `{"projects": [], "sessions": []}` select nothing and open nothing.
5. **Find by name, then verify.** A source with an `include` opens only what its filters pick
   by name or by a bound query, checks each picked file against its name, and refuses a
   mismatch (counted, and said on stderr). What a refusal withholds is below.
6. A store may have no source: it serves empty. Store names mean nothing to rosetta. Names
   beginning `_` are the daemon's own (`_home`, `_legacy`) and are refused in the record.
7. **`include.projects` is never refused.** It is applied to what a pass opens when the
   adapter can name a folder's sessions (by names: Grok, Kimi Code; by a column query:
   Codex, Hermes, OpenCode, Antigravity), or when some source of the record over the same
   (kind, root) has no `include` (that root is read whole anyway, so the match on the
   recorded folder is sound for every agent). Otherwise the clause is skipped, with one
   stderr line per runtime, and `include.sessions` still applies. A skipped clause limits
   what a source OPENS, never what its store KEEPS: whether a session a store already holds
   still belongs to it is judged by rule 3 in full, on the working folder the store
   recorded. Such a session stays listed and served, and is read no further until a
   selection opens it again.
8. **Roots** are compared as spelled, lexically, on component boundaries (`.`, `..` and a
   repeated `/` resolved as `normalize_root` resolves them; no link is read), while a root's
   id and what is walked keep its spelling. A root equal to or nested with the kind's own
   root is refused ("leave `root` out"). One spelling twice in one store is refused; one
   spelling in two stores is one runtime, read by the later store less what the earlier
   selects. Any other two roots that are one path or nest are refused, whatever their kinds,
   so one root is walked by one source. A root that does not exist, or is not a directory,
   is not refused: its source reads `missing` and the daemon prints one line beginning
   `warning: ` (never `--enroll`, which is the head of a refusal). A root that holds a NUL
   is refused as a relative root is.
9. **Bounds.** At most 100,000 ids in a `sessions` list and 4,096 entries in a `projects`
   list. A session id is 1 to 256 bytes with no `/` and no NUL. A project is an absolute
   path, normalised as `exclude_cwds` is.
10. **`delete`** names stores whose folders the daemon removes at every start and every
    reload. It is idempotent, and may not name a store the record keeps.
11. Format 1's keys (`enabled_kinds`, `runtimes`, `exclude_cwds`) are refused in format 2.
12. **Format 1 keeps working byte for byte.** It reads as one store, `_home`, at today's
    paths: each enabled kind (no root) and each `runtimes[]` entry is a source, every source
    leaving out `exclude_cwds`. Format 2 never waits for consent: every source is consented
    by being in the record, `awaiting_consent` does not occur, `/api/discoveries` answers the
    counts of every kind's own root, and `POST /api/runtimes/enable` answers 400.
13. Format 2 is for `serve` only: every other command refuses it ("unsupported enrollment
    format 2 for this command"), and a daemon refuses a format it does not read ("this
    daemon reads formats 1 and 2").

Every refusal is one line, `--enroll <path>: <where>: <reason>`, as format 1's are, so a host
parses one shape. `<where>` names the store (`store "<name>"`), the source (`store "<name>"
source #<n> (kind "<kind>", root "<root>")`, `<n>` 1-based, the root `{:?}`-quoted, the
kind's `~` form when `root` is absent, `""` for an unknown kind with no root) or the delete
entry (`delete #<n> ("<name>")`); it is absent for a refusal of the whole record (another
format, format 1's keys). `crates/rosettad/tests/fixtures/enrollment/format2.refusals.json`
holds one record per refusal case and five accepted rows (a missing root, unknown fields at
every level, `include: null`, `include: {}`, a store with no source); a host holds its own
copy of that file case for case.

`Record::parse` given a format-1 text says so in format 1's own words. A drive or UNC root
(`C:\x`, `\\server\x`) is refused on a POSIX host. The daemon's hosts are unix: the member
route's file stamp has a device and an inode, and nothing in this release is built for another OS.

### Selection and take-in: two questions, kept apart

`crates/pipeline/src/selection.rs` is the model, pure (it reads no file and asks no
adapter). *Selection* (`EffectiveSelection::selects`) decides whether a session belongs to a
store, on the folder the store recorded, the same way for every agent; keeping, ownership
and a move between stores are judged by it. *Take-in* (`EffectiveSelection::take_in`) is what
a pass may OPEN: nothing is listed for a source whose root is read whole (every session's
metadata is read, then selection keeps what is the source's); otherwise only the named
sessions, and the sessions of named folders where the agent can name them without opening
others (`TakeIn.excluded_projects` keeps a left-out folder unopened, so a pick by project
never opens a folder the source leaves out). A pass looks its runtime up in
`IngestOptions.selections` and gets one of four answers: *plain* (no selection: the path
every format-1 enrollment takes, unchanged), *whole*, *selected*, or *nothing* (a runtime the
record does not name reads nothing). The adapters' answers (`named_path`, `project_take_in`,
`folder_of_path`, `bound_plan`, `database_owner`) are consulted only by the meta phase that
applies it. Format 1 keeps `selections: None` and its `exclude_cwds`.

### The metadata phase under a selection: find by name, verify, judge on the root

The metadata phase reads only what a runtime's source selects (`crates/pipeline/src/meta.rs`,
`meta/pick.rs`, `meta/verify.rs`, `meta/bound_db.rs`). With no selection it reads every
claimed file, as before. A source that reads its root whole, or whose root another source
reads whole, skims every file as before and then keeps only the sessions its filters select.
A source with an `include` is never read whole:

- **Pick.** Its files are picked by their names (`AgentAdapter::named_path`), and, for an
  agent whose folders carry a working folder's name, by its small folder index files, read
  whole up to 4 MiB each and at most 32 MiB in all in one pass; past either bound the project
  clause is skipped and said, never widened. Only picked files are opened; an agent that
  names no path reads nothing. A path is picked by session only when the root of its tree,
  as the names teach it, is taken in: naming a child whose root is not taken in opens
  nothing of that tree, and the child is counted in `sessions_not_found`. A name picks a
  file; it is never evidence of ancestry.
- **Verify.** Every picked file is held to its name. A file whose content names another
  session, or (picked by project alone) reports a working folder outside the taken-in
  projects, is refused and counted once in `files_mismatched`.
- **What a refusal withholds.** A transcript whose name gives its session
  (`NamedPath.session` is `Some`) and whose content names another is refused *alone*, before
  anything of it is merged: no row, no op, no project hint and no source; it lends its
  location to no other source, is no candidate of a held cursor and no base of another
  transcript. The session its content named is judged by its own sources, and is withheld
  only when the pass verified none. Every other mismatch withholds the session the content
  named *with every source of it*, in that pass: (a) a name that gives only the tree
  (`session: None`, or a document's member) whose content is of another tree, because a
  pass merges a session's sources into one row keyed by session and a stray's part cannot
  be taken back out after the read; and (b) a file picked by project alone whose content
  reports a working folder outside the taken-in projects. (c) A withheld session the store
  already holds loses nothing the store holds: it is reported in `excluded_sessions`, an
  interrupted capture of it is retired, and it is read again at the first pass in which the
  mismatch is gone. So a stray file under another session's folder can keep a chosen session
  out until it is removed: an adapter gives `session: Some(<id>)` wherever the path itself
  carries the session's own id, so that the first case applies and (a) is as small as the
  agent's layout allows.
- **Judge on the root.** Every session is judged on its root session, by the root's own id
  and recorded working folder, so a child goes where its root goes. Select reads this pass's
  rows, then the store's, never the links the names taught the pick: where an intermediate
  parent's transcript is gone and neither this pass nor the store links it to its root, a
  child of a taken-in root is judged on that parent and withheld (reported in
  `excluded_sessions`). This *pruned-parent* case reads less; it is the closed side. Per agent
  it is below.
- **What is not kept** leaves the pass before anything is journaled: no row, no row standing
  in for an ancestor, no source to capture, nothing in the raw ledger. It is reported, never
  counted as discovered, and an interrupted capture of it is retired. A session the store
  already holds that a pass did not pick is not touched.
- **Bases.** A picked transcript that continues a base transcript nobody picked finds that
  base by the source id in its name and reads only its first record. A path the pass refused
  is no base. An open or read error of a base the pass did not pick, other than a stop, ends
  the walk with the view incomplete; a file the pass picked still fails the pass.
- **Recheck.** A live recheck re-reads only the sources it re-read before, holds them to the
  same names, and keeps what the source selects; a mismatch at a recheck asks for a full
  admission, which counts it.
- **The door for later stages.** `MetaReport::considered(path)` answers whether this pass
  opened or deliberately passed over a path; a member of a shared database, keyed
  `<db>#<native id>`, answers true only when the pass's database selection holds that id. A
  cold-stage resume and the disk cold engine's hints ask it (below).

`sessions_not_found` counts the native ids of `take_in.sessions`, less those a database
confirmed, plus a database's own `not_found`, that no picked path's name gives and whose
folder the source does not leave out; an id whose folder the source leaves out is in
`excluded_sessions` instead.

### Each agent under a take-in

- **Claude Code** names every file of a session after the session that holds it: a
  transcript after its own id, a subagent's transcript and sidecar after its root session's
  folder and its own agent id, a workflow run's snapshot and journal after the session that
  ran it. So a take-in of chosen sessions picks their files by name, opens no other
  session's, and holds each picked transcript to the id its name gives. A take-in by project
  applies to Claude Code only where some source reads the whole folder, on the working folder
  each transcript records: the project folder's name is a slug that cannot be read back. The
  pruned-parent case reads as KEPT: every source of a child names its root (the sidecar in the
  root's folder, the root's own transcript, the `sessionId` of every record), so the child is
  judged on the root its own content names. Where they disagree the child's transcript is right,
  the earliest when it has several: a fork's folder holds copies of its origin's sidecars. A
  sidecar's folder decides only for a child without a transcript, and never against what a
  transcript said in an earlier pass (`MetaOutput::follow_transcript`). A later pass over the
  files corrects a root the store holds, and the reported totals of both trees with it.
  Both sides of a fork can go on with one subagent. The fork's part of it is then a session of
  its own under the same native id, its canonical id made from its root and the agent's
  (`SkimResult::own_part`, `meta::session_of`); the origin's part keeps the plain id, which every
  copied tool call opens. The first record of the fork's file says so: it names another session
  than the folder's (`sessionId`, or a `fork-context-ref`'s `parentSessionId`), or, from 2.1.69,
  it is a prompt that follows a record the file doesn't hold. The sidecar beside that file goes
  with it. An older ledger has both parts under the origin's session: its rebuild reads the same
  first record and tells them apart, whether the files still stand or not. A source that belongs
  to another session than the one it was read for, as that sidecar's copy does until the fork goes
  on, is moved by the next pass that reads it (`stream::moved_source`): in one transaction its
  rows leave the old session and its cursor starts again for the new one, so the ledger gets the
  file once more under the right session and later rebuilds take that. Files of 2.1.2 to 2.1.5
  (62 on the measured Mac) don't say it and stay in the origin's part.
- **Codex.** A thread's rollouts are found by their names in every form (active or archived,
  plain or `.zst`): `named_path` answers the same name for a rollout's logical path and each
  physical form. Its row, its children and its folder are read from the state database in
  place, bound to the chosen ids (no copy). Children are the spawn edges Codex recorded and the
  parent a subagent's `source` names; a child is judged on its root by the rows (the state
  database's parent, or the parent a rollout's opening record names). A take-in by project
  applies through the threads' folder column. Limits: a thread a spawn edge records under a
  chosen thread, while its own row and rollout name no parent, is read for its name check and
  then left out (a whole read keeps it as a root). A guardian review is linked to its parent
  only by its rollout's opening record, so one no spawn edge records is not reached from its
  parent's id, and a take-in of the parent does not bring the review's usage. The children
  statement's `source` half reads every thread's id and source (no index serves a JSON path).
- **Grok Build** names each session's folder after the session and keeps a subagent's record
  in its parent's folder: `updates.jsonl` and `summary.json` name their session, and
  `subagents/<child>/meta.json` names the child and teaches that it hangs under the parent,
  so the child's own folder comes with its root. A stray copy of `updates.jsonl` named for
  another session is refused alone; a stray `summary.json` or `meta.json` withholds the
  session its content names for the pass (case (a) above). A subagent's files are judged on
  the root the names link it to, never by the subagent's own folder: under a take-in by
  project with a left-out folder, a taken-in root's subagent in a left-out folder is read with
  it, and a left-out root's subagent in a taken-in folder is never opened. A take-in by
  project reads the working folder from the folder's name, percent-decoded, or from its `.cwd`
  marker where Grok wrote one (a folder whose encoded name would pass 255 bytes); a name that
  is no absolute path is no folder. The pruned-parent case reads as kept while the parent's
  record stands in the root's folder, and as not picked once that record is gone.
- **Kimi Code** keeps a session's conversation, each subagent's and the session's state in
  one folder named after the session: `agents/main/wire.jsonl` and `state.json` name the
  session, `agents/<agent>/wire.jsonl` names its subagent `<session>/agents/<agent>`. The
  workspace folder above it is a slug and a hash of the working folder, which cannot be read
  back, so a take-in by project reads Kimi Code's own two indexes whole, for the folders
  alone: `workspaces.json` (a workspace's `root`) and, where a workspace is not there,
  `session_index.jsonl` (the session's `workDir`). rosetta keeps nothing of them. With neither
  index the project clause is skipped and said. The pruned-parent case reads as kept: the state
  in the root's folder and every wire's path link a subagent to its root.
- **Databases (Hermes, OpenCode, Antigravity, Copilot).** Under a take-in an agent's database
  is never copied: a shared one is read in place by the adapter's bound statements
  (`AgentAdapter::bound_plan`), whose `?1` is a JSON array of native ids: the session rows of
  the whole plan for exactly those ids, the direct children of a set of ids, and every
  session's id and working folder for a take-in by project, nothing more. Each statement's rows
  equal the whole plan's for the same ids, so a session's revision is the same whichever way it
  was read. `sessions` and `confirmed` hold a session only when its root, by the database's
  rows, is taken in; a child conversation named alone opens nothing. A project clause no
  database can apply in a pass is said (`project_unsupported`). A busy member read in place
  ends its group as the copy path does. Hermes walks each chosen session's parents up to its
  root; OpenCode answers in the shape its tables pick (1.x, 2.x, or 2.x beside the 1.x tables
  it was upgraded from), reading an imported session from its 2.x row; Antigravity binds its
  shared summary index, names a conversation's own database by its path (`database_owner`),
  reads that database whole and keeps it only when it lists its owner alone, and keeps a file
  of the conversation's folder (`brain/<id>/…`) only once a database confirmed the id (its
  `NamedPath.owner` is the conversation's own id, root or child); Copilot's session store is
  read bound through its session index. Three counters of the pass's instrument say what it
  did: `database copies`, `database reads in place`, `database full-scan steps`.
- **Pi** names no folder. A Pi fork and a detached Copilot child are not reached from a
  parent's name: a take-in of a session does not take its forks; a whole read does.

### The live runner under a selection

A live runner reads under its runtime's selection as an inventory does. Every gate a folder
policy opens (the bootstrap inventory of a runner handed a roster, the hint mapping that
compares changed paths with the roster, the recheck of a source whose new lines may move its
session out) also opens under any selection that is not plain. A watcher hint or a poll
sighting of a path the roster does not hold is kept by the selection first: with none, or
under one read whole, as before; under one that opens only chosen sessions, or for a runtime
with no selection, only when the names the last inventory picked by admit the path, so before
the first inventory nothing is kept. A refused hint is counted ignored and opens nothing; a
refused sighting is not even stat-read. A warm start's first tail keeps only what a pass would
read: a session with no parent that the selection selects on the folder the store recorded
and, under a selection that opens chosen sessions, whose own name opens it alone and that is
taken in by its id or by a folder the agent names (a name that waits for a database to confirm
it keeps nothing early; where the inventory then skips the project clause, a session kept here
by its folder is read on for the seconds before the inventory hands over, and the inventory's
roster drops it). A runner takes a new selection while it runs (`LiveRunner::reselect`): one
admission under it, and a list of the root sessions it admitted, those it no longer selects
(kept as they are, read no further) and the named ids it found nowhere. The disk-progressive
engine's mid-backfill hints keep to a store's selection the same way: a hint on a path the last
inventory did not consider starts no inventory. A metadata batch is journaled only when the
ledger's last one does not already hold it: the runtime ledger's `.meta-head` names the last
batch (its semantic key, which leaves out the discovery time and each session's stream state, the
projection's own progress that the ledger's records and seals carry) and the key of each of its
ops and of its source requirements; a batch whose every op the last one holds, with the same
requirements, changes nothing replayed and is not written. A private cold build journals every
batch and installs the head of its last at its final flush. So a warm start with nothing new,
the first one after a build included, writes nothing to a store's ledger, and neither does a
reselect that narrows a selection or widens it back to what the store holds. A runtime row written by a pass whose source takes in only chosen sessions or
projects stays `enabled = false`.

At a resumed cold build, a source left unsealed that this start's pass did not consider (a
store that takes in chosen sessions did not pick it, or picked it and refused it as a mismatch)
is retired, not closed as vanished: its file is still there, its staged prefix stays unsealed,
its generation is reserved, its session keeps what the replay gave it and is not held streaming
for it. A store's rebuild leaves such a raw-only source out too, and reserves its generation again
(until 2026-12-22 only under a selection; under none it refused the rebuild).

### Where a store lives, and one engine per store

Store `N` is one folder, `<db>.stores/N/`: its projection `store.db` and its ledger
`store.ledger`. Every other path of a store (search sidecar, media members, lock, cold control,
staged ledger, recovery) is today's function of that projection, so deleting the folder deletes
the store whole (`crates/rosettad/src/stores/paths.rs`). A folder being removed is first renamed
`.deleting-N-<ms>`. A format-1 record is one store, `_home`, at today's paths: nothing moves.

`rosettad serve` is two halves (`serve::serve` and `stores::engine::run`). The daemon's half reads
the flags and the record, admits the access policy and the export root, makes the one
subscription hub, and owns the transport: the async runtime, the listener, the ctrl-c handler,
the router, the announcement file and the ready line. A store's half, one engine, owns everything
of one projection set: its exclusive projection lock, the resumed or archived cold generation and
its `recovery:` lines, the choice between a fresh RAM build, a warm live start and the disk
`ColdEngine`, the store and its read router, cold control, the footprint meter, health, the roll
call and consent, the boost ledger, the search sidecar and its worker, discovery, the live loop
and every closing line. The engine hands the transport its parts once they exist; the transport
binds, arms the stop signal and says ready before any engine reads an agent file. A format-1
daemon runs one engine, for `_home` at its `--db` paths, and the store's name appears on no
surface.

With a record of stores, the daemon runs one engine per named store, each on its own writer
thread with its own lock, instrument and health. Nothing is written at `--db` itself, and
`--ledger` is refused (it names `_home`'s ledger alone). The daemon holds `<db>.lock` for its
whole life, so two daemons never serve one data root. Every store hands its parts to ONE
transport, which binds once, when every store has, and prints one ready line; a store that fails
before that fails the daemon. At most one fresh build runs at a time across the daemon: a store
waiting its turn serves what it holds and lists `building`, a store that starts warm never waits,
and each build's `milestone:` lines end ` store=<name>`. One ctrl-c stops every engine; the
daemon joins every writer before its lock goes. A daemon of one store answers the store routes
itself: one store, `_home`, whose sources are what its engine reads (the kind's own roots it was
given consent for, and the file's enrolled roots with their labels); its reload answers 400 and
it deletes nothing.

### The hub and the server across stores

The hub's metadata mirror is one partition per store, in record order, each a `MetaMirror` of its
own with its own admission barrier and library revision, merged into the one view that
`/api/sessions`, `/api/projects`, `/api/runtimes`, the meta snapshot and `/ws/meta` read. The
names it is given are every store the daemon SERVES, in record order: the record's stores, then
each folder the record no longer names (served read-only), and `_legacy` while a split runs. A
session is answered from its **owner**: the first store in that order that holds it listed and
published (its row resident with a stream state other than pending), or, when every holder still
has it pending, the first that holds it at all. A store whose sources would select a session it
does not hold yet never owns it, so every per-session read reaches a store that has the rows; the
selection decides what a reload copies, never which store is read. A project is the first
holder's row with every holder's root paths; a runtime is the first holder's row, enabled when
any holder's is. Each store's mirror computes its own diffs; the hub recomputes the merged row
each diff names and publishes it only when the merged row changed. A store's session traffic for
a session another store owns is neither ringed nor delivered, so two stores that hold one session
never send two streams; when a session's owner moves, its ring is renewed and every reader of it
gets one resync and re-snapshots from the store that now has the rows. Removing a store drops its
partition, recomputes every row it held, raises one resync on every meta subscriber and on every
reader of a session it owned, and publishes no mutation. An engine invalidates only the session
ids the hub gives its own store. A store that starts while the daemon serves is rewarmed
(`Hub::rewarm_store`). A writer changes the hub first and the set last (a reorder calls
`hub.set_stores` before `stores.set_order`); an add is the one exception (`stores.insert` first,
so a handle exists before its partition can own a session). The store set keeps a generation
(`StoreSet::generation()`).

The artifact library's revision is one store's own; over several stores it is the sum of (each
store's revision + 1), so any store's change and any store's removal moves it, and a pass
announces it once when it moved, or when a store lifts its admission barrier. When a store joins
or leaves the served set the value moves with no announcement until the store's rewarm announces
the new sum. A daemon that names no store has one partition, `_home`, and the hub is byte for
byte what it was.

Every per-session route and socket is answered by the store that owns the session. A member is
served from whichever store's media folder holds it, and its renditions are made and kept in that
store's folder; one daemon renders at most four images at once across all stores. The library
(`/api/artifacts`) over several stores is one merged walk, newest first, each row from its
session's owner; its cursor binds the store set's generation, the summed library revision and the
served stores' names, so any store's change, or a store added, removed or reordered, answers 410.
Heatmap, usage, a day's usage and pricing's coverage are summed over the stores by their key; a
contribution row is its owner's; while any store is unpublished they answer `not_ready`. A
session two stores both hold between a move's copy and its purge is counted in both stores'
figures until the purge. Activity reads each session's turns from its owner; a cold run's routes
are answered by the store whose run it is.

Search across stores asks every store's backend with the caller's own limit and merges the hits
best first (bm25 rank ascending, then timeline id), dropping any hit the owner rule refuses, then
cuts to the limit. A store that is building is still searched for what it can serve. While some
store serves hits (it is `ready` or `catching-up`) and another does not (it builds, is stale or
failed), search says `catching-up`, so a reader keeps full text on. When no store serves hits,
search says the least ready state of the stores that have not failed: `building` while every
store builds, or builds beside a failed one, and `failed` only when every store failed
(`crates/search/src/composite.rs`, `fold`). A failed store's own state is said by
`GET /api/stores`. bm25 statistics are per index, so the order across stores is approximate.

`/api/status` over several stores folds each store's health in record order
(`crates/server/src/health/across.rs`): `daemon.stores` lists each named store (name, state,
phase, `canonical_ready`, `metadata_ready_at`); runtime and backfill rows carry `store` and are
keyed by (store, runtime id); the top-level phase is live only when every named store is, else the
first store's that is not; `metadata_ready_at` is the latest, `null` until every named store has
one; the top-level `canonical_ready` is true only when every named store's is, and a store's is
false while a reload that added or widened one of its sources waits for that source's first
inventory (as `GET /api/stores` says); storage is summed when every store has measured; memory is
the process's own. A retired or deleting store is listed and holds nothing back. A daemon of one
store answers as before, with no `daemon.stores` and no `store` on any row, so a reader takes their
absence for one store; a daemon of stores that serves one store still follows its row's
`canonical_ready` after a widening reload (`crates/server/src/http.rs`), and format 1's `_home`
never owes one.
`HubStatus.meta_events` counts diffs made, a store's warm among them, not diffs delivered.

The four store routes need the bearer (no grant opens them): `GET /api/stores` lists the store
folders on disk, named by the record or not, each with its state, sources, owned sessions, size and
readiness, plus `legacy` and `split` (below); `GET /api/stores/{name}/sessions` pages one store's
top-level sessions (native id, working folder, first and last activity; 1 to 5,000 a page, by
`next`). A store's `canonical_ready` there is false from a reload that adds a source to it, or
widens one, until the engine started under the new record has finished its inventory; its
`state` stays `live`, and a reload that only narrows, moves or changes nothing leaves the flag.

### Reload, delete, rebuild

**Reload** (`POST /api/enrollment/reload?wait_ms=N`, 0 to 10,000, default 2,000;
`crates/rosettad/src/stores/reload.rs`). The record file stays the one truth: the reload reads it
again at the path the daemon started from and applies it while the daemon serves. A record that
does not stand changes nothing (400, with the record's refusal line); a record of another format
needs a restart (409). New stores start. A store whose sources or selection changed reads under
the new record: when only its filters changed and it reads live past its inventory, its running
engine takes the new selection (`reselect`); any other changed store starts again warm, admitting
what is newly selected and reading again nothing it holds, while its old handle answers every
read. The answer waits up to N ms for each newly named session to be listed by its store. A
session that MOVED (its store no longer takes it, and another store of the record takes it and
holds it listed and published) is purged from the store that lost it, and every read of it
answers throughout. Nothing is purged without a move: a session no store takes stays where it is,
and one whose file is gone cannot be copied, so it never moves. A store the record leaves out is
deleted when `delete` names it, else retired and served read-only. Limits: a move whose copy is
not listed within the wait is purged at a later reload or rebuild; a newly named id that matches
no file reads `absent` only when its store's running engine took the new selection and answered
within the wait (and no store holds the id), and `pending` when the store started again, since no
engine has answered for it then.

**Delete** (`POST /api/stores/{name}/delete`; `crates/rosettad/src/stores/delete.rs`) deletes one
store with the daemon up, once the record no longer names it in `stores` (409 while it does; 400
for `_home`; `_legacy` 409 while a split runs). The store stops, leaves every list and route
(meta readers resync; a reader of one of its sessions resyncs and reads another owner or
`not_found`), and its folder is renamed aside and removed; the answer says whether the removal
finished within five seconds, and the next start finishes any that did not. A name in the
record's `delete` is deleted at every start before the first answer. A daemon whose last store was
deleted keeps serving, as a daemon of no store, until it is stopped. The agents' own files are
never touched.

**Purge and rebuild.** `Store::purge_sessions` removes session trees from one projection as a
projection that never held them reads: every session-keyed row, the tree's sources and what they
projected into any session, its usage buckets, and each project left with no session; the raw
ledger keeps the bytes. A store whose projection is on another schema is rebuilt from its own
ledger by its engine before it opens, in the daemon's one build turn, while the other stores serve
(it lists `rebuilding`, then joins); `rosettad rebuild --db P --enroll F --store N` does the same
with the daemon down (`crates/rosettad/src/stores/rebuild.rs`). It is built in a private file
beside the store, `.rosetta-rebuild-*`. A rebuild that was killed leaves that file, as large as the
store, and the next one clears it before it makes its own. After the replay, a session the
store no longer takes, which another store takes and holds, is purged again, so a moved session
never returns. The rebuild gives each cursor its file's native tail wherever the file still holds
exactly what the ledger replayed (where the store's source walks the files, the kind's own root
over the home included; a transcript its adapter locates, such as an archived Codex rollout, is
read through the input the adapter names), so the warm start after it reads no source again; a
file that changed, or that it could not open, is read again, and one that is gone keeps its
session from the ledger.
`rosettad rebuild` in format 1 does not yet reattach tails.

Every projection member kind is collected now, not images alone. After a reload's purge of a
session that moved, after a store's rebuild (once at its publication and once at its purge of what
it gave up), and after `rosettad rebuild` or a fresh or resumed RAM publication, rosetta removes
every member file (picture, video, PDF, canonical document, text, HTML page) that no row, captured
page or named canonical document names, and the rendition caches image GC removes; a named
document it cannot verify defers the whole sweep. Warm starts still never sweep. The ledger keeps
every member's bytes, so a replay writes one back where a row names it.

### The split: an index of one store becomes the record's stores (one way)

The first start of a record of stores over a data root that holds a single-store index (a
projection at `--db` and no `<db>.stores/split.json`) splits that index into the record's stores
(`crates/rosettad/src/stores/split.rs`). The old projection keeps answering, read-only, as the
store `_legacy`, last in precedence, while each store is built **from the old index's own
ledger** rather than from the agents' files, because a session whose file the agent has removed
exists only there. Before anything is decided, an interrupted recovery of an incomplete first
projection (`<db>.restart.json`) is finished, and the split is decided on what it leaves. One pass
per runtime ledger reads the session facts from the metadata batches, gives every top-level
session to the first store whose sources and filters take it (a child follows its root), and
copies each raw record, document and generation seal into that store's ledger, with each metadata
batch filtered to what the store holds. Before it copies, the split measures the stores' volume
(on macOS; on another host the figure is not read and the copy is not measured): a volume with less
room than the old set's size copies nothing that start, each store it would build fails alone with
one line naming the bytes needed and free, and `_legacy` stays served. Each store's projection is
then rebuilt from its own ledger, with its cursors given their files' tails (above), so the warm
start that follows reads no source again. Stores join as they finish, and each takes precedence
over `_legacy` for what it holds.

When the last store has joined, after the daemon is ready, `_legacy` stops being served and the old
set (the projection with its `-wal`, `-shm` and `-journal`, the ledger and its `.staged`, the search
sidecar, the media members, the cold control; never the lock, the stores folder or the parent) is
moved under `<db>.stores/.legacy/`, and `<db>.stores/split.json` records the end and the number of
top-level sessions no store took (`unassigned_sessions`, counted from the disk: every top-level
session of the old projection or the old ledger that no store's projection holds; when part of the
old index could not be read and the count found nothing, it says one, so the remnant is never taken
for empty). Those sessions are kept only in the remnant: nothing serves them and nothing writes to
it, and `POST /api/stores/_legacy/delete` removes it (409 while the split runs). `GET /api/stores`
says `legacy` (`serving`, then `kept` with its size) and `split` (`running` with
`stores_done`/`stores_total`/`unassigned_sessions`, then `done`; `null` at a later start), and a
store still waiting reads `splitting`. A reload during the split answers the split's progress; a
store still splitting takes the new record when its engine starts, and the sessions it names read
`pending`.

The split runs at every start until `split.json` exists, as long as anything of the old index is
left (its projection, its ledger or a staged generation at today's paths, or a `.legacy` an end
began); an end stopped part way is finished by the next start, and an end that fails is said and
`_legacy` is served again. A store folder the split began and did not finish (`split-started`
without `split-done`) is removed and built again; the old set, only ever read, is unchanged. A
runtime ledger the split cannot name or read is passed over with a line (its sessions stay in the
remnant and are counted); a store the split cannot write fails alone and is built again at the
next start, while the others go live.

**The split is one way.** Once it has run, no older daemon reads the data root (its index has
moved), and no reverse path exists. A data root an older daemon must read again is restored from
a copy taken before the first start of the record of stores.

### Closed History checkpoint and relocation

The caller must stop History writers and keep both roots private throughout
the handoff. These commands are local maintenance operations. They never launch
a daemon, access an enrolled agent root or apply deletion requests.

1. Run `rosettad verify-family --db /old/data/rosetta.db --enroll /local/enrollment.json --json`.
   The projection and enrollment paths must be absolute with real parent
   directories. Omit `--enroll` only when no record is being handed off.
   Keep the same choice and the same record bytes for every check.
2. Require exit zero and one complete version-1 JSON report. Copy the
   report's `entries` from beside `--db` to a fresh, private destination.
   Names are top-level, relative and owned by History. Leave unrelated profile
   data and daemon credentials in place. The report excludes the home lock.
   SQLite `store.db.lock` files under named stores have no durable state and
   may be omitted. The journal a killed daemon leaves of a lock is an entry
   like any other, and the next daemon clears it. Do not drop archives,
   retired stores or media.
3. Verify the source again and require the same `digest` before cutover.
   A cold-control receipt binds absolute paths. Once the private destination
   has its final pathname, run `rosettad rebind-family --db /new/data/rosetta.db
   --enroll /local/enrollment.json --expect-digest SOURCE_DIGEST --json`.
   The expected digest must come from the trusted, verified source report or
   an authenticated backup. This command writes only the staged controls,
   after matching the exact family digest. If interrupted, preserve the
   source and create a new private copy to retry.
4. Require the original `contentDigest`, then repeat `verify-family` on the
   destination and require its digest to match the post-rebind report. Only
   then may the caller switch the local binding. Keep the source retained.
   Enrollment validation covers structure, selections and store membership.
   Reconnecting sources, establishing identity and reconciling newer
   tombstones remain explicit host decisions.

The digest commits to the enrollment bytes when supplied and a sorted
sequence of length-delimited relative entry names, types and BLAKE3 file
hashes. `contentDigest` normalizes the binding of each live cold-control
record. Every other file, including archives and the search index, retains
its exact bytes. The verifier checks present writer lock databases without
creating any. It verifies canonical readiness, SQLite integrity and foreign
keys, member hashes, ledger frames and evidence for committed cursor
generations. An optional enrollment names active stores. Other retained
stores are checked too. A ledger without its projection, pending recovery,
split or deletion, a nonempty SQLite WAL or rollback journal, a missing
segment, rows of a runtime the ledger holds nothing of, unsupported entries
and an observed change during verification all block handoff. Recover on the
original compatible owner before retrying. A segment that a kill cut short
does not block it: the cursor evidence shows whether anything committed was
lost.

A projection on another schema is no evidence, because it is rebuilt from its
ledger after the move: a named store by the daemon's next start, the one index
of a format-1 record by `rosettad rebuild`. So its files and its ledger are
verified alone: every segment is there, and the ledger holds something of each
runtime the projection has rows of. Its pending journal blocks nothing, and
its report has no row counts. The archived index of a split is never rebuilt,
and is checked the same way.

A first index that has not ended has no projection yet. Its staged ledger is
verified in the same way, and its control is rebound, so the daemon goes on
with it at the new place. An index that is in place has ended, also where a
kill came before its control said so. Before a daemon has any agent to read
there is only that control: such a History passes with no store. The control
stays beside the stores a later record names, because a split takes nothing
from it.

A fresh family can be empty. A verifier cannot prove a never-observed store
once existed. Compare against the host's protected catalog and any previous
checkpoint evidence. The commands assume a private, stable local filesystem.
A read transaction on an existing writer lock covers the verification itself.
It cannot stop another process from creating a new writer after the command
exits. Portable export of other schemas or incompatible platform paths
requires an independent import step.

### Notes for this release

- `ingest_cursor_session` (an index over the cursors by session, above under the exact
  watermark) was added to the base DDL with no `SCHEMA_VERSION` change, and 0.1.12 keeps schema 30
  for it: a bump fails every installed projection closed until a rebuild, which an index that is
  only added does not need. A projection of an earlier build gains it at its next writer open
  (every writer's open runs the base DDL), a build without it reads a projection that holds it, and
  a projection opened by both builds carries the index either way. No round trip from 0.1.11 to
  0.1.12 and back has been run.
- A runtime ledger's `.meta-head` keeps, after its first line, the keys of its last metadata
  snapshot's parts. An older daemon reads such a head as a different one and journals its snapshot
  once more.
- The first warm start on 0.1.12 over a format 1 record reads every Claude Code and Codex source
  again, once (their normalizers moved): a line appended to a long session meanwhile is readable
  when that session's re-read ends (below, under the turn-end notice).
- A reader of a WAL database rewrites its `-shm`, the daemon's own read-only opens included: a
  digest of an agent's folder taken to show that rosetta wrote nothing leaves `-shm` files out.
  The daemon never takes a `-shm` change as a hint.

## Reading a conversation by turns (0.1.12, 2026-11-28)

A client that draws a conversation wants turns, not rows: a person's prompt, what the agent did
about it (closed), its reply, and how the turn ended. 0.1.12 reads that from the canonical rows as
they are, with no column, index or schema change, and the protocol stays 30: every addition is
additive, and the wire golden pins each new shape under a key of its own while the `frames` and
`mutations` lists other clients count stay as they were.

### The turn-end notice and the MCP convention

A turn's end is a canonical notice, `turn_ended`, with an `outcome` of `finished`, `failed` or
`stopped` and an optional `reason` of at most 512 bytes (the agent's own words for a failure or a
stop), written as a `system` row after the turn's last row by the adapter that can see it. When a
turn records several ends, the last one stands.

- **Claude Code** writes no record that says how a turn ended (its `turn_duration` record carries
  only a duration), so rosetta reads it from three records it does write. An assistant record whose
  stop reason is terminal (`end_turn`, `max_tokens`, `stop_sequence`, `refusal`) ends its turn
  `finished`; the end is keyed by the response, so a response persisted as several records ends its
  turn once, after the last of them. The record Claude Code writes in place of a reply when the API
  call failed (`isApiErrorMessage`) ends its turn `failed`, with its text, bounded to 512 bytes, as
  the reason, and is no longer shown as a reply. The record a person's interruption leaves
  (`[Request interrupted by user]`, with no `turnOrigin`) ends the turn `stopped` and is no longer a
  prompt, so it opens no turn; tool results in it still close their calls.
- **Codex** names each turn (`task_started`, the turn's `turn_context`) and closes it
  (`task_complete`, `turn_aborted`). Every row of a turn carries it: the person's prompt opens the
  turn as `human_turn`, every other row is the turn's `agent_cycle` under the turn's id, and a row
  Codex wrote before any turn id keeps a group of its own. The end is `finished` for
  `task_complete` and `stopped` for `turn_aborted`, with the reason Codex gave unless it is
  `interrupted` (a person's stop). Codex records no failed turn that rosetta has evidence for, so a
  Codex turn never reads `failed`.
- **The other agents** record no end rosetta reads yet; their turns read by the rule below.
- **MCP.** A tool of an MCP server keeps its native name and carries `namespace: "mcp"` and the
  server's name as `provider` (`NativeToolRef`). Claude Code's `mcp__<server>__<tool>` is the first
  adapter to fill them. The turn read counts a run's MCP calls by server from those two fields.

Claude Code's normalizer is at 40 and Codex's at 23, so 0.1.12 reads every Claude Code source and
every Codex rollout again, once. Over a record of stores that happens inside the split's per-store
rebuild, which writes the cursors at the new versions, so the warm start after it reads nothing
again. Over a format 1 record it is a background re-read at the first warm start on 0.1.12. Each
source's re-read is a replacement generation: its earlier content stays readable until the whole
source has been read again and swapped in, so a line appended to that source meanwhile is readable
when that source's re-read ends (measured 2026-11-29: a small session's line in 0.5 to 0.9 s, a
5,000-turn session's in 2.8 to 3.8 s). Reading a known source's growth before its re-read is not in
this release.

### The read by turns, in the store

`rosetta_store::turn_read` (the protocol re-exports its shapes). A turn runs from an opener (a
`user` row, or a row of a `human_turn` or `parent_invocation` group) to the row before the next; the
rows before a session's first opener are a turn with no prompt, keyed by its first row; every other
turn is keyed by its opener's `timeline_id`, stable across pages and live changes. An adapter that
gives one of those two group kinds to any other row type changes the room's rule in the same change.

- **A turn** (`ConversationTurn`) carries its prompt row and up to 64 parts, the newest kept
  (`parts_omitted` counts the rest): replies, requests and compactions as whole rows, and every
  other stretch (tools, thinking, collaboration, other notices) as a `run` digest: tool rows, MCP
  calls by server, tool rows by canonical kind in first-seen order, thoughts, failures, still
  running, first and last activity, and its newest 16 media. A turn's own counts cover its whole
  range whatever was left out, so a turn of 2,000 rows is sent closed at the size of a turn of 2. A
  compaction is its summary row, or its notice when no summary follows before the next reply,
  request or end; a turn's end and a replaced notice are in no part and split no run.
- **Its state** is its last recorded end; else `open` for the session's newest turn, `cut_off` when
  a later turn recorded an end, `unknown` otherwise. The later end is read from the turns already
  read where they say it, else by ONE backward probe per read for the latest end past the first
  rows not read. On a completed projection the partial `message_turn_end` index lets
  this probe skip non-end rows even on an agent that records no ends.
- **A page** (`TurnPage`) is the newest `limit` turns whose first row is below `before` and at or
  above `since`, oldest first, with `more_before`, under the exact-watermark rule. Its cost is
  bounded by the page, not the session: the openers come from a backward walk of the
  `(session_id, ordinal)` key, the page's rows are read once forward as scalar columns (no prose;
  of `detail` only a notice's type, outcome and reason and a summary's purpose; each tool row's
  `tool_detail` is read once to see whether it names attachments, and parsed only where it does)
  and folded in Rust, and only the rows sent whole are decoded.
- **The outline** (`TurnOutline`) is one forward pass over the whole session: every turn as a
  `TurnMark` (its key, range, bounds, state, media count and a preview of at most 160 bytes of its
  prompt, cut on a character boundary). A turn's range, and one run's range inside it, is read with
  `queries::timeline_range_visible`.
- Every statement of the read is a named constant whose plan a unit test holds to one index seek,
  with no scan of the message table and no sort; none walks a session's family, and none orders by
  a rowid. A withheld session answers `withheld: true` and no turn.

### Routes, and the turns view of the session socket

Three GET routes read a conversation by turns, each in one SQLite snapshot:
`/api/sessions/{id}/turns` (a page: 1 to 100 turns, default 20, before an opener ordinal, bound to
the session's watermark: 410 on a mismatch, never a rebase), `/api/sessions/{id}/turns/outline` and
`/api/sessions/{id}/turns/{key}/rows` (a turn's rows, paged like the timeline: 1 to 1,000, default
200, narrowed by `first`/`last` to one run, clamped to the turn). A 404 with `not_found` is a
missing session or turn; a daemon without the routes answers a bare 404 to the bearer and 401
`wrong-route` to a grant, which is how a client tells it apart (`docs/AUTH.md` §5.4).

The session socket has an opt-in view by turns, `/ws/sessions/{id}?view=turns&limit=N` (1 to 100,
default 20; a value outside is clamped, never refused). It sends `hello`, a `turns_snapshot` of the
newest turns, then `turn_changed` frames: each burst of commits (one hub item and what is queued
behind it, at most 257) is read back as whole turns in one SQLite read, one frame per changed turn,
oldest first; an arriving opener also re-sends the turn before it; a recorded end re-sends the
window's turns it moved to `cut_off` (turns older than the window are not re-sent: a client that
holds them reads them again with its next page or outline). A changed watermark or a resync brings
a fresh snapshot. Only a burst's last frame is stamped, so a resume repeats a burst rather than skip
one. A socket that asks for no view gets the rows stream byte for byte.

An old page of a session whose agent records no ends probes that session's later rows once per page:
measured on a 10,000-row session, 7 ms with no ends against 2.5 ms with ends. A
partial index over the ends would remove the probe; it is a schema change and not in this release.

### The clients

- **TypeScript** (`@vibefield/rosetta-protocol`). `RosettaClient.turns(sessionId, { limit, before,
  since, watermark })` pages a session by turns from the newest back, each page oldest first, bound
  to the first page's watermark (a session read again since is `CursorExpiredError`: read again from
  the newest); `turnOutline(sessionId)`; `turnRows(sessionId, key, { first, last, limit, cursor })`.
  `subscribeTurns(sessionId, handlers, { limit, outline })` opens the socket's turns view: one
  snapshot of the newest turns, then each turn that changed or arrived, replaced by key and appended
  when newer than every held turn. A reset keeps the held turns until the next snapshot. With
  `outline: true` each snapshot reads the outline first and hands it over with the turns, the frames
  after it wait, and an arriving turn grows the held outline by a mark the client makes from the turn
  (exact but for media when parts were left out); an outline read is tied to the socket whose snapshot
  asked for it, and is dropped with it if that socket closes first. The snapshot carries the frame's
  own `withheld`. `TurnsSubscription` is a class with `close()`, `restart()`, `turns()` and
  `outline()`. A daemon before turn reads is told apart exactly (a grant's 401 `wrong-route`, the
  bearer's empty 404): the client throws `TurnsUnsupportedError` (`name` set, the original as
  `cause`), only on the turn routes; a turns socket answered with a `timeline_snapshot` hands `onError`
  the same error and closes for good. The store routes are `stores()`, `storeSessions(name, { limit,
  cursor })`, `reloadEnrollment({ waitMs })` and `deleteStore(name)`; a 0.1.11 daemon answers each
  with a bare 404, which a host reads as "restart it with the record". `readAssetRange` and
  `mediaAssetUrl` are below. The package's own modules: `subscription.ts` holds the socket's base
  (connect, greet, backoff, resume), and the imports run one way (`client.ts` → `turns.ts` →
  `subscription.ts`).
- **A handler may close a subscription.** Any handler of a turns or a session subscription, in
  TypeScript and in Swift, may call `close()`; from then on `closed` is the last status said and no
  further frame, snapshot or reset is handed over. Known limits, for a later release:
  `CollaborationSubscription` says `live` after a close in `onReset` at a snapshot and `resyncing`
  after one at a resync, and `retry()` leaves a reconnect timer armed after a close (it says and
  dials nothing when it fires).
- **Swift** (`RosettaClient`, the root `Package.swift`). It reads a session by turns (`turns`,
  `turnOutline`, `turnRows`), its shapes held to the wire golden's `turn_page`, `turn_outline` and
  `turn_frames`: strict on a turn's key, session, ordinals and state, the rest of the turn whole in
  `json`, an unknown state or part kind as `.other`. A daemon before the turn read is told apart as
  the TypeScript client tells it, and throws `TurnsUnsupportedError` (a type of its own, with a
  `message`). `subscribeTurns` follows the socket's turns view with the session subscription's law
  (resume from the stamp, resync, backoff, the sync deadline); `onSnapshot` hands `withheld` beside
  the turns. A daemon without the view answers with today's `timeline_snapshot`: the subscription
  says `onUnsupported` once and closes for good. The session socket's pinned `frames` stay ten; the
  turns view's two frames are pinned under their own key and read as `.other` by an older build.

### The conversation view (`@vibefield/rosetta-room/conversation`)

The room's conversation view reads one conversation by turns, over an ordered chain of session ids,
through two ports the host hands it: a `ConversationSessionPort`, whose `open` answers a client for
one session (at once, or after a credential) and whose every `open` the view follows with exactly
one `close`; and the room's `AssetSource`. Its client needs the turn reads and the two member reads;
`RosettaClient` satisfies `ConversationSessionClient`, held by a type-only compile check in
`clients/room/src/conversation/rosetta-client.ts`. A client without the turn reads, or a
`TurnsUnsupportedError` (told by its name), is drawn as unavailable, never as an empty
conversation.

- **Placement** is one pure function, `conversationRowsOf`, that the view and any other client
  share. Its input is the chain's outlines, so the list's length is known before a turn's body is
  read. The order: a boundary per session; per turn a day row when its calendar day differs from the
  turn's before it (the chain's first turn always has one), then the turn; a host's item after the
  last turn that began at or before it, in time order, items of one time in the host's order; the
  tail last. A turn with no time takes the time of the turn before it. `conversationLeads` says which
  rows carry the agent's lead: once per run of the agent's rows, a day, a boundary, a person's row or
  a prompt starting a new run.
- **What is held.** What is in reach is held whole, even when it alone passes either bound (400
  bodies, 8 MiB): the turns in view and 20 on each side, the chain's newest 20, a turn the view keeps
  (a run open in it) and a turn still at work. At open the first range is told over estimated
  heights, so a newest session shorter than about two pages may reach the session before it at open,
  never further than a page above the first turn in view.
- **Words.** Every words slot falls back to rosetta's own plain words (`CONVERSATION_WORDS`,
  `defaultRunWords`, `RUN_ROWS_WORDS`, `omittedPartsWords(n)`, `CONVERSATION_MEDIA_WORDS`). A host
  may pass `words?: Partial<ConversationViewWords>` for seven more lines: `runReading`,
  `runFailed(reason)`, `runEarlier`, `omittedParts(count)`, `mediaFailed`, `mediaRetry`, `mediaPlay`.
  A slot is the whole line: the view appends nothing to it, and `runFailed` is handed the read's own
  reason so a host can leave it out.
- **First frames.** `AssetSource.mediaFirstFrame` lets a host whose `mediaAssetUrl` serves byte
  ranges have a video's first frame drawn before play. Without it a video's address is asked only on
  play, as the room's rail asks it.
- **The entry and its sheet.** `@vibefield/rosetta-room/conversation` and
  `@vibefield/rosetta-room/styles/conversation.css` (imported after the host's tokens). The entry's
  static graph is the view's own files plus `react` and `@tanstack/react-virtual`; the clean
  consumer of `tools/npm/check-packages.mjs` loads it in node and typechecks a view over a
  `RosettaClient` port with both sheets. Host tokens read: `--tr-conv-pad`, `--tr-conv-gap`,
  `--tr-conv-column`, `--tr-conv-quiet` and the turn sheet's `--tr-conv-*`, each with a default.
- **Its bench** (`clients/app/test/conversation-bench.electron.mjs`, `npm run test:conversation-bench`;
  a hidden window, 960 × 940, shown on Linux CI's virtual display; no input event) holds: at most
  1,500 elements under `.tr-conv` at the
  foot and through a scroll of all 5,000 turns (208 at the foot, at most 413 over the scroll); one
  arriving turn renders at most 2 turn components in its commit; older bodies landing above the first
  row move it at most 1 px (−0.06 px); a scroll through every turn holds at most 400 bodies, 8 MiB of
  reply text and 3 open sessions; and the median commit time of 20 arrivals at 5,000 turns is at most
  1.5 times that at 200. That last budget missed at first (3.04 on 2026-11-27, with 2.55 and 7.75 ms;
  3.84 before its fix) and holds now: 1.11 and 1.33 on two runs alone (2026-11-29; one run that day
  measured 1.94 and did not repeat). An arrival grew with the length for four reasons, each mended:
  the virtualizer placed every row again on every render, because its key function was a new one each
  render (it is now the same while the rows are); the view made its rows (`conversationRowsOf`) and its
  map of placed marks over every mark (the rows now grow by `conversationRowsAfter`, which a seeded test
  holds equal to `conversationRowsOf` at every step, and each session's turn places grow when its
  outline only grew at its end); each placement asked the estimate of every unmeasured row (an
  estimate is kept by its place for the rows that are the same objects); and the feed made its index
  again over every turn (a turn that lands at the end is added to it). The turn count is kept with the
  rows and the rows in view are found by halving. What is left grows only in the virtualizer, which
  places every row again when the row count changes (about 0.3 ms at 5,000 turns). A counted check
  holds the same arrival without a clock (`conversation-model.test.mjs`: an arrival reads the day of
  the new turn alone, at 5,000 turns as at 200).
- **The fixture.** `@vibefield/rosetta-room/fixtures` exports `createConversationDemo`: a
  deterministic synthetic chain (by seed and `now`) whose port answers as the daemon's turn reads do,
  covering paging under a watermark, a run's rows by range, a live subscription with `append` and
  `reset`, an "unsupported" client and PNG pictures. Tests, the bench and a host's catalog draw the
  view with it, with no daemon.
- **Parts.** The room's transcript parts (prose, the attachment rail, a video's tile, the compaction
  marker and its summary) read `PartsContext`, not the room's context: the host's assets, one lease
  per session for a client that only reads stored members, the host's copy door and home, and the
  host's store. `RoomProvider` provides it from the room's own values, and a view with no room
  around it provides it alone and says which session each part reads through with
  `ReadingSessionProvider`.

### The History room's reader

- **Runs.** A closed run mounts none of its rows; its line (which names what it holds, and changes
  when a row joins) and its image rail stay drawn, so a reader, or a test, finds a closed run by
  those. A force opens a run in the same render it rises: a search landing in the run, a highlight, a
  search hit inside a worker its line owns, or a worker revealed through a link; so the landing's row
  is there in the commit that lands. A press on the head of a forced run closes it (or opens it
  again), and that holds while the same force stands; a new force (another landed row, another
  highlight, another reveal, the same worker revealed again) opens it again. When the force ends, a
  run the reader pressed while it stood returns to what the reader chose before (else the fold
  preference); a run the reader left alone stays open, and that becomes the reader's choice. State
  held inside a component of a closed run (a subthread's, a workflow's or a thought's own open state;
  a compaction's loaded text) starts again when the run reopens; state in the disclosure store
  (lines, events, team messages) survives.
- **Cost of an arrival.** An arriving row derives what it changes, not the document. Rows are
  replaced and never changed in place, so each step keeps what it made, keyed by the objects it was
  made from, and hands it back when its inputs are the same objects; anything else (a page landing
  above, a cut or an id that moves a row before the last fold's end, an id seen twice) derives as
  before. The turns, the activity cuts and the sittings fold on from where the last fold ended; the
  plan keeps the groups, the cluster parts and the row-to-sitting entries of the sittings an arrival
  did not change; the activity plan hands back the leading sittings that are the same objects, and
  the identity pass hands them back unread; a sitting drawn again hands back the elements of the
  blocks the row did not change. A block whose rows are the same objects and whose fields are equal
  keeps its identity (`sameValue` compares arrays, maps, sets and plain objects by value, anything else
  by identity); each block and each sitting is memoised (`ReadingBlocks.tsx`), and the facts of team
  traffic, workers and workflows reach only the blocks that draw them. The reads of each commit no
  longer walk the document: the prompt jump stops at the first own message above the view, the
  landing anchor is not measured while the conversation's start is loaded (no page can land then),
  the tail's counter reads only the rows past those it read, the day pills are stamped when the
  sittings drawn change (and as a scroll moves), and a reply's copy act is sticky only while it is
  drawn (a sticky box on every reply cost a pass over each after every layout). Counted on a synthetic
  conversation: one arriving command renders 2 reading blocks at 200 and at 5,188 rows; with every run
  closed the document mounts 902 elements at 200 rows and 23,410 at 5,188; one press renders one run
  group. The window test `clients/app/test/transcript-arrival.electron.mjs`
  (`npm run test:transcript-arrival` in `clients/app`; a hidden window, no input event) holds no
  element inside a closed run, at most 3 reading blocks per arrival (2 measured), and the median
  arrival commit at 5,188 rows at most twice that at 200: measured 1.63, 1.16 and 1.38 (2026-11-29),
  where it missed at 5.73 and 5.89 on 2026-11-27, before the folds. Its 20 timed arrivals per length
  are taken in four rounds that alternate the two lengths, each on a fresh column, and the page's
  commit hook takes its own time out, so a change of core speed during the run moves both medians
  alike. What still grows with the length is small (each part well under a millisecond at 5,188
  rows): a few scans per arrival over the conversation's sessions and rows, the layout of a column
  that mounts every row (the reader does not window: 29,904 elements under the scroller at 5,188 rows,
  1,159 at 200), and React's development build, which the check runs.
- **A turn's end.** The reader draws nothing for a turn that finished (a missing stretch before it is
  still said, before the next drawn row or, when none follows, after the last turn), a failed-tone
  hairline "turn failed" (with " · reason") for a failed turn, a plain "stopped" for a stopped turn,
  and a plain "turn ended" for an outcome it does not know.

## What an agent still holds: session sources (0.1.16, 2026-12-19)

A store keeps every session it read. The agent that wrote a session may no longer have it: an
agent clears its own old sessions, a person deletes one, and a store can be opened on a machine
the agent never ran on. Nothing in a store changes when that happens (above, under Reload: a
file that is gone keeps its session from the ledger), and the session reads as before. One thing
does depend on the agent's own copy: an agent continues a session only from its own transcript.
So a host that offers to continue a session asks the daemon first whether the agent still has it.

`GET /api/session-sources?session_id=a,b[&fresh=1]` answers one row per asked session the daemon
holds, in the order asked: `{ "session_id", "present" }` (`crates/protocol/src/sources.rs`). At
most 256 ids a call; a session the daemon does not hold is left out; bearer only, since the
answer says what is on this machine's disk.

- **`present: true`**: a transcript the agent names for that session is in its root now.
- **`present: false`**: every transcript in the root was named, and none is that session's. A
  root that does not exist holds none.
- **`present: null`**: the daemon cannot say. A reader treats it as unknown, never as absent,
  because a wrong "absent" withdraws an offer the agent could have honoured, and a wrong
  "present" only leaves the agent to refuse for itself.

How it is read. The route reads no projection and opens no file of an agent's. A session's
native id and its runtime come from the hub's mirror, so a retired store's sessions answer like
any other's; the runtime's kind and identity root name the adapter and the directory (the layout's
`~` form expanded under the daemon's home, an enrolled root as it is). That root is walked as the
roll call walks it, by the adapter's layout, and each file of the adapter's
`census_session_streams()` is asked for its session by `named_path()`: the census gains a
`SessionRoster` (`crates/pipeline/src/discover.rs`), the native ids whose own transcript the root
holds. All agent knowledge stays in the adapter: the name rules are the ones a take-in by session
already uses, so a compressed or archived transcript names its session as a plain one does, and a
child session is answered by its own transcript.

When the roster cannot say. An adapter with no `census_session_streams()` (its sessions are rows
of a shared database: Hermes, OpenCode) has no roster. A transcript whose name does not say its
session, or says one only a database can confirm (Antigravity), and a walk cut short at its file
cap, leave the roster incomplete: the sessions it named are still present, and every other id is
`null`. A walk that fails, an agent kind the daemon has no adapter for, and a server with no
daemon behind it (`AppState` with no `SessionSourceProbe`) answer `null` for every session.

What "present" does not prove. It says a transcript of that name is in the root. It does not open
the file, so it does not say the transcript is whole, and it does not check the name against the
folder the agent would be started in: an agent that files its sessions under a name of the working
folder finds a session only when started in the folder it ran in, which is the host's own check.
It goes by the name, as the agent's own lookup does: a session is present by a transcript named
for it, and a transcript whose records carry another session's id than its name says does not
make that other session present.

Freshness and cost. The daemon (`crates/rosettad/src/session_sources.rs`) keeps one walk per
root for 60 seconds, and callers that ask together share one walk. `fresh=1` answers from a walk
that began after the call did: a host asks that way just before it starts an agent, and without it
for lists. A walk costs what the roll call's census of that root costs (directory reads and one
`stat` per claimed file), and nothing per session beyond a set lookup. Nothing is written and
nothing is persisted: no schema, cursor or ledger frame changes, the protocol stays 30 and the
projection schema 31, and an answer never feeds a purge.

The roll call uses the same roster. A host about to offer an import wants two figures per
agent: how many conversations the agent's own root holds, and how many of them the daemon holds
already. `/api/discoveries` rows gain `conversations` (the roster's ids whose name puts the session
at the root of its own tree; Codex's names cannot tell a subagent's thread from a root, so it
counts both) and `held` (how many of those ids, as `session_id(runtime_id, native id)`, are in the
hub's mirror, in any store). `conversations` comes from the census walk, made once at start;
`held` is counted when the route answers (`ConsentGate::rows_held`), so it follows a store as it
reads. Both are `null` where the roster is absent or incomplete, never zero, and an older daemon
omits them. `sessions`, the content-free estimate that includes children, is unchanged.

The clients. TypeScript: `sessionSources(sessionIds, { fresh })` and `MAX_SESSION_SOURCES`
(`clients/ts/client.ts`); no id asks nothing, and more than a call takes is refused before any
request. A daemon before 0.1.16 answers the route with a bare 404, which a host reads as "cannot
say" for every session. The Swift client has no call for it.

## What a context window holds (2026-12-22)

A session's figures say how full its context window is. What fills it is in no projection: an agent
that tells it at all tells it in its own record, each in its own way, and only the newest request
matters. So the daemon reads that record when somebody asks, and stores nothing of it.

`GET /api/sessions/{id}/context` (`crates/protocol/src/context.rs`, the types in
`crates/core/src/context.rs`) answers `{ "status": "read", "reading" }` or
`{ "status": "unavailable", "reason", "retryable" }`. A reading has the model's own count of its
last request (`used_tokens`), the window, where the agent makes room by itself if it says, and five
parts in one order: `system`, `mcp`, `skills`, `instructions`, `conversation`.

- **It closes on the model's count.** Where every part has a figure, they add up to `used_tokens`.
  An agent's own division is an estimate; its reader sizes it to the count.
- **A figure nobody gives is left out**, never 0. A part with no tokens, no count and no entries
  holds nothing.
- **Names, paths and numbers alone**, and the line a tool or a skill has from its author. No text of
  a prompt, a reply, a tool's result or a file is in an answer, an error or a log. The names were
  written by the agent and by programs it started, so they are shown and nothing acts on them. A
  skill's file and a file of instructions are named by their absolute path, the best one the record
  gives: nothing here opens it, or looks whether a file stands there.
- **A read grant for the session opens it**, as it opens the session's text (docs/AUTH.md §5.4).

The adapter says where the record is and what it means (`AgentAdapter::context_source`,
`crates/adapter-support/src/context.rs`), and opens nothing. A record is one of two kinds:

- **A transcript**, whose adapter folds its lines and names the ones that fill the window anew (a
  compaction): nothing before such a line is in the window. The daemon looks for the last one from
  the file's end and begins there. It keeps the fold and where it had read to, in memory, for the 32
  sessions asked last, so the next ask reads what is new. A file that was replaced, or is shorter
  than what was read of it, begins again. A last line that is not whole waits for the next ask. A
  compressed transcript, which an agent no longer writes to, is decoded into a temporary file first,
  and is `unreadable` when that takes longer than two seconds.
- **A database** of the session's own, which is asked one statement each time, in place, by the
  bounded read-only door every live SQLite read goes through. An agent that holds it locked for more
  than about two seconds makes it `unreadable`, and the caller may ask again. A file the agent has
  made and not written to yet is `uncounted`, and is not opened: a lock in that moment can make the
  agent's own first write fail.

The record is found by name: the agent's root is walked by its layout and each file is asked for its
session, as for session sources above. Of several records of one session the newest is read.

When there is no reading. `unsupported` (not retryable): the daemon reads no window from this
agent's records, or this session's are from before they told its parts. `missing`: the root holds no
record of the session. `uncounted`: the model has not counted a request yet. `unreadable`: the
record is there and could not be read. A session the daemon does not hold is 404.

**Codex** (`crates/adapters/codex/src/context.rs`). A rollout never says the division, but it lets it
be told: since 0.164 it holds the tool definitions sent with a request and a label for every text
(`content_item_kinds`), and after each answer the model's own count of the request. What was recorded
between two counts is what the window grew by, so no tokenizer is needed. Only pieces that came between
the same two counts share what they grew it by, after their length; a picture takes what the texts
beside it leave, reasoning is the count the model gives of it, and growth that nothing was recorded for
is a row of its own, `overhead`. When a window holds less with no compaction, the reasoning goes first,
since the model drops that once it has answered.

A compaction's record holds all of the history that goes on from it, the tool definitions included, so
a thread is read from its last one, and its summary has the size its own usage record gives. Until the
next request the total is the agent's own estimate, which is told as the total and never taken for a
count. The window is the one the agent reports, 95% of the model's own; it makes room at 90% of the
model's own, so at 18/19 of the window. A lower limit in the person's config is not in the rollout.

Tools that are loaded when they are needed stand under their MCP server, with the tokens of the line
that names them. Skills are listed by where each comes from, a plugin's by the plugin's name; one whose
place says neither has no scope. A skill has the path of its file, unless the list writes the folder by
a short name it never explains. The record does not say which file an instruction came from. The
person's own are named as the `AGENTS.md` of the agent's data folder; a project's, which the agent joins
from the project's root down, as that of the folder the session works in. The file may stand higher up,
or be an `AGENTS.override.md`, which the agent reads before the other. A thread from before 0.164 is
`unsupported`. One that goes on from another rollout (`history_base`) is `unreadable` until its own
first compaction, since what it began with is not in its file.

**Antigravity** (`crates/adapters/antigravity/src/context.rs`). The agent says the division itself, in the
newest `gen_metadata` row of the conversation's own store: each message, tool and section of its prompt,
at its own estimate of bytes over three. The statement takes that row and the first one, each by its key.
What stands around the messages is the same text in every call, so it keeps the rate the first call
measured; the messages take the rest of the model's count, with the newest answer. A first call whose
estimate leaves that text out (1.1.20) gives no rate, and then every part is sized alike. Of a call that
was tried again the last try counts, where the row's own total is the sum of them all.

The window is the row's `max_context_tokens`. The agent makes room there, so there is no
`compacts_at_tokens`. Skills, rules and the prompt's section on MCP servers have a figure and no names;
servers whose tools are loaded up front have both. The same row holds the whole prompt as text: its
numbers and names are decoded, and the rest is stepped over by its length. A division that does not add
up, or has a kind this reader does not know, is `unreadable`: it is another version's. So is a
conversation of one call from 1.1.20, which divides the message alone. A last call that the model did not
count is `uncounted`.

Nothing is persisted: no schema, cursor or ledger frame changes, and the protocol stays 30. The
TypeScript client has `sessionContext(sessionId)`; the Swift client has no call for it.
