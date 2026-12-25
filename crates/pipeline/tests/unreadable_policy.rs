//! What an unreadable file means where a store leaves some folders or
//! sessions out: whose a session is decides whether it may be captured, and
//! the file may be the one that says so.
#![cfg(unix)]

mod unread_world;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rosetta_adapter_claude_code::ClaudeCodeAdapter;
use rosetta_adapter_codex::CodexAdapter;
use rosetta_adapter_copilot::CopilotAdapter;
use rosetta_adapter_grok::GrokAdapter;
use rosetta_adapter_kimi_code::KimiCodeAdapter;
use rosetta_core::rows::StreamState;
use rosetta_pipeline::{
    CwdExclusions, EffectiveSelection, FilterSet, IngestOptions, Selections, SourceFilters,
};
use serde_json::json;
use unread_world::*;

fn leaving_out(world: &World, folder: &str) -> Arc<Selections> {
    let exclude = FilterSet {
        projects: CwdExclusions::new([folder.to_owned()]).unwrap(),
        sessions: Default::default(),
    };
    selecting(
        world,
        SourceFilters {
            include: None,
            exclude,
        },
    )
}

/// Every way a store can be read in part that leaves `native`, of the folder
/// `/w/app` or Grok's, selected; and none.
fn in_part(world: &World, native: &str) -> [(&'static str, IngestOptions); 4] {
    let elsewhere = || CwdExclusions::new(["/w/elsewhere".to_owned()]).unwrap();
    let opts = &world.opts;
    [
        ("no policy", opts.clone()),
        (
            "a folder left out",
            IngestOptions {
                exclude_cwds: elsewhere(),
                ..opts.clone()
            },
        ),
        (
            "a selection leaves a folder out",
            IngestOptions {
                selections: Some(leaving_out(world, "/w/elsewhere")),
                ..opts.clone()
            },
        ),
        (
            "a selection takes the session in",
            IngestOptions {
                selections: Some(taking_in(world, native)),
                ..opts.clone()
            },
        ),
    ]
}

/// Leaving a folder out is about the raw ledger too, and what is captured
/// there cannot be taken back. While the file that tells a conversation's
/// folder is shut, neither it nor a child of it is captured, and the pass
/// says so. A conversation whose folder is known is read as ever.
#[test]
fn a_session_whose_folder_a_shut_file_tells_waits_while_folders_are_left_out() {
    for by_selection in [false, true] {
        for folder in ["/w/client", "/w/other"] {
            let mut world = World::new(&CodexAdapter);
            if by_selection {
                world.opts.selections = Some(leaving_out(&world, "/w/client"));
            } else {
                world.opts.exclude_cwds = CwdExclusions::new(["/w/client".to_owned()]).unwrap();
            }
            let write = |thread: &str, cwd: &str, parent| {
                let words = [
                    header(thread, cwd, parent, None),
                    message(1, &format!("{thread} words")),
                ]
                .concat();
                world.write(&rollout_path(thread), &words)
            };
            let parent = write("parent", folder, None);
            write("child", "", Some("parent"));
            write("open", "/w/app", None);
            if !lock(&parent) {
                return;
            }
            let meta = world.ingest();
            assert_eq!(world.texts("open"), ["open words"]);
            assert!(!world.ledger_says("child words"));
            assert_eq!(world.state("child"), None);
            assert_eq!(meta.sessions_in_doubt, 2);
            assert_eq!(meta.selection_notes("codex").len(), 1);

            let mut runner = world.runner(true, &Hints::default());
            world.catch_up(&mut runner);
            assert!(!world.ledger_says("child words"));
            unlock(&parent);
            world.tick(&mut runner);
            let allowed = folder == "/w/other";
            let case = format!("by_selection={by_selection} {folder}");
            assert_eq!(world.ledger_says("child words"), allowed, "{case}");
            assert_eq!(world.ledger_says("parent words"), allowed, "{case}");
        }
    }
}

/// The same for the conversation itself, whose folder only its summary has.
#[test]
fn a_transcript_waits_for_the_sidecar_that_tells_its_folder() {
    let mut world = World::new(&GrokAdapter);
    let [_, summary] = grok(&world);
    world.opts.exclude_cwds = CwdExclusions::new(["/private/tmp".to_owned()]).unwrap();
    if !lock(&summary) {
        return;
    }
    assert_eq!(world.ingest().sessions_in_doubt, 1);
    assert!(world.ledgered().is_empty());
    // With no folder left out, its words are shown all the same.
    world.opts.exclude_cwds = CwdExclusions::default();
    world.ingest();
    assert_eq!(world.state(GROK_SESSION), Some(StreamState::Indexed));
    assert!(!world.texts(GROK_SESSION).is_empty());
}

/// What a store leaves out changes nothing for a conversation it keeps: while
/// its transcript is shut it is `Streaming`, at the first start, in a running
/// daemon and after a restart.
#[test]
fn a_shut_transcript_is_not_read_whatever_the_store_leaves_out() {
    for policy in 0..4 {
        let mut world = World::new(&GrokAdapter);
        let [transcript, _] = grok(&world);
        let case;
        (case, world.opts) = in_part(&world, GROK_SESSION)[policy].clone();
        if !lock(&transcript) {
            return;
        }
        world.ingest();
        assert_eq!(
            world.state(GROK_SESSION),
            Some(StreamState::Streaming),
            "{case}"
        );
        for start in ["first", "second"] {
            let mut runner = world.runner(true, &Hints::default());
            world.catch_up(&mut runner);
            world.tick(&mut runner);
            let state = world.state(GROK_SESSION);
            assert_eq!(state, Some(StreamState::Streaming), "{case}, {start} start");
        }
        unlock(&transcript);
        let mut runner = world.runner(true, &Hints::default());
        world.catch_up(&mut runner);
        assert_eq!(
            world.state(GROK_SESSION),
            Some(StreamState::Indexed),
            "{case}"
        );
        assert!(!world.texts(GROK_SESSION).is_empty(), "{case}");
    }
}

/// The same for one that grows and is shut under a running daemon: what was
/// read stays, and it is no longer said to be all.
#[test]
fn a_transcript_shut_under_a_running_daemon_is_no_longer_whole() {
    for policy in 0..4 {
        let mut world = World::new(&CodexAdapter);
        let words = [header("open", "/w/app", None, None), message(1, "first")].concat();
        let path = world.write(&rollout_path("open"), &words);
        let case;
        (case, world.opts) = in_part(&world, "open")[policy].clone();
        world.ingest();
        let hints = Hints::default();
        let mut runner = world.runner(true, &hints);
        world.catch_up(&mut runner);
        assert_eq!(world.state("open"), Some(StreamState::Indexed), "{case}");

        append(&path, &message(2, "second"));
        if !lock(&path) {
            return;
        }
        hints.0.lock().unwrap().push_back(rollout_path("open"));
        for _ in 0..3 {
            world.tick(&mut runner);
            assert_eq!(world.state("open"), Some(StreamState::Streaming), "{case}");
            assert_eq!(world.texts("open"), ["first"], "{case}");
        }
        unlock(&path);
        world.tick(&mut runner);
        assert_eq!(world.state("open"), Some(StreamState::Indexed), "{case}");
        assert_eq!(world.texts("open"), ["first", "second"], "{case}");
        assert_eq!(world.ledgered().len(), 3, "{case}");
    }
}

/// What continues a transcript waits for it, and moves nothing itself when
/// it opens: the hint that says so nominates both, whatever the store leaves
/// out, with no poll to make up for it. (A store that takes in the child alone
/// has no roster entry of the base, open or shut, and hears of it by a poll.)
#[test]
fn a_hint_of_the_base_that_opens_reads_what_continues_it() {
    for policy in 0..3 {
        let mut world = World::new(&CodexAdapter);
        let (base, _) = continued(&world);
        let case;
        (case, world.opts) = in_part(&world, "child")[policy].clone();
        let words = std::fs::read(&base).unwrap();
        let half = header("base", "/w/app", None, None).len();
        std::fs::write(&base, &words[..half]).unwrap();
        let hints = Hints::default();
        let mut runner = world.runner(false, &hints);
        world.catch_up(&mut runner);
        assert!(world.texts("child").is_empty(), "{case}");

        append(&base, &words[half..]);
        if !lock(&base) {
            return;
        }
        hints.0.lock().unwrap().push_back(rollout_path("base"));
        world.tick(&mut runner);
        unlock(&base);
        hints.0.lock().unwrap().push_back(rollout_path("base"));
        world.tick(&mut runner);
        assert_eq!(world.texts("child"), CONTINUED, "{case}");
        assert_eq!(world.state("child"), Some(StreamState::Indexed), "{case}");
    }
}

/// A child that names its parent nowhere but in the state database, in a
/// folder of its own that nobody left out.
fn spawned(world: &World, parent_folder: &str) -> PathBuf {
    for (thread, folder) in [
        ("parent", parent_folder),
        ("child", "/w/app"),
        ("other", "/w/app"),
    ] {
        let words = [
            header(thread, folder, None, None),
            message(1, &format!("{thread} words")),
        ];
        world.write(&rollout_path(thread), &words.concat());
    }
    let path = world.root.join("state_5.sqlite");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE threads (id TEXT PRIMARY KEY, cwd TEXT, created_at INTEGER, source TEXT);",
    )
    .unwrap();
    let spawn = json!({"subagent": {"thread_spawn": {"parent_thread_id": "parent"}}});
    db.execute(
        "INSERT INTO threads VALUES ('child', '/w/app', 1, ?1)",
        [spawn.to_string()],
    )
    .unwrap();
    path
}

/// Whoever leaves a conversation out leaves its children out. While the
/// database that alone ties a child to it is shut, no conversation it could
/// speak for is captured, however the parent was left out: by its folder, by
/// its id, or by another store that takes it in.
#[test]
fn a_child_of_a_conversation_left_out_waits_for_the_file_that_says_so() {
    let only_parent = || FilterSet {
        projects: CwdExclusions::default(),
        sessions: ["parent".to_owned()].into_iter().collect(),
    };
    for how in ["folder", "id", "another store"] {
        let mut world = World::new(&CodexAdapter);
        let db = spawned(&world, "/w/client");
        match how {
            "folder" => {
                world.opts.exclude_cwds = CwdExclusions::new(["/w/client".to_owned()]).unwrap();
            }
            "id" => {
                let exclude = only_parent();
                let include = None;
                world.opts.selections = Some(selecting(&world, SourceFilters { include, exclude }));
            }
            _ => {
                let earlier = SourceFilters {
                    include: Some(only_parent()),
                    exclude: FilterSet::default(),
                };
                let selection = EffectiveSelection {
                    shadowed_by: vec![earlier],
                    ..EffectiveSelection::default()
                };
                let selections = [(world.runtime.id.clone(), Arc::new(selection))];
                world.opts.selections = Some(Arc::new(selections.into_iter().collect()));
            }
        }
        if !lock(&db) {
            return;
        }
        let meta = world.ingest();
        assert_eq!(meta.sessions_in_doubt, 2, "{how}");
        assert_eq!(meta.selection_notes("codex").len(), 1, "{how}");
        let mut runner = world.runner(true, &Hints::default());
        world.catch_up(&mut runner);
        world.tick(&mut runner);
        assert!(world.ledgered().is_empty(), "{how}");

        unlock(&db);
        world.tick(&mut runner);
        assert_eq!(world.texts("other"), ["other words"], "{how}");
        for left_out in ["parent", "child"] {
            assert_eq!(world.state(left_out), None, "{how}");
            assert!(!world.ledger_says(&format!("{left_out} words")), "{how}");
        }
    }
}

/// Nothing was left out when a conversation was first read, and the file that
/// tells its folder was shut, so its row has none. Once that folder is left
/// out, the first tail of a start must not take its new words before an
/// inventory has read the folder.
#[test]
fn a_conversation_with_no_recorded_folder_is_not_tailed_before_an_inventory() {
    for left_out in [false, true] {
        let mut world = World::new(&GrokAdapter);
        let [transcript, summary] = grok(&world);
        if !lock(&summary) {
            return;
        }
        world.ingest();
        assert_eq!(world.state(GROK_SESSION), Some(StreamState::Indexed));
        unlock(&summary);
        if left_out {
            world.opts.exclude_cwds = CwdExclusions::new(["/private/tmp".to_owned()]).unwrap();
        }
        let before = world.ledgered().len();
        let words = std::fs::read(&transcript).unwrap();
        let last = words[..words.len() - 1]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .unwrap();
        append(&transcript, &words[last + 1..]);
        world.first_tail();
        assert_eq!(world.ledgered().len() > before, !left_out);
    }
}

/// A Grok conversation in `folder`: its transcript of one prompt and the
/// summary that tells the folder. Returns the transcript's path.
fn grok_in(world: &World, folder: &str, id: &str) -> PathBuf {
    let dir = format!("sessions/{}/{id}", folder.replace('/', "%2F"));
    let summary = json!({
        "info": {"id": id, "cwd": folder}, "session_summary": "s", "generated_title": "t",
        "created_at": "2026-08-25T05:09:32.285342Z", "updated_at": "2026-08-25T05:09:33.011362Z",
        "last_active_at": "2026-08-25T05:09:33.011362Z", "num_messages": 1,
        "num_chat_messages": 1, "current_model_id": "mock-model", "next_trace_turn": 1,
        "chat_format_version": 1, "request_id": "r", "grok_home": "/h",
        "agent_name": "grok-build-plan", "sandbox_profile": "off"});
    world.write(&format!("{dir}/summary.json"), &line(summary));
    world.write(&format!("{dir}/updates.jsonl"), &prompt(id, "first"))
}

fn prompt(id: &str, text: &str) -> Vec<u8> {
    line(json!({
        "timestamp": 1787634572, "method": "session/update",
        "params": {"sessionId": id,
            "update": {"sessionUpdate": "user_message_chunk",
                       "content": {"type": "text", "text": text},
                       "_meta": {"modelId": "mock-model", "promptIndex": 0}},
            "_meta": {"eventId": format!("{id}-{text}"), "agentTimestampMs": 1787634572899_u64}}}))
}

/// The record of `parent`, of the folder `folder`, that it started `child`.
fn started(world: &World, folder: &str, parent: &str, child: &str) {
    let dir = format!("sessions/{}/{parent}", folder.replace('/', "%2F"));
    world.write(
        &format!("{dir}/subagents/{child}/meta.json"),
        &line(json!({
            "child_session_id": child, "parent_session_id": parent, "subagent_type": "x",
            "description": "d", "started_at": "2026-12-20T10:00:00Z", "status": "completed"})),
    );
}

/// Two stores over one home share it out: what the first leaves out is the
/// second's. A conversation whose parent is deleted goes by its own folder
/// from then on, in both at once. A shut file of some other conversation is
/// no reason for either to judge otherwise: both would capture it, one of
/// them against its own rule, or neither.
#[test]
fn a_shut_file_moves_no_other_conversation_between_two_stores() {
    for (of_parent, of_child) in [("/w/app", "/w/client"), ("/w/client", "/w/app")] {
        for shut in ["summary.json", "updates.jsonl"] {
            let without = |folder: &str| SourceFilters {
                include: None,
                exclude: FilterSet {
                    projects: CwdExclusions::new([folder.to_owned()]).unwrap(),
                    sessions: Default::default(),
                },
            };
            let everything = SourceFilters {
                include: None,
                exclude: FilterSet::default(),
            };
            let captured = [
                (without("/w/client"), Vec::new()),
                (everything, vec![without("/w/client")]),
            ]
            .map(|(own, shadowed_by)| {
                let mut world = World::new(&GrokAdapter);
                let selection = EffectiveSelection {
                    own,
                    shadowed_by,
                    root_read_whole: true,
                };
                world.opts.selections = Some(Arc::new(
                    [(world.runtime.id.clone(), Arc::new(selection))]
                        .into_iter()
                        .collect(),
                ));
                let parent = grok_in(&world, of_parent, "parent");
                let child = grok_in(&world, of_child, "child");
                let other = grok_in(&world, "/w/app", "other");
                started(&world, of_parent, "parent", "child");
                world.ingest();

                std::fs::remove_dir_all(parent.parent().unwrap()).unwrap();
                append(&child, &prompt("child", "later words"));
                lock(&other.with_file_name(shut)).then(|| {
                    world.ingest();
                    world.ledger_says("later words")
                })
            });
            let [Some(first), Some(second)] = captured else {
                return;
            };
            assert_eq!(
                (first, second),
                (of_child == "/w/app", of_child == "/w/client"),
                "a child of {of_child} whose parent was of {of_parent}, {shut} shut"
            );
        }
    }
}

/// Nor does a row without a parent say that there is none, where only another
/// file tells it: that file was unreadable at the first reading, or its agent
/// wrote it later. Once the parent is left out, by its folder or by its id,
/// the first tail of a start takes no new word of the child, at that start or
/// at a later one.
#[test]
fn a_child_whose_row_names_no_parent_is_not_tailed_before_an_inventory() {
    for by_folder in [false, true] {
        for shut in [false, true] {
            let mut world = World::new(&GrokAdapter);
            grok_in(&world, "/w/client", "parent");
            let child = grok_in(&world, "/w/app", "child");
            let record = line(json!({
                "child_session_id": "child", "parent_session_id": "parent",
                "subagent_type": "x", "description": "d", "child_cwd": "/w/app",
                "started_at": "2026-12-20T10:00:00Z", "status": "completed"}));
            let write = || {
                world.write(
                    "sessions/%2Fw%2Fclient/parent/subagents/child/meta.json",
                    &record,
                )
            };
            let told = shut.then(write);
            if told.as_ref().is_some_and(|told| !lock(told)) {
                return;
            }
            world.ingest();
            assert_eq!(world.texts("child"), ["first"]);
            assert_eq!(world.cwd("parent").as_deref(), Some("/w/client"));
            match told {
                Some(told) => unlock(&told),
                None => drop(world.write(
                    "sessions/%2Fw%2Fclient/parent/subagents/child/meta.json",
                    &record,
                )),
            }

            if by_folder {
                world.opts.exclude_cwds = CwdExclusions::new(["/w/client".to_owned()]).unwrap();
            } else {
                let exclude = FilterSet {
                    projects: CwdExclusions::default(),
                    sessions: ["parent".to_owned()].into_iter().collect(),
                };
                let include = None;
                world.opts.selections = Some(selecting(&world, SourceFilters { include, exclude }));
            }
            for start in ["second", "third"] {
                append(&child, &prompt("child", start));
                world.first_tail();
                let mut runner = world.runner(true, &Hints::default());
                world.catch_up(&mut runner);
                let case = format!("by_folder={by_folder} shut={shut}");
                assert!(!world.ledger_says(start), "{case}, {start} start");
            }
        }
    }
}

/// A fork's own part of a subagent has the subagent's id and an identity of
/// its own. While the record that names the agent it hangs under is shut, the
/// part waits like the subagent itself: that agent ran in a folder left out.
#[test]
fn a_forks_own_part_waits_for_the_record_that_names_its_parent() {
    for shut in [false, true] {
        let mut world = World::new(&ClaudeCodeAdapter);
        forked(&world);
        let mut records = Vec::new();
        for (session, minutes) in [("origin", 1..=1), ("fork", 1..=2)] {
            for (agent, folder) in [("a1", "/w/client"), ("a2", "/w/app")] {
                let of = format!("projects/-w-app/{session}/subagents/agent-{agent}");
                let words: Vec<u8> = minutes
                    .clone()
                    .flat_map(|minute| {
                        let by = if minute == 1 { "origin" } else { "fork" };
                        claude(by, Some(agent), minute, folder, &format!("{by} {agent}"))
                    })
                    .collect();
                world.write(&format!("{of}.jsonl"), &words);
            }
            let record = json!({
                "agentType": "Explore", "description": "look", "parentAgentId": "a1"});
            records.push(world.write(
                &format!("projects/-w-app/{session}/subagents/agent-a2.meta.json"),
                &line(record),
            ));
        }
        world.opts.exclude_cwds = CwdExclusions::new(["/w/client".to_owned()]).unwrap();
        if shut && !lock(&records[1]) {
            return;
        }
        world.ingest();
        assert_eq!(world.texts("fork"), ["fork main"]);
        for words in ["origin a1", "origin a2", "fork a1", "fork a2"] {
            assert!(!world.ledger_says(words), "{words}, shut={shut}");
        }
    }
}

/// A conversation that waits for a shut database may be written all the
/// while. That says nothing of whose it is, so it costs no inventory, by a
/// hint or by a poll, and all of it is read once the database opens.
#[test]
fn what_a_waiting_conversation_is_written_costs_no_inventory() {
    let mut world = World::new(&CodexAdapter);
    let words = [header("open", "/w/app", None, None), message(1, "first")].concat();
    let path = world.write(&rollout_path("open"), &words);
    world.select(&[("open", &path)]);
    let db = world.root.join("state_5.sqlite");
    world.opts.exclude_cwds = CwdExclusions::new(["/w/elsewhere".to_owned()]).unwrap();
    if !lock(&db) {
        return;
    }
    for polls in [false, true] {
        let hints = Hints::default();
        let mut runner = world.runner(polls, &hints);
        world.catch_up(&mut runner);
        let before = runner.report().admissions;
        for n in 0..5 {
            append(&path, &message(2 + n + 5 * u64::from(polls), "more"));
            if !polls {
                hints.0.lock().unwrap().push_back(rollout_path("open"));
            }
            world.tick(&mut runner);
        }
        assert_eq!(runner.report().admissions, before, "polls={polls}");
        assert!(world.ledgered().is_empty());
        if polls {
            unlock(&db);
            world.tick(&mut runner);
            assert_eq!(world.texts("open").len(), 11);
            assert_eq!(world.state("open"), Some(StreamState::Indexed));
        }
    }
}

/// A fork's own part of a subagent has the name of the subagent it continues.
/// The part does not wait because that one does: it is read when it appears
/// and as it grows, and so is the record beside it.
#[test]
fn a_forks_own_part_is_read_while_the_subagent_it_continues_waits() {
    let mut world = World::new(&ClaudeCodeAdapter);
    world.opts.exclude_cwds = CwdExclusions::new(["/w/elsewhere".to_owned()]).unwrap();
    let part = forked(&world);
    let words = std::fs::read(&part).unwrap();
    std::fs::remove_file(&part).unwrap();
    let origins = "projects/-w-app/origin/subagents/agent-a1.jsonl";
    let own = "projects/-w-app/fork/subagents/agent-a1.jsonl";
    if !lock(&world.root.join(origins)) {
        return;
    }
    let hints = Hints::default();
    let mut runner = world.runner(false, &hints);
    world.catch_up(&mut runner);

    std::fs::write(&part, words).unwrap();
    hints.0.lock().unwrap().push_back(own.into());
    world.tick(&mut runner);
    let mut expected = vec!["origin agent", "fork agent"];
    assert_eq!(world.texts(OWN_PART), expected);
    append(&part, &claude("fork", Some("a1"), 13, "/w/app", "more"));
    hints.0.lock().unwrap().push_back(own.into());
    world.tick(&mut runner);
    expected.push("more");
    assert_eq!(world.texts(OWN_PART), expected);

    // Nor does what is said beside the part wait.
    let before = runner.report().admissions;
    let beside = own.replace(".jsonl", ".meta.json");
    let record = json!({"agentType": "Explore", "description": "look again"});
    world.write(&beside, &line(record));
    hints.0.lock().unwrap().push_back(beside);
    world.tick(&mut runner);
    assert_eq!(runner.report().admissions, before + 1);
}

/// Where the fork's own transcript is shut, its part of the subagent waits
/// with it, and so does a subagent it starts now. What they are written costs
/// no inventory; one tells that the new one is there.
#[test]
fn what_the_parts_of_a_waiting_fork_are_written_costs_no_inventory() {
    let mut world = World::new(&ClaudeCodeAdapter);
    world.opts.exclude_cwds = CwdExclusions::new(["/w/elsewhere".to_owned()]).unwrap();
    forked(&world);
    if !lock(&world.root.join("projects/-w-app/fork.jsonl")) {
        return;
    }
    let hints = Hints::default();
    let mut runner = world.runner(false, &hints);
    world.catch_up(&mut runner);
    assert_eq!(world.texts("a1"), ["origin agent"]);
    for (agent, inventories) in [("a1", 0), ("b2", 1)] {
        let of = format!("projects/-w-app/fork/subagents/agent-{agent}.jsonl");
        let before = runner.report().admissions;
        for minute in 20..25 {
            let words = claude("fork", Some(agent), minute, "/w/app", "more");
            let path = world.root.join(&of);
            if path.exists() {
                append(&path, &words);
            } else {
                world.write(&of, &words);
            }
            hints.0.lock().unwrap().push_back(of.clone());
            world.tick(&mut runner);
        }
        assert_eq!(runner.report().admissions, before + inventories, "{agent}");
    }
    assert!(!world.ledger_says("more"));
}

/// A thread is read from one of its rollouts, and which one is for the state
/// database to say. While that is shut the agent goes on writing the thread's
/// newest, which is no news either.
#[test]
fn what_the_second_rollout_of_a_waiting_thread_is_written_costs_no_inventory() {
    let mut world = World::new(&CodexAdapter);
    world.opts.exclude_cwds = CwdExclusions::new(["/w/elsewhere".to_owned()]).unwrap();
    let words = [header("t", "/w/app", None, None), message(1, "first")].concat();
    world.write(&rollout_path("t"), &words);
    let next = [
        header("t", "/w/app", None, Some(("t", 2, words.len()))),
        message(3, "second"),
    ];
    let next = world.write(&rollout_path("t_b2"), &next.concat());
    world.select(&[("t", &next)]);
    if !lock(&world.root.join("state_5.sqlite")) {
        return;
    }
    for polls in [false, true] {
        let hints = Hints::default();
        let mut runner = world.runner(polls, &hints);
        world.catch_up(&mut runner);
        world.tick(&mut runner);
        let before = runner.report().admissions;
        for n in 0..5 {
            append(&next, &message(4 + n, "more"));
            if !polls {
                hints.0.lock().unwrap().push_back(rollout_path("t_b2"));
            }
            world.tick(&mut runner);
        }
        assert_eq!(runner.report().admissions, before, "polls={polls}");
    }
    assert!(world.ledgered().is_empty());
}

/// A file that tells more than one session of a home is news to those that do
/// not wait. Kimi Code's holds the title of the conversation and the record of
/// its subagents, one of which waits here.
#[test]
fn a_document_that_a_waiting_session_shares_is_read_when_it_moves() {
    const SESSION: &str = "sessions/wd_project_87dbbc8da657/\
                           session_873ba5dd-4e9d-4733-89a5-a7b411338f94";
    const FILES: [&str; 3] = [
        "state.json",
        "agents/main/wire.jsonl",
        "agents/agent-0/wire.jsonl",
    ];
    let mut world = World::new(&KimiCodeAdapter);
    world.opts.exclude_cwds = CwdExclusions::new(["/w/elsewhere".to_owned()]).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
        "../../groundtruth/kimi-code/fixtures/0.38.0/subagent/kimi-home/{SESSION}"
    ));
    let [state, _, subagent] = FILES.map(|file| {
        let bytes = std::fs::read(fixture.join(file)).unwrap();
        world.write(&format!("{SESSION}/{file}"), &bytes)
    });
    if !lock(&subagent) {
        return;
    }
    let mut runner = world.runner(true, &Hints::default());
    world.catch_up(&mut runner);
    world.tick(&mut runner);

    let mut renamed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
    renamed["title"] = json!("a name of the user's own");
    std::fs::write(&state, serde_json::to_vec(&renamed).unwrap()).unwrap();
    let before = runner.report().admissions;
    for _ in 0..3 {
        world.tick(&mut runner);
    }
    assert_eq!(runner.report().admissions, before + 1);
    let titles: Vec<String> = world
        .store
        .conn()
        .prepare("SELECT title FROM session WHERE title IS NOT NULL")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        titles.contains(&"a name of the user's own".to_owned()),
        "{titles:?}"
    );
}

/// A subagent waits because the one its sidecar names as its parent is shut.
/// The sidecar names it no longer, so there is nothing to wait for.
#[test]
fn a_sidecar_that_names_another_parent_ends_the_wait() {
    let mut world = World::new(&ClaudeCodeAdapter);
    world.opts.exclude_cwds = CwdExclusions::new(["/w/elsewhere".to_owned()]).unwrap();
    let of = |file: &str| format!("projects/-w-app/origin{file}");
    let words = claude("origin", None, 1, "/w/app", "origin main");
    world.write(&of(".jsonl"), &words);
    let [parent, _] = [("n1", 2), ("n2", 3)].map(|(agent, minute)| {
        world.write(
            &of(&format!("/subagents/agent-{agent}.jsonl")),
            &claude("origin", Some(agent), minute, "/w/app", agent),
        )
    });
    world.write(
        &of("/subagents/agent-n2.meta.json"),
        &line(json!({"agentType": "Explore", "description": "look", "parentAgentId": "n1"})),
    );
    if !lock(&parent) {
        return;
    }
    let mut runner = world.runner(true, &Hints::default());
    world.catch_up(&mut runner);
    world.tick(&mut runner);
    assert!(world.texts("n2").is_empty());

    world.write(
        &of("/subagents/agent-n2.meta.json"),
        &line(json!({"agentType": "Explore", "description": "look elsewhere"})),
    );
    let before = runner.report().admissions;
    for _ in 0..3 {
        world.tick(&mut runner);
    }
    assert_eq!(world.texts("n2"), ["n2"]);
    assert_eq!(runner.report().admissions, before + 1);
}

/// Whose child a subagent of Kimi Code is, only the state of its session says
/// where the subagent has a name of its own. The folder it lies in is that
/// session's all the same, so it waits with it.
#[test]
fn a_named_subagent_waits_for_the_state_of_the_session_it_lies_in() {
    const DIR: &str = "sessions/wd_app_1/session_p";
    for known in [false, true] {
        let mut world = World::new(&KimiCodeAdapter);
        let said = |agent: &str, text: &str| {
            line(json!({
                "type": "turn.prompt", "agentId": agent, "time": 1787636369456_u64,
                "input": [{"type": "text", "text": text}], "origin": {"kind": "user"}}))
        };
        let [_, child] = ["main", "reviewer"].map(|agent| {
            let opening = line(json!({
                "type": "metadata", "protocol_version": "1.4", "created_at": 1787636369430_u64}));
            let words = [opening, said(agent, "first words")].concat();
            world.write(&format!("{DIR}/agents/{agent}/wire.jsonl"), &words)
        });
        let state = json!({
            "id": "session_p", "version": 2, "cwd": "/w/app", "createdAt": 1787636369430_u64,
            "updatedAt": 1787636369430_u64, "archived": false, "custom": {},
            "agents": {
                "main": {"homedir": "/h", "type": "main"},
                "reviewer": {"homedir": "/h", "type": "sub", "parentAgentId": "main"}}});
        let state = world.write(&format!("{DIR}/state.json"), &line(state));
        if known {
            world.ingest();
            assert_eq!(world.ledgered().len(), 4);
        }
        append(&child, &said("reviewer", "later words"));
        let exclude = FilterSet {
            projects: CwdExclusions::default(),
            sessions: ["session_p".to_owned()].into_iter().collect(),
        };
        world.opts.selections = Some(selecting(
            &world,
            SourceFilters {
                include: None,
                exclude,
            },
        ));
        let before = world.ledgered().len();
        for shut in [false, true] {
            if shut && !lock(&state) {
                return;
            }
            world.ingest();
            assert_eq!(world.ledgered().len(), before, "known={known} shut={shut}");
        }
    }
}

/// A folder copied by hand holds a transcript of the conversation it was
/// copied from, not of a child. What nobody can read in the copy keeps the
/// conversation itself from nothing.
#[test]
fn a_conversation_does_not_wait_for_a_copy_of_its_folder() {
    let mut world = World::new(&GrokAdapter);
    world.opts.exclude_cwds = CwdExclusions::new(["/w/elsewhere".to_owned()]).unwrap();
    let transcript = grok_in(&world, "/w/app", "own");
    let copy = grok_in(&world, "/w/app", "copy");
    std::fs::copy(&transcript, &copy).unwrap();
    if !lock(&copy.with_file_name("summary.json")) {
        return;
    }
    let shown = world.ingest().sessions;
    assert_eq!(shown, 1);
    assert_eq!(world.state("own"), Some(StreamState::Indexed));
}

/// A database that opens and cannot be read is deleted, or something that is
/// no file takes its place, and nothing says so. Nobody waits for it any
/// longer than until the next poll.
#[test]
fn what_waited_for_a_file_that_is_gone_comes_back() {
    for instead in ["nothing", "a folder", "a link"] {
        let mut world = World::new(&CodexAdapter);
        let words = [header("open", "/w/app", None, None), message(1, "first")].concat();
        let path = world.write(&rollout_path("open"), &words);
        left_mid_change(&world, "state_5.sqlite");
        world.opts.exclude_cwds = CwdExclusions::new(["/w/elsewhere".to_owned()]).unwrap();
        let mut runner = world.runner(true, &Hints::default());
        world.catch_up(&mut runner);
        world.tick(&mut runner);
        assert_eq!(runner.take_unreadable().len(), 1);
        assert!(world.ledgered().is_empty());

        let [db, _] = ["state_5.sqlite", "state_5.sqlite-journal"].map(|file| {
            let file = world.root.join(file);
            std::fs::remove_file(&file).unwrap();
            file
        });
        match instead {
            "a folder" => std::fs::create_dir(&db).unwrap(),
            "a link" => std::os::unix::fs::symlink("nowhere", &db).unwrap(),
            _ => {}
        }
        let before = runner.report().admissions;
        for n in 0..5 {
            append(&path, &message(2 + n, "more"));
            world.tick(&mut runner);
            assert_eq!(world.texts("open").len() as u64, 2 + n, "{instead}");
        }
        assert_eq!(world.state("open"), Some(StreamState::Indexed));
        assert_eq!(runner.report().admissions, before + 1, "{instead}");
    }
}

/// A database that no longer needs what its folder refused has not moved, and
/// neither has anything else. The conversation that waited for it is caught
/// up all the same, within a bounded number of polls and not by an inventory
/// on each.
#[test]
fn what_waited_for_a_database_comes_back_without_a_sign() {
    let mut world = World::new(&CodexAdapter);
    let words = [header("open", "/w/app", None, None), message(1, "first")].concat();
    let path = world.write(&rollout_path("open"), &words);
    world.select(&[("open", &path)]);
    let db = world.root.join("state_5.sqlite");
    rusqlite::Connection::open(&db)
        .unwrap()
        .pragma_update(None, "journal_mode", "WAL")
        .unwrap();
    world.opts.exclude_cwds = CwdExclusions::new(["/w/elsewhere".to_owned()]).unwrap();
    world.ingest();
    let hints = Hints::default();
    let mut runner = world.runner(true, &hints);
    world.catch_up(&mut runner);
    assert_eq!(world.texts("open"), ["first"]);

    for beside in ["state_5.sqlite-wal", "state_5.sqlite-shm"] {
        let _ = std::fs::remove_file(world.root.join(beside));
    }
    set_mode(&world.root, 0o555);
    if std::fs::File::create(world.root.join("probe")).is_ok() {
        set_mode(&world.root, 0o755);
        eprintln!("skipped: this process writes a folder of mode 555 (it runs as root)");
        return;
    }
    append(&path, &message(2, "second"));
    hints.0.lock().unwrap().push_back(rollout_path("open"));
    for _ in 0..3 {
        world.tick(&mut runner);
        assert_eq!(world.texts("open"), ["first"]);
    }
    set_mode(&world.root, 0o755);
    let admissions = runner.report().admissions;
    for _ in 0..20 {
        world.tick(&mut runner);
    }
    assert_eq!(world.texts("open"), ["first", "second"]);
    assert_eq!(world.state("open"), Some(StreamState::Indexed));
    assert!(runner.report().admissions <= admissions + 2);
}

/// A database that holds usage alone could not say whose a conversation is,
/// so none waits for it.
#[test]
fn a_database_of_usage_alone_keeps_nobody_waiting() {
    let mut world = World::new(&CopilotAdapter);
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../groundtruth/copilot/fixtures/1.0.105/usage/copilot-home");
    let state = fixture.join("session-state");
    let mut natives = Vec::new();
    for session in std::fs::read_dir(state).unwrap() {
        let session = session.unwrap();
        let native = session.file_name().into_string().unwrap();
        let events = std::fs::read(session.path().join("events.jsonl")).unwrap();
        world.write(&format!("session-state/{native}/events.jsonl"), &events);
        natives.push(native);
    }
    assert!(!natives.is_empty());
    let store = std::fs::read(fixture.join("session-store.db")).unwrap();
    let store = world.write("session-store.db", &store);
    world.opts.exclude_cwds = CwdExclusions::new(["/w/elsewhere".to_owned()]).unwrap();
    if !lock(&store) {
        return;
    }
    let meta = world.ingest();
    assert_eq!((meta.files_unreadable, meta.sessions_in_doubt), (1, 0));
    for native in natives {
        assert!(!world.texts(&native).is_empty());
    }
}
