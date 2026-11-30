// What one arriving row makes again in History's reader, by identity rather
// than by time: the turns, the sittings, the planned sittings and the reading
// blocks that the row did not change come back as the objects made the time
// before, so one arrival derives the turn it joins and the sitting it lands in,
// not the document. And what comes back is what a fresh derivation makes: the
// same rows as new objects (nothing kept) give equal turns, sittings, plan and
// reading, arrival after arrival.
import assert from "node:assert/strict";
import { describe, it } from "node:test";

const { transcriptModel } = await import("../../room/src/components/transcript/document-model.ts");
const { activityCuts, activityPlan, activityPlanMemo } = await import("../../room/src/components/transcript/activity-plan.ts");
const { retainReadingIdentity } = await import("../../room/src/components/transcript/reading-identity.ts");
const { entry, inline, shell } = await import("./support/ledger-fixtures.mjs");

const NOW = Date.UTC(2026, 9, 2, 12);
const MINUTE = 60_000;
const START = NOW - 3 * 24 * 60 * MINUTE;
const SESSION = {
  id: "s1", native_session_id: "s1-native", runtime_id: "rt", project_id: "p", cwd: "/work",
  parent_session_id: null, delegation: null, root_session_id: "s1", role: "main", title: "Arriving",
  summary: null, started_at: START, updated_at: START, activity: { first_at: START, last_at: START },
  stream_state: "indexed",
};

/** A turn is a prompt, a reply, a run of five commands and a closing reply, one
 * second apart, with a twenty-minute pause before every fiftieth turn: the
 * document has sittings, as a working day does. */
function conversation(count) {
  const rows = [];
  let at = START;
  for (let turn = 0; rows.length < count; turn += 1) {
    if (turn > 0 && turn % 50 === 0) at += 20 * MINUTE;
    const group = { id: `g${turn}`, kind: "agent_cycle", derivation: "native" };
    const parts = [
      (ordinal) => prompt(ordinal, at, turn),
      (ordinal) => reply(ordinal, at, group, `Looking at step ${turn}.`),
      ...Array.from({ length: 5 }, (_, command) => (ordinal) => command_(ordinal, at, group, `make step-${turn}-${command}`)),
      (ordinal) => reply(ordinal, at, group, `Step ${turn} is done.`),
    ];
    for (const part of parts) {
      if (rows.length === count) break;
      const ordinal = rows.length + 1;
      rows.push(part(ordinal));
      at += 1000;
    }
  }
  return rows;
}
function prompt(ordinal, at, turn) {
  return entry({ type: "user", text: inline(`Step ${turn}: carry on.`), attachments: [] },
    { timeline_id: `r${ordinal}`, ordinal, at, group: { id: `u${ordinal}`, kind: "user_turn", derivation: "native" } });
}
function reply(ordinal, at, group, text) {
  return entry({ type: "agent", text: inline(text), attachments: [], citations: [] },
    { timeline_id: `r${ordinal}`, ordinal, at, group, model: "model-a" });
}
function command_(ordinal, at, group, text) {
  return shell(text, { timeline_id: `r${ordinal}`, ordinal, at, group });
}

/** The arrivals a live session sends: a command in the last turn, a reply, a
 * new prompt, and a prompt after a pause long enough to open a sitting. */
const ARRIVALS = [
  (last) => command_(last.ordinal + 1, last.at + 1000, last.group, `make arrival-${last.ordinal + 1}`),
  (last) => reply(last.ordinal + 1, last.at + 1000, last.group, "That one is done."),
  (last) => prompt(last.ordinal + 1, last.at + 1000, last.ordinal),
  (last) => command_(last.ordinal + 1, last.at + 1000, { id: `g-${last.ordinal}`, kind: "agent_cycle", derivation: "native" },
    "make after-the-prompt"),
  (last) => prompt(last.ordinal + 1, last.at + 30 * MINUTE, last.ordinal),
  (last) => reply(last.ordinal + 1, last.at + 1000, { id: `g-${last.ordinal}`, kind: "agent_cycle", derivation: "native" },
    "Back after the pause."),
];
const arrive = (rows, at) => [...rows, ARRIVALS[at % ARRIVALS.length](rows.at(-1))];

/** The reader's derivation, as the document makes it (`Document.tsx`), with a plan memo of its own. */
function derive(rows, memo, previous = []) {
  const cuts = activityCuts(rows, null, rows);
  const model = transcriptModel(rows, SESSION, null, NOW, { cutBefore: cuts.cutBefore });
  const options = { gaps: cuts.gaps, watermarkId: cuts.watermarkId, trailingGap: cuts.trailingGap, partial: false };
  const planned = activityPlan(model.plan, options, memo);
  return { model, planned, reading: retainReadingIdentity(previous, planned) };
}
const butLast = (list) => list.slice(0, -1);
/** The retained reading the whole way round: copies of the previous sittings and the plan's blocks as new objects,
 * so no sitting is handed back unread. */
const retainedAnew = (previous, planned) =>
  retainReadingIdentity(previous.map((entry) => ({ ...entry })), structuredClone(planned));
const blocksOf = (reading) => reading.map(({ renderKey, blocks }) => ({ renderKey, blocks }));

describe("one arriving row", () => {
  it("derives the turn it joins and the sitting it lands in, and hands every other back as it was", () => {
    const rows = conversation(1200);
    const memo = activityPlanMemo();
    const before = derive(rows, memo);
    const after = derive(arrive(rows, 0), memo, before.reading);
    assert.ok(before.model.sittings.length >= 3, "the conversation has sittings");
    assert.equal(after.model.turns.length, before.model.turns.length);
    butLast(after.model.turns).forEach((turn, index) =>
      assert.equal(turn, before.model.turns[index], `turn ${index} is the turn made before`));
    assert.notEqual(after.model.turns.at(-1), before.model.turns.at(-1), "the turn it joins is made again");
    butLast(after.model.sittings).forEach((sitting, index) =>
      assert.equal(sitting, before.model.sittings[index], `sitting ${index} is the sitting made before`));
    butLast(after.model.plan).forEach((entry, index) =>
      assert.equal(entry, before.model.plan[index], `planned sitting ${index} is the one made before`));
    butLast(after.planned).forEach((entry, index) =>
      assert.equal(entry, before.planned[index], `the blocks of sitting ${index} are the ones made before`));
    butLast(after.reading).forEach((entry, index) =>
      assert.equal(entry, before.reading[index], `reading sitting ${index} is the one retained before`));
    assert.notEqual(after.reading.at(-1), before.reading.at(-1), "the sitting it lands in is read again");
  });

  it("makes, arrival after arrival, what a fresh derivation of the same rows makes", () => {
    let rows = conversation(430);
    const memo = activityPlanMemo();
    let kept = derive(rows, memo);
    for (let at = 0; at < 18; at += 1) {
      rows = arrive(rows, at);
      const previous = kept.reading;
      kept = derive(rows, memo, previous);
      // The same rows as new objects: nothing made before is theirs.
      const fresh = derive(structuredClone(rows), activityPlanMemo());
      const label = `after arrival ${at + 1}`;
      assert.deepStrictEqual(kept.model.turns, fresh.model.turns, `${label}: the turns`);
      assert.deepStrictEqual(kept.model.sittings, fresh.model.sittings, `${label}: the sittings`);
      assert.deepStrictEqual(kept.model.days, fresh.model.days, `${label}: the days`);
      assert.deepStrictEqual(kept.model.plan, fresh.model.plan, `${label}: the plan`);
      assert.deepStrictEqual(new Map(kept.model.representatives), new Map(fresh.model.representatives),
        `${label}: the rows' representatives`);
      assert.deepStrictEqual(kept.planned, fresh.planned, `${label}: the blocks`);
      assert.deepStrictEqual(kept.reading.map(({ blocks }) => blocks), fresh.reading.map(({ blocks }) => blocks),
        `${label}: the reading`);
      assert.deepStrictEqual(blocksOf(kept.reading), blocksOf(retainedAnew(previous, kept.planned)),
        `${label}: the retained reading, keys and all`);
    }
    assert.ok(kept.model.sittings.length >= 3, "the arrivals opened a sitting");
  });

  it("makes what a fresh derivation makes through thoughts, finished ends, missing stretches and a live line", () => {
    // Each arrival is what the resumed folds must read again rather than keep: a thought with no stamp after it, a
    // turn that ends with nothing after it, a stretch missing before a drawn row and before a finished end, and the
    // live line landing on a finished end before a row arrives to carry it, and a thought that ends a turn with no
    // stamp after it (the next prompt has none) until a row arrives in the next turn.
    const group = (at) => ({ id: `m-${at}`, kind: "agent_cycle", derivation: "native" });
    const thought = (ordinal, at) => entry({ type: "thinking", text: inline("Weighing the next step.") },
      { timeline_id: `r${ordinal}`, ordinal, at, group: group(ordinal) });
    const finished = (ordinal, at) => entry({ type: "notice", notice: { type: "turn_ended", outcome: "finished", reason: null } },
      { timeline_id: `r${ordinal}`, ordinal, at, group: group(ordinal) });
    const MIXED = [
      (last) => thought(last.ordinal + 1, null),
      (last) => command_(last.ordinal + 1, (last.at ?? NOW) + 1000, group(last.ordinal), "make after-the-thought"),
      (last) => finished(last.ordinal + 1, last.at + 1000),
      (last) => finished(last.ordinal + 1, last.at + 1000),
      (last) => reply(last.ordinal + 1, last.at + 1000, group(last.ordinal), "Carried on."),
      (last) => command_(last.ordinal + 3, last.at + 1000, group(last.ordinal), "make past-a-gap"),
      (last) => finished(last.ordinal + 2, last.at + 1000),
      (last) => thought(last.ordinal + 1, last.at + 1000),
      (last) => prompt(last.ordinal + 1, last.at + 1000, last.ordinal),
      (last) => thought(last.ordinal + 1, null),
      (last) => finished(last.ordinal + 1, null),
      (last) => prompt(last.ordinal + 1, last.at + 30 * MINUTE, last.ordinal),
      (last) => reply(last.ordinal + 1, last.at + 1000, group(last.ordinal), "Back again."),
      (last) => thought(last.ordinal + 1, last.at + 1000),
      (last) => prompt(last.ordinal + 1, null, last.ordinal),
      (last) => command_(last.ordinal + 1, last.at + 1000, group(last.ordinal), "make after-an-unstamped-prompt"),
    ];
    const withLast = (rows) => rows.findLast((row) => row.at !== null);
    const cutsAt = (rows, watermark) => activityCuts(rows, watermark, rows);
    const deriveAt = (rows, watermark, memo, previous = []) => {
      const cuts = cutsAt(rows, watermark);
      const model = transcriptModel(rows, SESSION, null, NOW, { cutBefore: cuts.cutBefore });
      const options = { gaps: cuts.gaps, watermarkId: cuts.watermarkId, trailingGap: cuts.trailingGap, partial: false };
      const planned = activityPlan(model.plan, options, memo);
      return { cuts, model, planned, reading: retainReadingIdentity(previous, planned) };
    };
    let rows = conversation(430);
    const watermark = rows.at(-1).ordinal + 6;
    const memo = activityPlanMemo();
    let kept = deriveAt(rows, watermark, memo);
    for (let at = 0; at < MIXED.length * 2; at += 1) {
      const next = MIXED[at % MIXED.length]({ ...rows.at(-1), at: withLast(rows).at });
      rows = [...rows, next];
      kept = deriveAt(rows, watermark, memo, kept.reading);
      const fresh = deriveAt(structuredClone(rows), watermark, activityPlanMemo());
      const label = `after arrival ${at + 1}`;
      assert.deepStrictEqual(kept.cuts, fresh.cuts, `${label}: the cuts`);
      assert.deepStrictEqual(kept.model.turns, fresh.model.turns, `${label}: the turns`);
      assert.deepStrictEqual(kept.model.sittings, fresh.model.sittings, `${label}: the sittings`);
      assert.deepStrictEqual(kept.model.plan, fresh.model.plan, `${label}: the plan`);
      assert.deepStrictEqual(kept.planned, fresh.planned, `${label}: the blocks`);
      assert.deepStrictEqual(kept.reading.map(({ blocks }) => blocks), fresh.reading.map(({ blocks }) => blocks),
        `${label}: the reading`);
    }
    const last = deriveAt(rows, watermark, activityPlanMemo());
    assert.ok(last.cuts.gaps.size >= 2 && last.cuts.watermarkId !== null, "the arrivals cut the rows and drew the live line");
  });

  it("starts over when an earlier page lands above, and still makes what a fresh derivation makes", () => {
    const all = conversation(900);
    const memo = activityPlanMemo();
    const tail = all.slice(500);
    const first = derive(tail, memo);
    const landed = derive(all, memo, first.reading);
    const fresh = derive(structuredClone(all), activityPlanMemo());
    assert.deepStrictEqual(landed.model.plan, fresh.model.plan);
    assert.deepStrictEqual(landed.planned, fresh.planned);
    // The landing keeps the keys the reader already has (a run that grew upward is the same run), so the reading is
    // held to the retention made the whole way round, not to a document read for the first time.
    assert.deepStrictEqual(blocksOf(landed.reading), blocksOf(retainedAnew(first.reading, landed.planned)));
  });
});
