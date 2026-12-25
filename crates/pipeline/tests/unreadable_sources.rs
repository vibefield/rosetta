//! What a file nobody could read means for the sources and sessions that
//! depend on it: a transcript that continues another, a session known from a
//! sidecar, a session only its row tells of. `unreadable.rs` holds the rules
//! of the file itself, `unreadable_policy.rs` what waits for one while some
//! folders or sessions are left out.
#![cfg(unix)]

mod unread_world;

use rosetta_adapter_claude_code::ClaudeCodeAdapter;
use rosetta_adapter_codex::CodexAdapter;
use rosetta_adapter_grok::GrokAdapter;
use rosetta_core::rows::StreamState;
use rosetta_pipeline::{CwdExclusions, RebuildOptions, rebuild_runtime_with_options};
use rosetta_store::{Store, queries};
use unread_world::*;

/// A start that cannot read a transcript does not know what it continues.
/// Once the file opens, the conversation is planned again before anything is
/// read of it: every row stays, and no record is captured twice.
#[test]
fn a_continued_transcript_keeps_its_history_over_a_start_that_could_not_read_it() {
    for selected in [false, true] {
        let mut world = World::new(&CodexAdapter);
        let (_, child) = continued(&world);
        if selected {
            world.select(&[("child", &child)]);
        }
        world.ingest();
        assert_eq!(world.texts("child"), CONTINUED);
        assert_eq!(world.state("child"), Some(StreamState::Indexed));
        let ledgered = world.ledgered().len();

        if !lock(&child) {
            return;
        }
        let mut runner = world.runner(true, &Hints::default());
        world.catch_up(&mut runner);
        assert_eq!(world.texts("child"), CONTINUED);

        unlock(&child);
        for _ in 0..3 {
            world.tick(&mut runner);
            assert_eq!(world.texts("child"), CONTINUED, "selected={selected}");
        }
        assert_eq!(world.state("child"), Some(StreamState::Indexed));
        assert_eq!(world.ledgered().len(), ledgered, "selected={selected}");
    }
}

/// The file opens after the inventory met it shut and before its pass: the
/// pass captures nothing through the plan of a file nobody has read.
#[test]
fn a_file_that_opens_before_its_pass_waits_for_an_inventory() {
    let mut world = World::new(&CodexAdapter);
    let (_, child) = continued(&world);
    world.select(&[("child", &child)]);
    if !lock(&child) {
        return;
    }
    let mut runner = world.runner(true, &Hints::default());
    unlock(&child);
    world.catch_up(&mut runner);
    assert_eq!(world.texts("child"), CONTINUED);
    assert_eq!(world.state("child"), Some(StreamState::Indexed));
}

/// The same between the inventory of a resumed start and its catch-up: a plan
/// nobody has read is no proof against the replayed rows, whose cursor stays.
/// It takes no permissions away, so it runs as root too.
#[test]
fn a_resume_does_not_judge_replayed_rows_by_a_plan_nobody_has_read() {
    let mut world = World::new(&CodexAdapter);
    continued(&world);
    world.ingest();
    for unread in [true, false] {
        let mut store = Store::open_in_memory().unwrap();
        let replayed = rebuild_runtime_with_options(
            world.adapter,
            &world.runtime,
            &world.archive,
            &mut store,
            &world.instrument,
            RebuildOptions {
                restore_prefixes: true,
                ..RebuildOptions::default()
            },
        )
        .unwrap();
        let mut roster = world.roster.clone();
        for file in &mut roster {
            file.input = file.input.take().map(|input| match unread {
                true => input.into_unread(),
                false => input,
            });
        }
        let cursor = |store: &Store| {
            queries::cursor_state(store.conn(), &world.runtime.id, &rollout_path("child"))
                .unwrap()
                .unwrap()
                .checkpoint
        };
        let before = cursor(&store);
        replayed
            .restored_prefixes
            .bind(
                world.adapter,
                &world.runtime,
                &world.root,
                &roster,
                &mut store,
                &world.opts,
                &world.instrument,
            )
            .unwrap();
        // A plan that was read binds the cursor to its file.
        assert_eq!(cursor(&store) == before, unread);
    }
}

/// The base of a conversation is shut at the start and opens later: seen by
/// a poll or by a hint, chosen by the state database or not, and under a
/// selection that takes in the conversation and never its base.
#[test]
fn a_conversation_is_composed_once_the_base_it_continues_opens() {
    for by_hint in [false, true] {
        for how in ["found", "selected", "taken in"] {
            let mut world = World::new(&CodexAdapter);
            let (base, child) = continued(&world);
            match how {
                "selected" => world.select(&[("child", &child), ("base", &base)]),
                "taken in" => world.opts.selections = Some(taking_in(&world, "child")),
                _ => {}
            }
            if !lock(&base) {
                return;
            }
            let hints = Hints::default();
            let mut runner = world.runner(!by_hint, &hints);
            world.catch_up(&mut runner);
            assert!(world.texts("child").is_empty());
            assert_ne!(world.state("child"), Some(StreamState::Indexed), "{how}");
            let said = runner.take_unreadable();
            assert!(said.len() <= 1, "{said:?}");

            unlock(&base);
            hints.0.lock().unwrap().push_back(rollout_path("base"));
            world.tick(&mut runner);
            let case = format!("{how} by_hint={by_hint}");
            assert_eq!(world.texts("child"), CONTINUED, "{case}");
            assert_eq!(world.state("child"), Some(StreamState::Indexed), "{case}");
            let own = if how == "taken in" {
                None
            } else {
                Some(StreamState::Indexed)
            };
            assert_eq!(world.state("base"), own, "{case}");
        }
    }
}

/// Two rollouts of one thread are two branches, and the state database says
/// which one stands. While neither it nor the other branch can be read, the
/// branch that can is not taken for the thread: nothing of it is shown, and
/// it does not take the place of what is.
#[test]
fn a_branch_nobody_could_read_leaves_its_thread_undecided() {
    for known in [false, true] {
        let mut world = World::new(&CodexAdapter);
        let branch = |name: &str, text: &str| {
            let words = [header("t", "/w/app", None, None), message(1, text)].concat();
            world.write(&rollout_path(name), &words)
        };
        branch("t", "discarded");
        let selected = branch("t_b2", "selected");
        world.select(&[("t", &selected)]);
        let shown: &[&str] = if known {
            world.ingest();
            &["selected"]
        } else {
            &[]
        };
        let db = world.root.join("state_5.sqlite");
        if !lock(&selected) || !lock(&db) {
            return;
        }
        for start in 0..2 {
            let mut runner = world.runner(true, &Hints::default());
            world.catch_up(&mut runner);
            world.tick(&mut runner);
            assert_eq!(world.texts("t"), shown, "known={known} start {start}");
            assert_eq!(world.state("t"), Some(StreamState::Streaming));
        }
        assert!(!world.ledger_says("discarded"));
        unlock(&db);
        unlock(&selected);
        let mut runner = world.runner(true, &Hints::default());
        world.catch_up(&mut runner);
        assert_eq!(world.texts("t"), ["selected"], "known={known}");
        assert_eq!(world.state("t"), Some(StreamState::Indexed));
    }
}

/// Nor is the branch that is left, where the one that was read is deleted:
/// the rows are all that remains of it, and while the state database is shut
/// nothing says that another took its place. A thread nobody has read has
/// nothing to lose.
#[test]
fn a_branch_that_is_left_replaces_nothing_while_the_state_database_is_shut() {
    for known in [false, true] {
        let mut world = World::new(&CodexAdapter);
        let branch = |name: &str, text: &str| {
            let words = [header("t", "/w/app", None, None), message(1, text)].concat();
            world.write(&rollout_path(name), &words)
        };
        let left = branch("t", "left");
        let selected = branch("t_b2", "selected");
        world.select(&[("t", &selected)]);
        if known {
            world.ingest();
        }
        std::fs::remove_file(&selected).unwrap();
        if !lock(&world.root.join("state_5.sqlite")) {
            return;
        }
        let (shown, state) = if known {
            ("selected", StreamState::Streaming)
        } else {
            ("left", StreamState::Indexed)
        };
        for start in 0..2 {
            let mut runner = world.runner(true, &Hints::default());
            world.catch_up(&mut runner);
            append(&left, &message(2 + start, "more"));
            world.tick(&mut runner);
            assert_eq!(world.texts("t")[0], shown, "known={known} start {start}");
            assert_eq!(world.state("t"), Some(state), "known={known} start {start}");
        }
        assert_eq!(world.ledger_says("more"), !known);
    }
}

/// The rollout that was read is still the thread's while the state database
/// is shut, whatever became of it: the agent wrote on, compressed it, or
/// archived it. The same where a replay of the ledger put its rows there.
#[test]
fn the_rollout_that_was_read_goes_on_while_the_state_database_is_shut() {
    for became in ["longer", "compressed", "archived", "replayed"] {
        let mut world = World::new(&CodexAdapter);
        let mut words = [header("t", "/w/app", None, None), message(1, "first")].concat();
        let path = world.write(&rollout_path("t"), &words);
        world.select(&[("t", &path)]);
        world.ingest();
        if became == "replayed" {
            let mut replayed = Store::open_in_memory().unwrap();
            rebuild_runtime_with_options(
                world.adapter,
                &world.runtime,
                &world.archive,
                &mut replayed,
                &world.instrument,
                RebuildOptions::default(),
            )
            .unwrap();
            world.store = replayed;
        }
        words.extend(message(2, "second"));
        std::fs::remove_file(&path).unwrap();
        let archived = rollout_path("t").replace("sessions/2026/11/01", "archived_sessions");
        match became {
            "longer" | "replayed" => world.write(&rollout_path("t"), &words),
            "archived" => world.write(&archived, &words),
            _ => {
                let packed = zstd::encode_all(&words[..], 1).unwrap();
                world.write(&format!("{}.zst", rollout_path("t")), &packed)
            }
        };
        if !lock(&world.root.join("state_5.sqlite")) {
            return;
        }
        world.ingest();
        assert_eq!(world.texts("t"), ["first", "second"], "{became}");
        assert_eq!(world.state("t"), Some(StreamState::Indexed), "{became}");
    }
}

/// `child` continues a rollout of a thread that has moved on to another
/// branch, so no source of the roster is read from it, though the thread may
/// still go by its path. Once it opens, a poll or a hint brings the child
/// back all the same.
#[test]
fn a_continued_rollout_that_no_thread_shows_is_read_once_it_opens() {
    for (known, polls) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut world = World::new(&CodexAdapter);
        let (base, child) = continued(&world);
        let words = [header("base", "/w/app", None, None), message(1, "moved on")].concat();
        let moved_on = world.write(&rollout_path("base_b2"), &words);
        world.select(&[("base", &moved_on), ("child", &child)]);
        if known {
            world.ingest();
            assert_eq!(world.texts("child"), CONTINUED);
        }
        if !lock(&base) {
            return;
        }
        let hints = Hints::default();
        let mut runner = world.runner(polls, &hints);
        world.catch_up(&mut runner);
        append(&child, &message(5, "while shut"));
        world.tick(&mut runner);
        assert_eq!(world.texts("base"), ["moved on"]);
        assert_eq!(world.texts("child").len(), if known { 3 } else { 0 });
        assert_eq!(world.state("child"), Some(StreamState::Streaming));

        unlock(&base);
        if !polls {
            hints.0.lock().unwrap().push_back(rollout_path("base"));
        }
        for _ in 0..2 {
            world.tick(&mut runner);
        }
        let texts = world.texts("child");
        assert_eq!(texts[..3], CONTINUED, "known={known} polls={polls}");
        assert_eq!(texts[3..], ["while shut"], "known={known} polls={polls}");
        assert_eq!(world.state("child"), Some(StreamState::Indexed));
        assert_eq!(world.texts("base"), ["moved on"]);
        let settled = runner.report().admissions;
        for _ in 0..3 {
            world.tick(&mut runner);
        }
        assert_eq!(runner.report().admissions, settled);
    }
}

/// A branch that no session shows or continues costs one inventory when it
/// opens, which finds no use for it, and none after that.
#[test]
fn a_branch_nobody_uses_is_forgotten_once_it_opens() {
    let mut world = World::new(&CodexAdapter);
    let branch = |name: &str| {
        let words = [header("t", "/w/app", None, None), message(1, name)].concat();
        world.write(&rollout_path(name), &words)
    };
    let left = branch("t");
    let selected = branch("t_b2");
    world.select(&[("t", &selected)]);
    if !lock(&left) {
        return;
    }
    let mut runner = world.runner(true, &Hints::default());
    world.catch_up(&mut runner);
    world.tick(&mut runner);
    let before = runner.report().admissions;
    unlock(&left);
    for _ in 0..50 {
        world.tick(&mut runner);
    }
    assert_eq!(runner.report().admissions, before + 1);
    assert_eq!(world.texts("t"), ["t_b2"]);
    assert_eq!(world.state("t"), Some(StreamState::Indexed));
}

/// A folder in the place of a thread's first rollout is no file to a walk, so
/// the inventory taken meanwhile says nothing of it. The rollout is put back
/// and nothing says so but the poll that finds it.
#[test]
fn a_rollout_that_a_folder_stood_for_is_read_once_it_is_back() {
    let mut world = World::new(&CodexAdapter);
    world.opts.exclude_cwds = CwdExclusions::new(["/w/elsewhere".to_owned()]).unwrap();
    let words = [header("t", "/w/app", None, None), message(1, "first")].concat();
    let first = world.write(&rollout_path("t"), &words);
    let next = [
        header("t", "/w/app", None, Some(("t", 2, words.len()))),
        message(3, "second"),
    ];
    let next = world.write(&rollout_path("t_b2"), &next.concat());
    world.select(&[("t", &next)]);
    world.ingest();
    let mut runner = world.runner(true, &Hints::default());
    world.catch_up(&mut runner);
    std::fs::remove_file(&first).unwrap();
    std::fs::create_dir(&first).unwrap();
    append(&next, &message(4, "meanwhile"));
    for _ in 0..5 {
        world.tick(&mut runner);
    }
    assert_eq!(world.texts("t"), ["first", "second"]);
    // As long as the folder stands there is nothing to take stock of.
    let before = runner.report().admissions;
    for _ in 0..45 {
        world.tick(&mut runner);
    }
    assert_eq!(runner.report().admissions, before);

    std::fs::remove_dir(&first).unwrap();
    world.write(&rollout_path("t"), &words);
    let before = (runner.report().admissions, runner.report().stream.files);
    for _ in 0..30 {
        world.tick(&mut runner);
    }
    assert_eq!(world.texts("t"), ["first", "second", "meanwhile"]);
    assert_eq!(world.state("t"), Some(StreamState::Indexed));
    let report = runner.report();
    assert_eq!(report.admissions, before.0 + 1);
    assert!(
        report.stream.files <= before.1 + 2,
        "{}",
        report.stream.files
    );
}

/// `fork` continues the head of `base` and reads no more of it. A pass of the
/// fork is no sign that the rest of the base can be read, and none that
/// brings back the conversation that waits for it.
#[test]
fn a_fork_that_is_written_does_not_end_the_wait_for_its_base() {
    let mut world = World::new(&CodexAdapter);
    world.opts.exclude_cwds = CwdExclusions::new(["/w/elsewhere".to_owned()]).unwrap();
    let head = [header("base", "/w/app", None, None), message(1, "head")].concat();
    let cut = Some(("base", 2, head.len()));
    let base = world.write(
        &rollout_path("base"),
        &[head, message(2, "goes on")].concat(),
    );
    let fork = [header("fork", "/w/app", None, cut), message(3, "forked")].concat();
    let fork = world.write(&rollout_path("fork"), &fork);
    world.ingest();
    let hints = Hints::default();
    let mut runner = world.runner(true, &hints);
    world.catch_up(&mut runner);
    append(&base, &message(3, "while shut"));
    if !lock(&base) {
        return;
    }
    for _ in 0..3 {
        world.tick(&mut runner);
    }
    assert_eq!(world.state("base"), Some(StreamState::Streaming));

    unlock(&base);
    append(&fork, &message(4, "more"));
    hints.0.lock().unwrap().push_back(rollout_path("fork"));
    let before = runner.report().admissions;
    for _ in 0..5 {
        world.tick(&mut runner);
    }
    assert_eq!(world.texts("fork"), ["head", "forked", "more"]);
    assert_eq!(world.texts("base"), ["head", "goes on", "while shut"]);
    assert_eq!(world.state("base"), Some(StreamState::Indexed));
    assert_eq!(runner.report().admissions, before + 1);
}

/// The two forms of one rollout are no branches: where the compressed one is
/// shut, the plain one beside it is the thread's.
#[test]
fn a_rollout_is_read_beside_its_own_compressed_form_that_is_shut() {
    let mut world = World::new(&CodexAdapter);
    let words = [header("t", "/w/app", None, None), message(1, "first")].concat();
    world.write(&rollout_path("t"), &words);
    let packed = zstd::encode_all(&words[..], 1).unwrap();
    if !lock(&world.write(&format!("{}.zst", rollout_path("t")), &packed)) {
        return;
    }
    world.ingest();
    assert_eq!(world.texts("t"), ["first"]);
    assert_eq!(world.state("t"), Some(StreamState::Indexed));
}

/// A conversation known from its summary alone has not been read: it is held
/// `Streaming` while its transcript is shut, and is read once that opens.
#[test]
fn a_session_known_from_its_sidecar_is_not_indexed_without_its_transcript() {
    let mut world = World::new(&GrokAdapter);
    let [transcript, _] = grok(&world);
    if !lock(&transcript) {
        return;
    }
    let meta = world.ingest();
    assert_eq!(meta.files_unreadable, 1);
    assert_eq!(world.state(GROK_SESSION), Some(StreamState::Streaming));
    assert!(world.texts(GROK_SESSION).is_empty());

    let mut runner = world.runner(true, &Hints::default());
    world.catch_up(&mut runner);
    assert_eq!(world.state(GROK_SESSION), Some(StreamState::Streaming));
    unlock(&transcript);
    world.tick(&mut runner);
    assert_eq!(world.state(GROK_SESSION), Some(StreamState::Indexed));
    assert!(!world.texts(GROK_SESSION).is_empty());
}

/// A sound state database SQLite cannot read, because it would have to write
/// in a folder that is not this user's, costs the runtime that database.
#[test]
fn a_database_in_a_folder_that_cannot_be_written_costs_only_itself() {
    let mut world = World::new(&CodexAdapter);
    let path = world.write(
        &rollout_path("open"),
        &[header("open", "/w/app", None, None), message(1, "words")].concat(),
    );
    world.select(&[("open", &path)]);
    let db = rusqlite::Connection::open(world.root.join("state_5.sqlite")).unwrap();
    db.pragma_update(None, "journal_mode", "WAL").unwrap();
    drop(db);
    set_mode(&world.root, 0o555);
    let refuses = std::fs::File::create(world.root.join("probe")).is_err();
    if refuses {
        let meta = world.ingest();
        assert_eq!(meta.files_unreadable, 1);
        let said = meta.unreadable[0].to_string();
        assert!(said.contains("state_5.sqlite"), "{said}");
        assert!(said.contains("its folder refuses"), "{said}");
        assert_eq!(world.texts("open"), ["words"]);
    } else {
        eprintln!("skipped: this process writes a folder of mode 555 (it runs as root)");
    }
    set_mode(&world.root, 0o755);
}

/// Whoever deletes a transcript that could not be read has said that there is
/// nothing to wait for: its conversation is as it would be had the file never
/// been there, in the running daemon and at the next start.
#[test]
fn a_shut_transcript_that_is_deleted_is_not_waited_for() {
    for restart in [false, true] {
        let mut world = World::new(&GrokAdapter);
        let [transcript, _] = grok(&world);
        if !lock(&transcript) {
            return;
        }
        world.ingest();
        let mut runner = world.runner(true, &Hints::default());
        world.catch_up(&mut runner);
        assert_eq!(world.state(GROK_SESSION), Some(StreamState::Streaming));
        std::fs::remove_file(&transcript).unwrap();
        if restart {
            runner = world.runner(true, &Hints::default());
            world.catch_up(&mut runner);
        } else {
            world.tick(&mut runner);
        }
        let state = world.state(GROK_SESSION);
        assert_eq!(state, Some(StreamState::Indexed), "restart={restart}");
    }
}

/// A build that stopped after its metadata has a row of the conversation and
/// nothing of its words. The start that finishes it and finds the transcript
/// shut says that it is not read, as for one it knows from another file.
#[test]
fn a_replayed_row_whose_transcript_is_shut_is_held_streaming() {
    let mut world = World::new(&CodexAdapter);
    let words = [header("open", "/w/app", None, None), message(1, "words")].concat();
    let path = world.write(&rollout_path("open"), &words);
    world.skim();
    assert_eq!(world.state("open"), Some(StreamState::Pending));
    if !lock(&path) {
        return;
    }
    world.ingest();
    assert_eq!(world.state("open"), Some(StreamState::Streaming));
    unlock(&path);
    world.ingest();
    assert_eq!(world.state("open"), Some(StreamState::Indexed));
    assert_eq!(world.texts("open"), ["words"]);
}

/// A transcript is what was read of it, whatever its name says. A fork's own
/// part of a subagent has the name of its origin's: shut after it was read,
/// it keeps its rows and its conversation, when everything is ingested again
/// and when an inventory of a running daemon comes for another file.
#[test]
fn a_transcript_that_was_read_stays_with_its_conversation_while_it_is_shut() {
    let words = ["origin agent", "fork agent"];
    for running in [false, true] {
        let mut world = World::new(&ClaudeCodeAdapter);
        let part = forked(&world);
        world.ingest();
        assert_eq!(world.texts(OWN_PART), words);
        let mut runner = world.runner(true, &Hints::default());
        world.catch_up(&mut runner);
        if !lock(&part) {
            return;
        }
        if running {
            let other = claude("other", None, 20, "/w/app", "other words");
            world.write("projects/-w-app/other.jsonl", &other);
            world.tick(&mut runner);
            world.tick(&mut runner);
            assert_eq!(world.texts("other"), ["other words"]);
        } else {
            world.ingest();
        }
        assert_eq!(world.texts(OWN_PART), words, "running={running}");
        for native in [OWN_PART, "a1"] {
            let state = world.state(native);
            assert_eq!(state, Some(StreamState::Indexed), "running={running}");
        }
    }
}

/// While nobody has read a transcript, the conversation its name gives waits
/// for it. Once an inventory can read it and finds another conversation's, or
/// nothing yet, there is nothing left to wait for, now and after a restart.
#[test]
fn a_transcript_that_opens_and_is_not_what_its_name_says_is_not_waited_for() {
    for holds in ["another's words", "nothing", "half a record"] {
        let mut world = World::new(&ClaudeCodeAdapter);
        let part = forked(&world);
        if !lock(&part) {
            return;
        }
        world.ingest();
        assert_eq!(world.state("a1"), Some(StreamState::Streaming), "{holds}");
        let mut runner = world.runner(true, &Hints::default());
        world.catch_up(&mut runner);
        assert_eq!(world.state("a1"), Some(StreamState::Streaming), "{holds}");

        unlock(&part);
        match holds {
            "nothing" => std::fs::write(&part, b"").unwrap(),
            "half a record" => std::fs::write(&part, b"{\"type\":\"us").unwrap(),
            _ => {}
        }
        for start in ["same", "next"] {
            for _ in 0..3 {
                world.tick(&mut runner);
            }
            let state = world.state("a1");
            assert_eq!(state, Some(StreamState::Indexed), "{holds}, {start} start");
            assert_eq!(world.texts("a1"), ["origin agent"], "{holds}");
            runner = world.runner(true, &Hints::default());
            world.catch_up(&mut runner);
        }
        let own = world.texts(OWN_PART).len();
        assert_eq!(own, if holds == "another's words" { 2 } else { 0 });
    }
}

/// The log beside a shut database is no news of it: its agent may go on
/// writing there, and no poll takes an inventory for that.
#[test]
fn the_log_of_a_shut_database_asks_for_nothing() {
    let mut world = World::new(&CodexAdapter);
    let words = [header("open", "/w/app", None, None), message(1, "first")].concat();
    let path = world.write(&rollout_path("open"), &words);
    world.select(&[("open", &path)]);
    let db = world.root.join("state_5.sqlite");
    let agent = rusqlite::Connection::open(&db).unwrap();
    agent.pragma_update(None, "journal_mode", "WAL").unwrap();
    agent.execute_batch("CREATE TABLE log (n)").unwrap();
    world.ingest();
    if !lock(&db) {
        return;
    }
    let mut runner = world.runner(true, &Hints::default());
    world.catch_up(&mut runner);
    world.tick(&mut runner);
    let before = runner.report().admissions;
    for n in 0..5 {
        agent.execute("INSERT INTO log VALUES (?1)", [n]).unwrap();
        world.tick(&mut runner);
    }
    assert_eq!(runner.report().admissions, before);
    unlock(&db);
    world.tick(&mut runner);
    assert_eq!(runner.report().admissions, before + 1);
}
