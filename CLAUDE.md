# Rosetta

Multi-agent data ingestion engine in Rust — the ground-up rewrite of `p008/spaghetti`.
Three jobs: full-text search over agent transcripts; live session/metadata observation
for the agent-view app; live distilled metric feeds for runtime monitors (chopsticks).

Read `docs/ARCHITECTURE.md` before designing anything. Read
`docs/groundtruth/RESEARCH_PLAN.md` before touching any adapter — it holds the
surveyed per-agent sourcing plan (11 agents, tiered, with citations).

## Iron rules (each one is a spaghetti failure mode — do not relitigate)

1. **Layer separation.** L1 ground truth (data under `groundtruth/`; dev-time
   Python evidence tools under `tools/groundtruth/`; PRODUCT = one canonical
   `groundtruth.json` plus generated `groundtruth.html` per captured agent) →
   L2 runtime (`capture`, per-agent parsers in `crates/adapters/*` designed against the
   common interface with the L1 file as their SPEC — never against fixtures or
   intuition — plus `core`, `pipeline`, `store`) → L3 services (`protocol`,
   `server`). Data flows up only. ALL knowledge about a specific agent lives in
   its pair — `groundtruth/<agent>` (layout and evidence) and
   `crates/adapters/<agent>` (parser); its paths, formats, quirks never leak
   into other crates. Consumers never reach past L3 into the store.
2. **Layer-first, breadth-first.** Never design or freeze an L2 abstraction from one
   agent's shape. The canonical model in `core` is a HYPOTHESIS until Phase 2
   ratifies it against all 11 agents' ground truth. Phases = layers, never vertical
   feature slices on a single agent.
3. **Machine-independent ground truth.** Schemas come from agent source code, release
   channels, and hermetic fixtures. CI enforcement is fixture-only. Closed-source
   agents (no source channel) additionally use `Evidence::Observed`: committed
   structure-only censuses of large organic datasets (field names/types/counts,
   never content — see `groundtruth/<agent>/census/`) plus spaghetti's battle-tested
   parsers as prior art. Raw local data itself is never committed and never
   load-bearing in CI.
4. **Two data representations only:** append-only raw ledger + one canonical
   projection (SQLite plus content-addressed binary members). The projection is
   disposable — rebuilt from the ledger, never migrated.
5. **Persist only what a user cares about.** Normalization is deliberately lossy:
   it cherry-picks the locked, product-defined canonical fields and leaves every
   other native value in the raw ledger. Agent-specific fields, unfamiliar tools,
   progressive snapshots, candidate sets/orderings, correlation candidates, opener copies,
   per-field merge histories, and other reconciliation machinery may exist transiently
   in RAM, but must never become canonical SQLite columns or tables. A new agent shape
   may update that agent's parser; it may not expand the canonical model without an
   explicit product decision. Rewrites and restarts rebuild the affected projection
   scope from the ledger instead of persisting a second fact journal in SQLite.
   Minimal bounded cursor/provenance (including provenance for one selected user-facing value),
   readiness, and coalesced search-repair watermarks
   may persist for their named correctness consumers, but they may contain identifiers
   and counters only—never native payloads, normalized op JSON, candidate values, or
   merge history.
   **Session ownership is metadata-only:** every adapter must settle one normalized primary
   `cwd` and at most one local checkout project from its bounded session metadata source.
   Adapters may identify that project by a checkout-group root or by another native session;
   the shared meta resolver, never an adapter, mints the canonical id. Ordinary clones stay
   separate while linked Git worktrees converge. If the source cannot prove ownership, it
   stays absent. Full-stream records may carry a changing cwd
   transiently to resolve relative tool arguments, but may never create a project, reassign a
   session, persist workspace observations, or revise the canonical cwd.
6. **Parsers exist once, in Rust.** Consumers get generated types (ts-rs from
   `protocol`). Never hand-write a second parser in another language.
7. **One ground-truth file per agent.** An agent's ground truth is solely and
   fully reflected in `groundtruth/<agent>/groundtruth.json` — the ONLY
   source of truth, rebuilt by `build_canonical` from the intermediates in the sibling
   `sources/` dir (fixture captures, censuses, SQL dumps). Intermediates
   contribute; they are never authoritative. Never read schema truth from an
   intermediate, and never edit the canonical file by hand.

## Current phase

**Phase 3 is underway, with Phase 1 gaps still explicit.** Nine agent data packs and
runtime adapters are registered in `rosettad`. The generic pipeline handles the
JSONL and SQLite snapshot drivers those adapters select, generation-safe rewrites,
deterministic adapter checkpoints, watch-before-scan live ingestion, polling/audit
recovery, and an append-only checksummed raw ledger whose segments are zstd streams
(`RLZ1`, since 2026-09-04; plain `RLG1` is read forever and `rosettad ledger compact`
rewrites it in place) with a derived per-runtime `.segments` index for scoped reads.
Fresh/resumed RAM cold serve has its capture workers compress each batch into its own zstd
frame of an `RLZ1` segment (level 1 by default; `--cold-ledger-codec plain` writes plain
segments instead). After canonical/search readiness, one background worker compresses any
closed plain segments that remain (a plain cold build, older archives), targeting 10% of one
core with macOS utility QoS. Atomic verified replacement preserves concurrent reads and crash
recovery; interrupted maintenance resumes from remaining plain segments on a warm start.
A normal fresh `serve` binds HTTP/WS
before discovery, then constructs the canonical schema in a named shared-memory SQLite
database. Metadata is planned off the writer thread, a few runtimes at a time; each enrolled
adapter's bounded, source-free metadata batches commit there in registry order and drain
through `Hub::absorb_meta`, and that runtime's producer starts capturing at once, so projects
and top-level sessions are immediately public while payload ingestion continues and no
runtime's capture waits for a later runtime's skim. Adapters stream, ledger, and normalize in
parallel through private RAM planners, handing each source to the sole canonical writer as a
closed source (terminal generation, final checkpoint) as soon as nothing can supersede it — a
session is held only while a restart's sibling heal could still replace its transcripts — under
a 256 MiB in-flight budget (64 MiB for the small-tree lanes, 192 MiB shared, each with a drain
ticket). Root-tree adapters (Claude Code, Codex; `ColdAdmission::RootTree`) walk newest root
trees first: the physical files several trees read (a Codex `state_N.sqlite`) first, then a
small-tree lane (largest source ≤ 64 MiB) and one big-tree lane, each its own pool runtime with
fair head grants; their fresh JSONL passes read each transcript only to its metadata cut (the
skim's length), and the live runner lands later growth as append growth. The writer applies
every item in transactions of at most 16 MiB, round-robin over lanes, and writes a completed
session's tool rows, resolved on the writer, in the same bounded slices. Every other adapter
keeps the path walk. Every capture pass is a private-build pass
(`IngestOptions::private_build`): a generation ends wherever the file stops it, by the
end-of-file rules. A source caught mid-append ends at its last complete record (the live runner
lands the rest as append growth); one that vanishes, keeps changing or fails a read ends at the
last record read, or closes skipped with a fresh cursor if none was; an unclean generation — a
replacement, a snapshot or document one included — activates its parseable rows. Each holds its session
Streaming, as a live pass does. One capture pool shared by every runtime (a
worker per core but one by default; `--capture-workers 0` restores one producer reading its
runtime's files in turn) reads, normalizes and frames the fresh JSONL sources a batch at a
time ahead of each producer, which becomes its runtime's sequencer. For runtime-admission
adapters it commits strictly in path order, so ledger bytes, planner and closed sources equal
the serial walk's for any worker count. For root-tree adapters it takes one event at a time from
whichever lane is ready, and the physical frame order and message rowids may vary between runs
(decision U-2, 2026-11-02). On any walk, as already at 3ca7410, so may which runtime's block of
cursor ids comes first: it follows which runtime checkpoints first. These do not vary: per-source
ledger content (`sourceSetDigest`), cursor ids within each runtime and ledger file ids (path
rank), the logical projection, ranked search, and whether the build publishes. A source that
names a session of another lane's tree fails the build closed.
`--experiment-cold-admission runtime` reproduces the path walk byte for byte. Look-ahead is
byte-bounded (a reserved slice for each small-tree lane; a running step counts what it may still
read) and parks rather than blocks. On macOS the daemon maps every allocation over 2 MiB on its
own, so the capture buffers it frees leave the footprint at once (`rosettad::large_alloc`). On a
pooled root-tree walk emission never blocks the sequencer: a lane whose writer budget is full
holds its one prepared emission and pauses alone. On its way out, each producer's
`StreamedPreparer` ranks final ordinals and withholds each session's tool/usage/file-edit facts
until the session's last roster source; a session no other source crossed hands them to the
writer with that source, which resolves them (the admission fold's own code) and writes each
tool row once, while a crossed session's facts go back unresolved. The writer lands those final
rows in the canonical RAM generation while capture continues; whatever is left collects into
that runtime's own RAM fold (partitioned per root tree for a root-tree adapter), never
another's. For a root-tree adapter it admits each closure-proven root tree as soon as its last
source commits (no source crosses between it and another tree, none of its sources abandoned):
one writer transaction folds that tree's remaining tool rows, renumbers its sessions and flips
them out of Pending last, at most once per 100 ms after the first. Bound and tainted trees, and
every runtime-admission adapter, are admitted at the producer's close. Flipped trees are never
retracted; every payload read route honours Pending (a full command checks its own session and
reads the staged ledger before publication; the metadata mirror withholds a Pending session's
activity until publication). Per-file imperfections the live path absorbs no longer
refuse a fresh or resumed start (2026-09-28): files that vanished, cannot be read, are
unidentified, or are not yet sessions (unidentified, and no delimiter ends their first record
yet: `files_unfinished`) wait for live admission; sources missing, unreadable or unstable at
capture and malformed records publish Streaming; one `tolerated per-file imperfections (…)`
stdout line per runtime and profile counters report them; a resumed start's interrupted source
whose file is gone ends at the last staged record, sealed and activated like a fresh source that
vanished, and is counted `missing`, so the archive stays rebuildable (2026-11-01). A file that
cannot be read (no permission, a bad sector: `CaptureError::unreadable_source`, never a limit of
the process or a failure on our own files) costs any pass, live and warm ones too, that file
alone (2026-12-25): it is counted and named on stderr, what is projected of it stays, and it is
read again on a hint, when it moves, when a poll finds it open or gone, every 20 polls, or at the
next start. Under any folder or session policy, the sessions whose owner it may tell
(`AgentAdapter::tells_ownership`) wait for it uncaptured. A truncated walk, a checkpoint conflict, a
record past the raw frame limit, an interrupted source whose identity changed, and bug-shaped
close errors still refuse;
finite `ingest`, `watch` and the disk `ColdEngine` keep the strict gate. No runtime is
retained whole in RAM. Open session subscriptions receive one resync barrier; parser
fragments and reconciliation state are never public. Admission is per closure-proven tree only
where the adapter declares the closure promise (`AgentAdapter::cold_admission`) and the
cross-tree state converges in any order (usage owners, drift sample); a fork copy's visible
per-row usage badge may therefore empty once, when its older origin lands later (decision U-1,
2026-11-02: counted as `usage_displaced_visible`, the session resynced, no wire flag). Elsewhere it
stays runtime-granular: cross-file relations cannot expose a half-reconciled session merely to
manufacture finer UI progress. Shared-cache readers and the writer follow one lock order
(writer: `session` first; DDL transactions DDL-first; readers: a `session` read first), so no
SQLITE_LOCKED can park the build; finalization on the shared generation is two transactions
(refold, then DDL-first indexes and readiness). Finite `ingest` keeps the retained
closed-runtime path.

After every runtime closes, the daemon performs set-based finalization and full validation in
RAM, drains and fsyncs the staged raw ledger, backs the canonical database up to a
same-filesystem private file, syncs and atomically installs it, then switches the read router
from RAM to disk before releasing the RAM generation. Detached search remains explicitly
Building and does not start until that switch; it wakes right after it, before any runner's
catch-up, whose commits become ordinary revision-stamped repairs. Watchers are armed before metadata, and their
queued suffixes flow into the ordinary live runner after publication. Cross-session aggregates
(heatmap, usage decomposition, and contribution) and the `/api/pricing` coverage report return
protocol-v7 `not_ready` while the reader
targets shared RAM; this prevents presentation scans from contending with the sole canonical
writer. The renderer waits for `canonical_ready` and hydrates project aggregates with bounded
concurrency after publication. An existing complete projection is live immediately: watchers arm,
then each runtime's first tail reads the cursors of the census's newest plain transcripts (at most
128, in one statement) and catches up the ones behind their committed evidence, so a line appended
while the daemon was down is readable before any inventory; then one bounded current-inventory
skim (which reads every session's readiness in one statement, stops between sources on a stop, and
applies only the session and project rows it changes) hands the runner its roster, and
`LiveRunner::catch_up` drains queued hints and forces one cursor-relative stat poll before the
ordinary cadence. It does not re-enter cold/backfill state. Every walk down a session family
names `session_parent` (`INDEXED BY`) and the walk up reads each parent by its key, because
statistics are gathered only at finalization and a projection imported with no child session would
otherwise plan each walk as a scan.
Polls compare files with each source's committed cursor evidence (normalizer, observed length) held
in RAM: seeded from the cold writer's final checkpoints on a fresh start, or, at a warm start, for the
newest transcripts, from the one read the first tail made, otherwise read from a cursor row once,
and forgotten whenever the runner streams that source.
`--stop-after-meta` and legacy incomplete disk projections retain the disk-progressive `ColdEngine` path: its four lanes
(live ▸ boost ▸ starter ▸ completion), slice budget, boost queue, and scoped row effects remain
the recovery/audit topology. Only a legacy incomplete projection's `ColdEngine` run attaches and
drains (and, when its loop ends, closes) the boost queue; every other serve mode, the
`--stop-after-meta` metadata audit included, attaches none, so `/api/ingest/boost` answers
`queued: false` (2026-11-01). Finite `ingest` and explicit `rebuild` remain private, validated,
atomic publication paths and never slice. An idle daemon
appends nothing to the raw ledger: the rotating audit verifies a file's committed
content chain (tail checkpoint v2 — a resumable byte fold; pre-chain checkpoints are
established in place) and replays only on a real mismatch; snapshot passes stat-gate an
unchanged database without opening it (a read-only SQLite open writes `-shm` inside the
watched root, and the daemon must never hint itself — `-shm` is never a hint); poll
admissions are evidence-driven (first sighting or movement, never presence). Audit-budget
passes still hash snapshot content whole, so a stamp-preserving rewrite is caught by the
audit sweep. The resumable disk cold phase is one named unit
(`rosettad::engine::ColdEngine`) built over an `IngestPlan` — meta's
settled projects → sessions → sources as a RAM value, unproven ownership honestly
unassigned — and a `ProgressBoard` that folds pass outcomes per project onto
`/api/status` (`ingest.projects`, protocol v7); plan, board, and schedule are RAM only
and rebuilt from a skim, while durable progress stays cursors, generations, and
`stream_state`.
Starter and completion passes carry a byte-governed slice budget (`--slice-budget`,
default 1 MiB / 24-record floor — the measured knee of the 2026-08-31 slice-sweep
campaign — batches soft-capped to the slice) that early-ACTIVATES
and seals a clean prefix so every session opens readable fast; paused remainders requeue
as append growth, app boosts run unbudgeted with preemption bounded by one slice, and a
session badges Indexed only once no task for it remains queued. Snapshot-driver sources
always stream whole (revision = whole-content hash); a source that turns unclean mid-pass
falls back to whole-file handling. Dirty sources converge on live-growth semantics on
every cold path: a dirty FIRST generation activates its parseable rows with the session
held Streaming (never Indexed) — identical sliced, unsliced, or rebuilt — while dirty
replacements still abandon outside a private build. `milestone:` stdout lines feed the sweep
harness. A fresh RAM build also prints, as measurement only, per-runtime metadata and admission
milestones, first-session-complete (an optimistic lower bound for a session-granular flip),
first-readable and recent-ready (24 h, 7 d) milestones; newest-10-trees, newest-giant and
small-tree recent-ready milestones, with horizons both from the census cut and `@newest`
(measured back from the newest roster entry, so frozen corpora are stable as they age); per-lane
service delay; a `walk:` line per runtime (with a structure-only `walk-plan` event under
`--json --profile`); one structure-only `census:`
line per roster, a 1 s memory trace with `milestone: memory-peak`, and `usage-copies:` counters at
canonical readiness; `--json --profile` adds the lock waits as a `shared-cache-locks` stage
profile (docs/ARCHITECTURE.md, "Cold-build measurement").
Interrupted disk-progressive work is durable and resumable. Interrupted fresh RAM work never
installs an incomplete canonical database; it retains a named `<ledger>.staged` generation with a
fsynced manifest binding projection, ledger, enrollment, and runtime roots; a stop (SIGINT,
ctrl-c) syncs that staged ledger within 5 s before exiting, as a pause does. The next plain `serve`
replays sealed evidence into fresh canonical RAM, ignores raw-only tails, reserves their generation
in RAM so source retries allocate strictly above it, finishes from the current source inventory
(with the same private-build passes and the same tolerance as a fresh start), and publishes the
same generation. That RAM is the read target, but a resume reconciles once at the end and
finalization renumbers its ordinals, so replay and catch-up withhold every readiness decision:
each session stays Pending (listed, no payload) until finalization and the publication fence,
then one commit applies them just before the backup that is installed — nothing is readable
until a cross-launch resume publishes, and its progress board counts no session done before
then (2026-11-01). The recovery marker survives ledger promotion and is
removed only after SQLite installation. The app does not pass `--restart-incomplete`; that flag remains an
explicit legacy archive/restart operation for old incomplete projection sets. A complete projection
is never moved. `npm run dev -w @vibefield/rosetta-agent-history` builds `rosettad --release` and
passes that exact binary to Electron; mtime-based debug/release selection is forbidden.

Projection schema 13 keeps user-facing canonical rows, rollups, and joins in SQLite while
production FTS5 lives in a disposable detached sidecar. The asynchronous
worker, `projection_state`, and coalesced `search_dirty` consumer landed together; epoch,
revision, acknowledgement, crash, and repair tests prevent stale or cross-projection hits.
Verified inline image bytes are stored once, as their recorded bytes, in immutable
`<projection>.assets/` members (WebP display renditions beside them are a disposable cache);
SQLite retains only relocatable `/api/assets/<digest>.<ext>` references and the raw ledger
remains lossless.
Each session now carries exactly one adapter-selected primary cwd and one optional project link
from bounded meta ingest. `workspace_obs` and timestamp-based stream reassignment no longer exist;
local checkout groups are resolved once in the ledgered meta batch; ordinary clones of one remote
stay distinct, linked worktrees converge, and nested working directories do not manufacture
projects. A source-scoped stream batch containing `SessionMeta` is invalid and
must fail closed at the store boundary.
The closed user-facing timeline and fixed semantic tool vocabulary are implemented across all
captured adapters. Native payload noise and unsupported tool fields remain ledger-only. Tool
fragments, evidence ranks, late usage, and complete replacement generations reconcile in RAM;
SQLite has no normalized-op staging, pending-merge, opener-copy, per-field stamp, or tool-fact
journal. Cold ingest writes one resolved tool row, live ingest updates only that resolved row, and
a lost accumulator is recovered by affected-scope ledger replay.
Canonical and search readiness are independently surfaced. The store hot tier,
subscription hub, localhost HTTP/WebSocket transport, backend-neutral protocol, and
generated TypeScript bindings are implemented. A feature-gated Tantivy prototype remains
benchmark-only pending judged relevance, product query weighting, storage acceptance, and
production lifecycle evidence. Consumer migrations and the two uncaptured roster agents
remain Phase 4/Phase 1 work.

**Stores and turns (0.1.12).** An enrollment record in format 2 names stores, each a set of
sources (an agent kind and a root) with filters by project and by session; the daemon runs one
engine per store under one transport, serves them through one hub by an owner rule, reloads the
record and deletes a store while it runs, rebuilds a store from its own ledger, and splits a
single-store index into the record's stores once, one way. A source with an `include` opens only
what its filters pick by name or by a bound database query, and verifies every picked file against
its name. A conversation is also read by turns (three routes and an opt-in socket view, from the
canonical rows as they are, no schema change), a turn's end is a canonical `turn_ended` notice
(Claude Code and Codex write it), and a stored member is served by byte range. The record's rules
are numbered in `docs/ARCHITECTURE.md` ("Stores"), and code cites them by number.

## Repo map

```
groundtruth/               LAYER 1 data only                           [Phase 1]
  <agent>/                 watch.toml, layout.toml, fixtures/, census/,
                           sources/, canonical groundtruth.json, and
                           generated groundtruth.html
tools/groundtruth/         LAYER 1 dev tools (stdlib Python): fixture farm,
                           mock model, census, schema merge, HTML render,
                           boundary/artifact checks
tools/ingest-bench/        local Electron cold-ingest profiler + read-only DB inspector
tools/r1-bench/            the R1 frozen-pair kit (snapshot check, digests, ranked suite)
tools/ui-bench/            on-screen readiness runs of the real app over a frozen snapshot
atlas/                     graded design intent (*.atlas); see "Atlas" below
crates/                    all Rust crates
  adapter-support/         permissive parser + replay-test primitives
  adapters/<agent>/        raw parsers using canonical ground truth as spec
  core/ capture/           LAYER 2 model, discovery, JSONL/SQLite capture, ledger, watch
  pipeline/ store/         LAYER 2 backfill/live/rebuild orchestration + projection/hot tier
  protocol/ server/        LAYER 3 wire contract + axum REST/WS runtime
  search/                  backend-neutral query/readiness seam + detached FTS5 worker
  rosettad/                discover, ingest, watch, serve, and atomic rebuild CLI
  search-bench/            frozen-input FTS percentile campaign harness
clients/                   TypeScript consumers                       [Phase 4]
  ts/                      generated protocol types + RosettaClient SDK
  room/                    @vibefield/rosetta-room — the History room as a package behind
                           injected ports (catalog, sessions, assets, host); it
                           dials nothing; ./fixtures renders it with no daemon
  app/                     agent-history app — the Electron host of the History
                           room (its reference host: the client, the bridge, the
                           keys); design source: protos/agent-history-proto; the
                           locked transcript record ships in clients/app/design/
```

## Conventions

- Raw serde types are **permissive**: every struct carries
  `#[serde(flatten)] unknown: BTreeMap<String, Value>`; non-empty `unknown` emits a
  drift fact. `deny_unknown_fields` is banned — agent releases must never break
  parsing.
- `normalize()` is pure: no IO, no clock, no randomness. IDs are deterministic
  (blake3 of stable inputs).
- Fixtures are the proof: never assert a schema fact without a fixture exercising
  it; never point tests at live home directories.
- Keep modules under ~1,000 lines — split before they grow (spaghetti had a
  14,102-line `projection.rs`).
- A new DB table and its named code consumer land in the same commit. In particular,
  `projection_state` / `search_dirty` do not land before the asynchronous search worker
  that consumes and acknowledges them.
- Every performance optimization commit cites a frozen before/after pair from the same
  permission-read-only checksummed source snapshot for cold-write work or the same ledger for
  replay work, plus one checksummed query suite, campaign ID, machine, and configuration, with
  logical counts and ranked-result digests equal. Estimates and
  unpaired organic runs do not authorize merge; if an artifact is deleted before the
  pair exists, rerun that side.
- Docs discipline: TWO living documents (`ARCHITECTURE.md`, `RESEARCH_PLAN.md`),
  updated in place. No RFC sprawl (spaghetti had 60+ RFCs contradicting each other).
- Edition 2024, workspace deps, `cargo fmt` + `clippy -D warnings` clean.
- `groundtruth/` is data-only. Rust belongs under `crates/`; repository tooling
  belongs under `tools/`.

## Atlas

`atlas/*.atlas` plus `@atlas` comment lines (every crate root, a few trait/enum/fn seams)
declare what code cannot say about itself: layer and domain placement, contracts, the two
hot-path flows, dependency rules, decisions. Project Atlas grades each statement against the
code. It is not a third living document: every rule and decision cites this file, `docs/` or
a package README with a checked `see "file#slug"`. Authoring guide: the `atlas` skill.

- A new crate, npm package or top-level directory is placed in a layer and a domain in the
  same change: a crate ends its root `//!` doc with a blank `//!` line, then
  `//! @atlas layer x · domain y`; anything else goes in `atlas/layers.atlas` and
  `atlas/domains.atlas`.
- Renaming or moving code updates every selector that names it, in `atlas/` and in other
  code's `@atlas` lines (brace forms like `crate:rosetta-{core, store}` hide from grep), and
  `check` then shows 0 DANGLING. An `@atlas` line travels with the code it sits on.
- Never weaken a rule to make it pass: fix the code. Widening an `only` list, adding an
  `except`, or changing what a rule or decision means is the user's call, even when `check`
  suggests it. `atlas/atlas.baseline.json` is written only by `atlas baseline`, never by hand.
- Check after changing crates, packages, modules, dependencies or `atlas/`, with
  `ATLAS=${ATLAS:-$HOME/Projects/project100/protos/project-atlas}`:
  `npm --prefix "$ATLAS" run -s atlas -- check "$PWD" --intent "$PWD/atlas"`. Exit 1 = a new
  error violation; DANGLING does not fail it but must be fixed. It runs `cargo doc`, a build;
  when builds are off-limits,
  `npx --prefix "$ATLAS" tsx "$ATLAS/packages/engine-intent/src/cli.ts" atlas crates clients`
  checks syntax only.

## Commands

- `cargo check` / `cargo test --workspace` / `cargo fmt --all` /
  `cargo clippy --all-targets -- -D warnings`
- Ground-truth pipeline: `python3 -m tools.groundtruth farm <agent>` (isolated runner
  required unless `--schemas-only`), `census`, `render`, and `check`.
- Python tool tests: `python3 -m unittest discover -s tools/groundtruth/tests`.
- Frozen FTS campaigns: `cargo run -p rosetta-search-bench -- help` (protocol and
  privacy rules in `crates/search-bench/README.md`).
- Ledger compaction (stop the daemon/app that owns the projection first):
  `rosettad ledger compact --db PATH [--ledger DIR] [--level N] [--long] [--force] [--dry-run] [--json]`.
- Ledger evidence (read-only; per-segment decoded digests plus an entry digest that ignores
  containers, segment boundaries, file ids and batch packing, split into source and meta
  digests because metadata carries discovery times, plus an order-insensitive `sourceSetDigest`
  (per-source content folded in path order), the equality gate for root-tree runtimes):
  `rosettad ledger verify --db PATH | --ledger DIR [--json]`.
