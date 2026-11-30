//! The read by turns, over an in-memory store with rows applied as canonical
//! messages: what opens a turn, its parts and their bounds, its counts, its
//! state, the pages, the feed's read, the outline, and the two lines the read
//! exists for (a long session opens on its newest turns in one call, and a
//! turn of 2,000 rows is sent closed at the size of a turn of 2).

use rosetta_core::rows::{ProjectRow, RuntimeRow, SessionRole, SessionRow, StreamState};
use rosetta_core::timeline::{
    AttachmentKind, AttachmentRef, AttachmentSource, CanonicalText, CollaborationChannel,
    CollaborationEvent, CollaborationEventKind, CorrelationDerivation, FileDelta, GroupDerivation,
    GroupKind, Notice, Provenance, ResourceRef, RuntimeErrorKind, StatusBasis, SummaryPurpose,
    TimelineBody, TimelineEntry, TimelineGroup, ToolAction, ToolInteraction, ToolStatus,
    ToolStatusFact, ToolTiming, TurnEndOutcome, WorkflowRun, WorkflowRunStatus, WorkflowUsage,
    WorkflowWorker, WorkflowWorkerState,
};
use rosetta_core::{IngestOp, TokenSnapshot, ToolActionKind};
use rosetta_store::turn_read::{
    ConversationTurn, KindCount, McpCalls, TurnMark, TurnPart, TurnRun, TurnState, ordinal_of,
    turn_outline, turn_page, turn_range, turns_holding,
};
use rosetta_store::{Batch, Store, queries};

fn inline(text: &str) -> CanonicalText {
    CanonicalText::inline(text).unwrap()
}

/// One session's rows as a test writes them: each at the next ordinal, keyed
/// `<prefix><ordinal>` (`r` unless said), at `1_000 + 10 × ordinal`.
struct Rows {
    session: &'static str,
    prefix: &'static str,
    rows: Vec<TimelineEntry>,
}

impl Rows {
    fn new(session: &'static str) -> Self {
        Self::keyed(session, "r")
    }

    /// A timeline id is unique across sessions: a second session takes its
    /// own prefix.
    fn keyed(session: &'static str, prefix: &'static str) -> Self {
        Self {
            session,
            prefix,
            rows: Vec::new(),
        }
    }

    fn push(&mut self, kind: GroupKind, body: TimelineBody) -> i64 {
        let ordinal = i64::try_from(self.rows.len()).unwrap();
        self.rows.push(TimelineEntry {
            timeline_id: format!("{}{ordinal}", self.prefix),
            session_id: self.session.into(),
            ordinal,
            group: TimelineGroup {
                id: format!("g{ordinal}"),
                kind,
                derivation: GroupDerivation::Native,
            },
            response: None,
            block_index: None,
            native_id: None,
            parent_native_id: None,
            at: Some(1_000 + 10 * ordinal),
            model: None,
            effort: None,
            body,
            parent_tool_native_id: None,
            usage: TokenSnapshot::default(),
            cost: None,
            provenance: Provenance {
                agent_version: None,
                src_cursor: None,
                src_offset: None,
            },
        });
        ordinal
    }

    fn prompt(&mut self, text: &str) -> i64 {
        self.push(
            GroupKind::HumanTurn,
            TimelineBody::User {
                text: Some(inline(text)),
                attachments: vec![],
            },
        )
    }

    fn reply(&mut self, text: &str) -> i64 {
        self.push(
            GroupKind::AgentCycle,
            TimelineBody::Agent {
                text: Some(inline(text)),
                attachments: vec![],
                citations: vec![],
            },
        )
    }

    fn thinking(&mut self) -> i64 {
        self.push(
            GroupKind::AgentCycle,
            TimelineBody::Thinking {
                text: inline("Reading the module first."),
            },
        )
    }

    fn tool_with(&mut self, action: ToolAction, edit: impl FnOnce(&mut ToolInteraction)) -> i64 {
        let ordinal = i64::try_from(self.rows.len()).unwrap();
        let mut tool = ToolInteraction::unknown(
            format!("call-{ordinal}"),
            CorrelationDerivation::NativeId,
            "tool",
        );
        tool.action = action;
        tool.status = ToolStatusFact {
            value: ToolStatus::Succeeded,
            basis: StatusBasis::NativeTerminalRecord,
        };
        edit(&mut tool);
        self.push(
            GroupKind::AgentCycle,
            TimelineBody::ToolUse {
                tool: Box::new(tool),
            },
        )
    }

    fn shell(&mut self) -> i64 {
        self.tool_with(shell(), |_| {})
    }

    fn shell_ending(&mut self, status: ToolStatus) -> i64 {
        self.tool_with(shell(), |tool| tool.status.value = status)
    }

    fn edit(&mut self) -> i64 {
        self.tool_with(file_change(), |_| {})
    }

    fn mcp(&mut self, server: &str) -> i64 {
        self.tool_with(ToolAction::Unknown {}, |tool| {
            tool.native.namespace = Some("mcp".into());
            tool.native.provider = Some(server.into());
            tool.native.name = format!("mcp__{server}__add");
        })
    }

    fn question(&mut self) -> i64 {
        self.tool_with(
            ToolAction::Question {
                questions: vec![],
                answers: vec![],
            },
            |_| {},
        )
    }

    /// A tool row presenting `count` pictures.
    fn pictures(&mut self, count: usize) -> i64 {
        let ordinal = self.rows.len();
        self.tool_with(shell(), |tool| {
            tool.attachments = (0..count)
                .map(|index| picture(&format!("shot-{ordinal}-{index}")))
                .collect();
        })
    }

    fn notice(&mut self, notice: Notice) -> i64 {
        self.push(GroupKind::SystemCycle, TimelineBody::Notice { notice })
    }

    fn end(&mut self, outcome: TurnEndOutcome, reason: Option<&str>) -> i64 {
        self.notice(Notice::TurnEnded {
            outcome,
            reason: reason.map(Into::into),
        })
    }

    fn summary(&mut self, purpose: SummaryPurpose) -> i64 {
        self.push(
            GroupKind::SystemCycle,
            TimelineBody::Summary {
                purpose,
                text: inline("The conversation so far."),
            },
        )
    }

    /// A delegated agent's task, as its child session's first row.
    fn invocation(&mut self, text: &str) -> i64 {
        self.push(
            GroupKind::ParentInvocation,
            TimelineBody::Collaboration {
                event: Box::new(CollaborationEvent {
                    attachments: None,
                    kind: CollaborationEventKind::Assignment,
                    channel: CollaborationChannel::Coordinator,
                    sender: None,
                    recipient: None,
                    team: None,
                    color: None,
                    summary: None,
                    body: Some(inline(text)),
                    task_id: None,
                    delivery_id: None,
                    status: None,
                    authored_at: None,
                    source_session_id: None,
                    source_response_id: None,
                    work_start_timeline_id: None,
                    work_end_timeline_id: None,
                }),
            },
        )
    }

    /// The next row's key.
    fn next_key(&self) -> String {
        format!("{}{}", self.prefix, self.rows.len())
    }
}

fn shell() -> ToolAction {
    ToolAction::Shell {
        command: inline("cargo test"),
        source_truncated: false,
        cwd: None,
        timeout_ms: None,
        background: false,
        outcome: None,
    }
}

fn file_change() -> ToolAction {
    ToolAction::FileChange {
        changes: vec![FileDelta {
            operation: None,
            path: ResourceRef::File {
                path: "/w/app/src/lib.rs".into(),
                resolved: true,
            },
            destination: None,
            diff: None,
            lines_added: None,
            lines_removed: None,
        }],
    }
}

fn picture(id: &str) -> AttachmentRef {
    AttachmentRef::new(
        id,
        AttachmentKind::Image,
        AttachmentSource::Reference {
            reference: ResourceRef::File {
                path: format!("/w/app/{id}.png"),
                resolved: true,
            },
        },
    )
}

fn session_row(id: &str, parent: Option<&str>, state: StreamState) -> SessionRow {
    SessionRow {
        id: id.into(),
        native_session_id: format!("native-{id}"),
        runtime_id: "rt1".into(),
        project_id: Some("p1".into()),
        cwd: Some("/w/app".into()),
        parent_session_id: parent.map(Into::into),
        delegation: None,
        root_session_id: parent.unwrap_or(id).into(),
        role: if parent.is_some() {
            SessionRole::Subagent
        } else {
            SessionRole::Main
        },
        title: None,
        summary: None,
        started_at: 1,
        updated_at: 1,
        activity: None,
        stream_state: state,
    }
}

fn base_ops() -> Vec<IngestOp> {
    vec![
        IngestOp::Runtime(RuntimeRow {
            id: "rt1".into(),
            kind: "test".into(),
            data_root: "/tmp/test".into(),
            enabled: true,
            account: None,
            config: None,
            skills: None,
            versions_seen: None,
            discovered_at: 1,
            label: None,
            provenance: Default::default(),
        }),
        IngestOp::Project(ProjectRow {
            id: "p1".into(),
            name: "app".into(),
            root_paths: vec!["/w/app".into()],
            git_repo: None,
        }),
    ]
}

/// A store holding `rows` as session `rows.session`.
fn store_of(rows: &Rows) -> Store {
    let mut store = Store::open_in_memory().unwrap();
    let mut ops = base_ops();
    ops.push(IngestOp::SessionMeta(session_row(
        rows.session,
        None,
        StreamState::Indexed,
    )));
    ops.extend(
        rows.rows
            .iter()
            .map(|row| IngestOp::Message(Box::new(row.clone()))),
    );
    store
        .apply(&Batch {
            ops,
            ..Batch::default()
        })
        .unwrap();
    store
}

/// Every turn of the session, oldest first.
fn all_turns(store: &Store, session: &str) -> Vec<ConversationTurn> {
    let window = turn_page(store.conn(), session, None, None, 100).unwrap();
    assert!(!window.more_before);
    window.turns
}

fn keys(turns: &[ConversationTurn]) -> Vec<&str> {
    turns.iter().map(|turn| turn.key.as_str()).collect()
}

fn prompt_id(turn: &ConversationTurn) -> Option<&str> {
    turn.prompt.as_ref().map(|row| row.timeline_id.as_str())
}

/// Each part as `(kind, first ordinal, last ordinal)`.
fn shape(turn: &ConversationTurn) -> Vec<(&'static str, i64, i64)> {
    turn.parts
        .iter()
        .map(|part| match part {
            TurnPart::Reply { row } => ("reply", row.ordinal, row.ordinal),
            TurnPart::Request { row } => ("request", row.ordinal, row.ordinal),
            TurnPart::Compaction { row } => ("compaction", row.ordinal, row.ordinal),
            TurnPart::Run { run } => ("run", run.first_ordinal, run.last_ordinal),
        })
        .collect()
}

fn runs(turn: &ConversationTurn) -> Vec<&TurnRun> {
    turn.parts
        .iter()
        .filter_map(|part| match part {
            TurnPart::Run { run } => Some(run),
            _ => None,
        })
        .collect()
}

fn kinds(pairs: &[(ToolActionKind, u32)]) -> Vec<KindCount> {
    pairs
        .iter()
        .map(|&(kind, count)| KindCount { kind, count })
        .collect()
}

fn mcp(pairs: &[(&str, u32)]) -> Vec<McpCalls> {
    pairs
        .iter()
        .map(|&(server, calls)| McpCalls {
            server: server.into(),
            calls,
        })
        .collect()
}

fn states(turns: &[ConversationTurn]) -> Vec<TurnState> {
    turns.iter().map(|turn| turn.outcome.state).collect()
}

#[test]
fn a_user_row_a_human_turn_and_a_parent_invocation_open_turns_and_rows_before_them_are_a_turn_with_no_prompt()
 {
    let mut rows = Rows::new("s1");
    rows.reply("Resumed where the last session stopped.");
    rows.shell();
    // A `user` row opens a turn whatever its group says.
    let user = rows.push(
        GroupKind::Synthetic,
        TimelineBody::User {
            text: Some(inline("Fix the build")),
            attachments: vec![],
        },
    );
    rows.reply("Fixed.");
    // A row of a `human_turn` group opens one whatever its type.
    let human = rows.push(
        GroupKind::HumanTurn,
        TimelineBody::Agent {
            text: Some(inline("A prompt the agent recorded as its own")),
            attachments: vec![],
            citations: vec![],
        },
    );
    rows.thinking();
    let invocation = rows.invocation("Review the parser");
    rows.reply("Reviewed.");
    let store = store_of(&rows);
    let turns = all_turns(&store, "s1");

    assert_eq!(keys(&turns), ["r0", "r2", "r4", "r6"]);
    assert_eq!(
        turns.iter().map(prompt_id).collect::<Vec<_>>(),
        [None, Some("r2"), Some("r4"), Some("r6")]
    );
    assert_eq!(
        turns
            .iter()
            .map(|turn| (turn.first_ordinal, turn.last_ordinal))
            .collect::<Vec<_>>(),
        [
            (0, 1),
            (user, user + 1),
            (human, human + 1),
            (invocation, invocation + 1)
        ]
    );
    // The turn with no prompt carries its first rows as parts.
    assert_eq!(shape(&turns[0]), [("reply", 0, 0), ("run", 1, 1)]);
    assert_eq!(shape(&turns[3]), [("reply", 7, 7)]);

    let conn = store.conn();
    for turn in &turns {
        assert_eq!(
            turn_range(conn, "s1", &turn.key).unwrap(),
            Some((turn.first_ordinal, turn.last_ordinal)),
            "{}",
            turn.key
        );
    }
    // A row that opens no turn is no key; the first row is the key of the
    // turn with no prompt only.
    assert_eq!(turn_range(conn, "s1", "r1").unwrap(), None);
    assert_eq!(turn_range(conn, "s1", "r3").unwrap(), None);
    assert_eq!(turn_range(conn, "s1", "absent").unwrap(), None);
    assert_eq!(turn_range(conn, "s2", "r2").unwrap(), None);
    assert_eq!(ordinal_of(conn, "s1", "r5").unwrap(), Some(5));
    assert_eq!(ordinal_of(conn, "s1", "absent").unwrap(), None);
    assert_eq!(ordinal_of(conn, "s2", "r5").unwrap(), None);
}

#[test]
fn a_session_that_opens_on_a_prompt_has_no_turn_without_one() {
    let mut rows = Rows::new("s1");
    rows.prompt("Start");
    rows.reply("Started.");
    let store = store_of(&rows);
    let turns = all_turns(&store, "s1");
    assert_eq!(keys(&turns), ["r0"]);
    assert_eq!(prompt_id(&turns[0]), Some("r0"));
    // The first row is a key here as an opener.
    assert_eq!(turn_range(store.conn(), "s1", "r0").unwrap(), Some((0, 1)));
    // An empty session has no turn.
    assert!(all_turns(&store, "absent").is_empty());
    assert!(turn_outline(store.conn(), "absent").unwrap().is_empty());
}

#[test]
fn parts_come_in_ordinal_order_and_a_run_is_every_stretch_between_them() {
    let mut rows = Rows::new("s1");
    rows.prompt("Add a test");
    rows.thinking();
    rows.shell();
    rows.reply("Running the suite.");
    rows.shell();
    rows.edit();
    rows.reply("Done.");
    let store = store_of(&rows);
    let turn = &all_turns(&store, "s1")[0];

    assert_eq!(
        shape(turn),
        [
            ("run", 1, 2),
            ("reply", 3, 3),
            ("run", 4, 5),
            ("reply", 6, 6)
        ]
    );
    let [first, second] = runs(turn)[..] else {
        panic!("two runs");
    };
    assert_eq!((first.tools, first.thoughts), (1, 1));
    assert_eq!(first.kinds, kinds(&[(ToolActionKind::Shell, 1)]));
    assert_eq!((first.first_at, first.last_at), (Some(1_010), Some(1_020)));
    assert_eq!((second.tools, second.thoughts), (2, 0));
    assert_eq!(
        second.kinds,
        kinds(&[(ToolActionKind::Shell, 1), (ToolActionKind::FileChange, 1)])
    );
    // Rows are sent whole.
    let TurnPart::Reply { row } = &turn.parts[3] else {
        panic!("a reply");
    };
    assert!(
        matches!(&row.body, TimelineBody::Agent { text: Some(text), .. } if *text == inline("Done."))
    );
}

#[test]
fn a_question_and_a_permission_request_are_requests_and_split_the_run() {
    let mut rows = Rows::new("s1");
    rows.prompt("Deploy it");
    rows.shell();
    rows.question();
    rows.notice(Notice::PermissionRequested {
        request_id: Some("perm-1".into()),
        scope: None,
    });
    rows.shell();
    rows.reply("Deployed.");
    let store = store_of(&rows);
    let turn = &all_turns(&store, "s1")[0];

    assert_eq!(
        shape(turn),
        [
            ("run", 1, 1),
            ("request", 2, 2),
            ("request", 3, 3),
            ("run", 4, 4),
            ("reply", 5, 5)
        ]
    );
    // The question is a tool row: the whole turn counts it.
    assert_eq!(turn.tools, 3);
    assert_eq!(
        turn.kinds,
        kinds(&[(ToolActionKind::Shell, 2), (ToolActionKind::Question, 1)])
    );
    assert!(runs(turn).iter().all(|run| run.tools == 1));
}

#[test]
fn a_compaction_is_its_summary_row_and_its_notice_only_when_no_summary_follows() {
    let mut rows = Rows::new("s1");
    // The notice, then its summary: the summary is the part, the notice none.
    rows.prompt("Keep going");
    rows.notice(Notice::Compaction { reason: None });
    rows.summary(SummaryPurpose::Compaction);
    rows.reply("Continuing.");
    // The notice alone: the notice is the part.
    let alone = rows.prompt("And again");
    rows.notice(Notice::Compaction { reason: None });
    rows.reply("Continuing.");
    // A summary after the next reply does not take the notice's place.
    let late = rows.prompt("Once more");
    rows.notice(Notice::Compaction { reason: None });
    rows.reply("Continuing.");
    rows.summary(SummaryPurpose::Compaction);
    // A run between the notice and its summary: the notice is in no part and
    // splits nothing; another summary is a run's row.
    let between = rows.prompt("Last time");
    rows.shell();
    rows.notice(Notice::Compaction { reason: None });
    rows.summary(SummaryPurpose::Branch);
    rows.shell();
    rows.summary(SummaryPurpose::Compaction);
    rows.reply("Done.");
    let store = store_of(&rows);
    let turns = all_turns(&store, "s1");

    assert_eq!(shape(&turns[0]), [("compaction", 2, 2), ("reply", 3, 3)]);
    assert!(matches!(
        &turns[0].parts[0],
        TurnPart::Compaction { row } if matches!(row.body, TimelineBody::Summary { .. })
    ));
    assert_eq!(
        shape(&turns[1]),
        [
            ("compaction", alone + 1, alone + 1),
            ("reply", alone + 2, alone + 2)
        ]
    );
    assert!(matches!(
        &turns[1].parts[0],
        TurnPart::Compaction { row } if matches!(row.body, TimelineBody::Notice { .. })
    ));
    assert_eq!(
        shape(&turns[2]),
        [
            ("compaction", late + 1, late + 1),
            ("reply", late + 2, late + 2),
            ("compaction", late + 3, late + 3)
        ]
    );
    assert_eq!(
        shape(&turns[3]),
        [
            ("run", between + 1, between + 4),
            ("compaction", between + 5, between + 5),
            ("reply", between + 6, between + 6)
        ]
    );
    assert_eq!(runs(&turns[3])[0].tools, 2);
}

#[test]
fn seventy_parts_send_the_newest_sixty_four_and_the_whole_turn_still_counts_every_row() {
    let mut rows = Rows::new("s1");
    rows.prompt("Work through the list");
    for _ in 0..35 {
        rows.shell();
        rows.reply("Next.");
    }
    let store = store_of(&rows);
    let turn = &all_turns(&store, "s1")[0];

    assert_eq!(turn.parts.len(), 64);
    assert_eq!(turn.parts_omitted, 6);
    // The six oldest parts (ordinals 1 to 6) are the ones left out.
    assert_eq!(shape(turn)[0], ("run", 7, 7));
    assert_eq!(shape(turn)[63], ("reply", 70, 70));
    assert_eq!(runs(turn).iter().map(|run| run.tools).sum::<u32>(), 32);
    assert_eq!(turn.tools, 35);
    assert_eq!(turn.kinds, kinds(&[(ToolActionKind::Shell, 35)]));
    assert_eq!((turn.first_ordinal, turn.last_ordinal), (0, 70));
}

#[test]
fn twenty_media_in_a_run_send_the_newest_sixteen_and_the_outline_counts_all() {
    let mut rows = Rows::new("s1");
    rows.prompt("Take the screenshots");
    for _ in 0..10 {
        rows.pictures(2);
    }
    rows.reply("Twenty screenshots.");
    let store = store_of(&rows);
    let turn = &all_turns(&store, "s1")[0];
    let [run] = runs(turn)[..] else {
        panic!("one run");
    };

    assert_eq!(run.media.len(), 16);
    assert_eq!(run.media_omitted, 4);
    // The newest are kept, oldest first: rows 3 to 10, two each.
    let held: Vec<(&str, &str)> = run
        .media
        .iter()
        .map(|media| (media.timeline_id.as_str(), media.attachment.id.as_str()))
        .collect();
    assert_eq!(held[0], ("r3", "shot-3-0"));
    assert_eq!(held[15], ("r10", "shot-10-1"));
    assert_eq!(turn_outline(store.conn(), "s1").unwrap()[0].media, 20);

    // An attachment that does not parse is skipped and counted nowhere.
    store
        .conn()
        .execute(
            "UPDATE message SET tool_detail = json_set(tool_detail, '$.attachments[0]',
                 json('{\"kind\":\"image\"}')) WHERE timeline_id = 'r10'",
            [],
        )
        .unwrap();
    let turn = &all_turns(&store, "s1")[0];
    let [run] = runs(turn)[..] else {
        panic!("one run");
    };
    assert_eq!((run.media.len(), run.media_omitted), (16, 3));
    assert_eq!(run.media[15].attachment.id, "shot-10-1");
    assert_eq!(turn_outline(store.conn(), "s1").unwrap()[0].media, 19);
}

#[test]
fn a_run_and_its_turn_count_tools_mcp_calls_by_server_kinds_thoughts_failures_and_running() {
    let mut rows = Rows::new("s1");
    rows.prompt("Ship the notes");
    rows.shell_ending(ToolStatus::Failed);
    rows.mcp("notes");
    rows.mcp("alpha");
    rows.mcp("notes");
    rows.thinking();
    rows.notice(Notice::RuntimeError {
        kind: RuntimeErrorKind::Provider,
        summary: "Overloaded, retrying".into(),
    });
    rows.reply("Retried.");
    rows.shell_ending(ToolStatus::Running);
    rows.tool_with(file_change(), |tool| {
        tool.status.value = ToolStatus::Denied;
        tool.timing = Some(ToolTiming {
            started_at: Some(1_090),
            completed_at: Some(9_000),
            duration_ms: None,
        });
    });
    rows.shell_ending(ToolStatus::TimedOut);
    rows.tool_with(shell(), |tool| {
        tool.status = ToolStatusFact {
            value: ToolStatus::Pending,
            basis: StatusBasis::RequestObserved,
        }
    });
    rows.shell_ending(ToolStatus::Cancelled);
    rows.reply("Shipped.");
    let store = store_of(&rows);
    let turn = &all_turns(&store, "s1")[0];
    let [first, second] = runs(turn)[..] else {
        panic!("two runs");
    };

    assert_eq!(first.tools, 4);
    assert_eq!(first.mcp, mcp(&[("alpha", 1), ("notes", 2)]));
    assert_eq!(
        first.kinds,
        kinds(&[(ToolActionKind::Shell, 1), (ToolActionKind::Unknown, 3)])
    );
    assert_eq!((first.thoughts, first.failed, first.running), (1, 2, 0));
    assert_eq!(second.tools, 5);
    assert!(second.mcp.is_empty());
    assert_eq!(
        second.kinds,
        kinds(&[(ToolActionKind::Shell, 4), (ToolActionKind::FileChange, 1)])
    );
    assert_eq!((second.thoughts, second.failed, second.running), (0, 2, 2));
    // A row's own activity bounds stand before its time.
    assert_eq!(
        (second.first_at, second.last_at),
        (Some(1_080), Some(9_000))
    );

    assert_eq!(turn.tools, 9);
    assert_eq!(turn.mcp, mcp(&[("alpha", 1), ("notes", 2)]));
    assert_eq!(
        turn.kinds,
        kinds(&[
            (ToolActionKind::Shell, 5),
            (ToolActionKind::Unknown, 3),
            (ToolActionKind::FileChange, 1)
        ])
    );
    assert_eq!((turn.thoughts, turn.failed, turn.running), (1, 4, 2));
    assert_eq!((turn.first_at, turn.last_at), (Some(1_000), Some(9_000)));
}

#[test]
fn a_turn_states_its_last_recorded_end() {
    let mut rows = Rows::new("s1");
    rows.prompt("One");
    rows.reply("Done.");
    let finished = rows.end(TurnEndOutcome::Finished, None);
    rows.prompt("Two");
    rows.end(TurnEndOutcome::Failed, Some("API Error: 529 Overloaded"));
    rows.prompt("Three");
    rows.shell();
    rows.end(TurnEndOutcome::Stopped, None);
    // A later end wins over an earlier one.
    rows.prompt("Four");
    rows.end(TurnEndOutcome::Failed, Some("first"));
    rows.reply("Recovered.");
    rows.end(TurnEndOutcome::Finished, None);
    // The session's newest turn, with no end yet.
    rows.prompt("Five");
    rows.shell();
    let store = store_of(&rows);
    let turns = all_turns(&store, "s1");

    assert_eq!(
        states(&turns),
        [
            TurnState::Finished,
            TurnState::Failed,
            TurnState::Stopped,
            TurnState::Finished,
            TurnState::Open
        ]
    );
    assert_eq!(turns[0].outcome.at, Some(1_000 + 10 * finished));
    assert_eq!(turns[0].outcome.reason, None);
    assert_eq!(
        turns[1].outcome.reason.as_deref(),
        Some("API Error: 529 Overloaded")
    );
    assert_eq!(turns[3].outcome.reason, None);
    assert_eq!(
        (turns[4].outcome.reason.as_deref(), turns[4].outcome.at),
        (None, None)
    );
    // An end is never a part and never in a run.
    assert_eq!(shape(&turns[0]), [("reply", 1, 1)]);
    assert_eq!(shape(&turns[2]), [("run", 6, 6)]);
    assert_eq!(shape(&turns[3]), [("reply", 10, 10)]);
    // The outline says the same.
    assert_eq!(
        turn_outline(store.conn(), "s1")
            .unwrap()
            .iter()
            .map(|mark| mark.state)
            .collect::<Vec<_>>(),
        states(&turns)
    );
}

#[test]
fn a_turn_with_no_end_is_cut_off_when_a_later_turn_ended_inside_the_page_or_past_it() {
    let mut rows = Rows::new("s1");
    let one = rows.prompt("One");
    rows.shell();
    let two = rows.prompt("Two");
    rows.shell();
    let three = rows.prompt("Three");
    rows.reply("Done.");
    rows.end(TurnEndOutcome::Finished, None);
    rows.prompt("Four");
    rows.shell();
    let store = store_of(&rows);
    let conn = store.conn();

    assert_eq!(
        states(&all_turns(&store, "s1")),
        [
            TurnState::CutOff,
            TurnState::CutOff,
            TurnState::Finished,
            TurnState::Open
        ]
    );
    // The end is past the page: one probe finds it.
    let page = turn_page(conn, "s1", Some(three), None, 2).unwrap();
    assert_eq!(keys(&page.turns), [format!("r{one}"), format!("r{two}")]);
    assert_eq!(states(&page.turns), [TurnState::CutOff, TurnState::CutOff]);
    // Turns read apart, an end between them: the earlier is cut off.
    let apart = turns_holding(conn, "s1", &[one, three + 4]).unwrap();
    assert_eq!(keys(&apart), [format!("r{one}"), format!("r{}", three + 3)]);
    assert_eq!(states(&apart), [TurnState::CutOff, TurnState::Open]);
}

#[test]
fn a_turn_with_no_end_anywhere_after_it_is_unknown() {
    let mut rows = Rows::new("s1");
    // An end before the turn does not cut it off.
    rows.prompt("Zero");
    rows.end(TurnEndOutcome::Finished, None);
    let one = rows.prompt("One");
    rows.shell();
    let two = rows.prompt("Two");
    rows.shell();
    rows.prompt("Three");
    rows.reply("Still going.");
    let store = store_of(&rows);
    let conn = store.conn();

    assert_eq!(
        states(&all_turns(&store, "s1")),
        [
            TurnState::Finished,
            TurnState::Unknown,
            TurnState::Unknown,
            TurnState::Open
        ]
    );
    let page = turn_page(conn, "s1", Some(two), None, 1).unwrap();
    assert_eq!(keys(&page.turns), [format!("r{one}")]);
    assert_eq!(states(&page.turns), [TurnState::Unknown]);
    // Apart, with a turn between them that recorded no end either.
    let apart = turns_holding(conn, "s1", &[0, one]).unwrap();
    assert_eq!(states(&apart), [TurnState::Finished, TurnState::Unknown]);
    let gap = turns_holding(conn, "s1", &[one + 1, two + 3]).unwrap();
    assert_eq!(states(&gap), [TurnState::Unknown, TurnState::Open]);
}

#[test]
fn pages_go_back_by_before_stop_at_since_and_the_oldest_holds_the_turn_with_no_prompt() {
    let mut rows = Rows::new("s1");
    rows.reply("Resumed.");
    let mut openers = Vec::new();
    for turn in 1..=4 {
        openers.push(rows.prompt(&format!("Turn {turn}")));
        rows.reply("Done.");
    }
    let store = store_of(&rows);
    let conn = store.conn();
    let key = |ordinal: i64| format!("r{ordinal}");

    let newest = turn_page(conn, "s1", None, None, 2).unwrap();
    assert_eq!(keys(&newest.turns), [key(openers[2]), key(openers[3])]);
    assert!(newest.more_before);
    let older = turn_page(conn, "s1", Some(newest.turns[0].first_ordinal), None, 2).unwrap();
    assert_eq!(keys(&older.turns), [key(openers[0]), key(openers[1])]);
    assert!(older.more_before);
    let oldest = turn_page(conn, "s1", Some(older.turns[0].first_ordinal), None, 2).unwrap();
    assert_eq!(keys(&oldest.turns), ["r0"]);
    assert_eq!(oldest.turns[0].prompt, None);
    assert!(!oldest.more_before);
    // Exactly as many turns as asked, and more before.
    let exact = turn_page(conn, "s1", Some(openers[2]), None, 2).unwrap();
    assert_eq!(keys(&exact.turns), [key(openers[0]), key(openers[1])]);
    assert!(exact.more_before);

    // `since` bounds the range: no turn below it, and none left before.
    let since = turn_page(conn, "s1", None, Some(openers[1]), 10).unwrap();
    assert_eq!(
        keys(&since.turns),
        [key(openers[1]), key(openers[2]), key(openers[3])]
    );
    assert!(!since.more_before);
    let since_limited = turn_page(conn, "s1", None, Some(openers[1]), 2).unwrap();
    assert_eq!(
        keys(&since_limited.turns),
        [key(openers[2]), key(openers[3])]
    );
    assert!(since_limited.more_before);
    let range = turn_page(conn, "s1", Some(openers[2]), Some(openers[0]), 10).unwrap();
    assert_eq!(keys(&range.turns), [key(openers[0]), key(openers[1])]);
    assert!(!range.more_before);
    // A turn is read whole even when `before` falls inside it.
    let inside = turn_page(conn, "s1", Some(openers[1] + 1), None, 1).unwrap();
    assert_eq!(
        (inside.turns[0].first_ordinal, inside.turns[0].last_ordinal),
        (openers[1], openers[1] + 1)
    );
    // An empty range.
    let empty = turn_page(conn, "s1", Some(openers[0]), Some(openers[0]), 10).unwrap();
    assert!(empty.turns.is_empty() && !empty.more_before);
    let none = turn_page(conn, "s1", None, None, 0).unwrap();
    assert!(none.turns.is_empty() && none.more_before);
}

#[test]
fn turns_holding_answers_each_turn_once_oldest_first() {
    let mut rows = Rows::new("s1");
    rows.reply("Resumed.");
    let one = rows.prompt("One");
    rows.shell();
    rows.shell();
    rows.reply("Done.");
    let two = rows.prompt("Two");
    let inside = rows.shell();
    rows.reply("Done.");
    let store = store_of(&rows);
    let conn = store.conn();

    // A row inside a run, the opener of its turn, and a row of an older turn.
    let turns = turns_holding(conn, "s1", &[inside, two, one + 2, inside]).unwrap();
    assert_eq!(keys(&turns), [format!("r{one}"), format!("r{two}")]);
    assert_eq!(
        turns,
        turn_page(conn, "s1", None, Some(one), 10).unwrap().turns
    );
    // The turn with no prompt holds the rows before the first opener.
    assert_eq!(keys(&turns_holding(conn, "s1", &[0]).unwrap()), ["r0"]);
    // An ordinal no turn holds answers nothing.
    assert!(turns_holding(conn, "s1", &[-1, 99]).unwrap().is_empty());
    assert!(turns_holding(conn, "s1", &[]).unwrap().is_empty());
}

#[test]
fn the_outline_marks_every_turn_with_its_range_state_media_and_a_preview_cut_on_a_character() {
    let mut rows = Rows::new("s1");
    rows.reply("Resumed.");
    // 1 + 2 × 100 bytes: byte 160 falls inside a two-byte character.
    let long = format!("a{}", "é".repeat(100));
    rows.prompt(&long);
    rows.pictures(2);
    rows.pictures(1);
    rows.reply("Three pictures.");
    rows.end(TurnEndOutcome::Finished, None);
    // A prompt with no text has no preview.
    rows.push(
        GroupKind::HumanTurn,
        TimelineBody::User {
            text: None,
            attachments: vec![picture("pasted")],
        },
    );
    rows.reply("A picture.");
    rows.invocation("Review the parser");
    rows.shell();
    let store = store_of(&rows);
    let outline = turn_outline(store.conn(), "s1").unwrap();
    let turns = all_turns(&store, "s1");

    let preview = outline[1].preview.as_deref().unwrap();
    assert_eq!(preview.len(), 159);
    assert!(long.starts_with(preview));
    assert_eq!(
        outline
            .iter()
            .map(|mark| mark.preview.as_deref())
            .collect::<Vec<_>>(),
        [None, Some(preview), None, Some("Review the parser")]
    );
    assert_eq!(
        outline.iter().map(|mark| mark.media).collect::<Vec<_>>(),
        [0, 3, 0, 0]
    );
    assert_eq!(
        outline.iter().map(|mark| mark.state).collect::<Vec<_>>(),
        [
            TurnState::CutOff,
            TurnState::Finished,
            TurnState::Unknown,
            TurnState::Open
        ]
    );
    // Its keys, ranges and bounds are the turns'.
    assert_eq!(
        outline
            .iter()
            .map(|mark: &TurnMark| (
                mark.key.as_str(),
                mark.first_ordinal,
                mark.last_ordinal,
                mark.first_at,
                mark.last_at
            ))
            .collect::<Vec<_>>(),
        turns
            .iter()
            .map(|turn| (
                turn.key.as_str(),
                turn.first_ordinal,
                turn.last_ordinal,
                turn.first_at,
                turn.last_at
            ))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        states(&turns),
        [
            TurnState::CutOff,
            TurnState::Finished,
            TurnState::Unknown,
            TurnState::Open
        ]
    );
}

#[test]
fn a_range_read_holds_to_first_last_before_and_limit_oldest_first() {
    let mut rows = Rows::new("s1");
    rows.prompt("Earlier");
    rows.reply("Done.");
    let key = rows.next_key();
    let first = rows.prompt("This one");
    for _ in 0..5 {
        rows.shell();
    }
    let last = rows.reply("Done.");
    rows.prompt("Later");
    rows.reply("Done.");
    let store = store_of(&rows);
    let conn = store.conn();
    let ordinals =
        |rows: Vec<TimelineEntry>| rows.iter().map(|row| row.ordinal).collect::<Vec<_>>();

    assert_eq!(turn_range(conn, "s1", &key).unwrap(), Some((first, last)));
    let whole = queries::timeline_range_visible(conn, "s1", first, last, None, 200, false).unwrap();
    assert_eq!(ordinals(whole), (first..=last).collect::<Vec<_>>());
    // The newest `limit`, oldest first; then the page below them.
    let newest = queries::timeline_range_visible(conn, "s1", first, last, None, 3, false).unwrap();
    assert_eq!(ordinals(newest), [last - 2, last - 1, last]);
    let below =
        queries::timeline_range_visible(conn, "s1", first, last, Some(last - 2), 3, false).unwrap();
    assert_eq!(ordinals(below), [last - 5, last - 4, last - 3]);
    let rest =
        queries::timeline_range_visible(conn, "s1", first, last, Some(last - 5), 3, false).unwrap();
    assert_eq!(ordinals(rest), [first]);
    // One run's range inside the turn.
    let run = queries::timeline_range_visible(conn, "s1", first + 1, first + 2, None, 200, false)
        .unwrap();
    assert_eq!(ordinals(run), [first + 1, first + 2]);
    // The rows are the timeline's own.
    let page = queries::timeline_page(conn, "s1", Some(last + 1), 200).unwrap();
    let range = queries::timeline_range_visible(conn, "s1", 0, last, None, 200, false).unwrap();
    assert_eq!(range, page);
}

fn workflow_run(child: &str) -> WorkflowRun {
    WorkflowRun {
        run_id: "wf".into(),
        task_id: None,
        name: Some("review".into()),
        summary: None,
        status: WorkflowRunStatus::Completed,
        started_at: Some(1_000),
        updated_at: Some(2_000),
        usage: WorkflowUsage {
            duration_ms: None,
            tokens: None,
            tool_calls: None,
            agent_count: Some(1),
        },
        default_model: None,
        arguments: None,
        script_path: None,
        script: None,
        phases: vec![],
        workers: vec![WorkflowWorker {
            index: 1,
            key: Some("worker".into()),
            label: "review".into(),
            phase_index: None,
            phase_title: None,
            state: WorkflowWorkerState::Done,
            cached: false,
            configured_model: None,
            configured_effort: None,
            observed_models: vec![],
            observed_efforts: vec![],
            child_session_id: Some(child.into()),
            prompt_preview: None,
            result_preview: None,
            last_tool_name: None,
            last_tool_summary: None,
            queued_at: None,
            started_at: None,
            last_progress_at: None,
            duration_ms: None,
            tokens: None,
            tool_calls: None,
            error: None,
        }],
        logs: vec![],
        result_kind: None,
        result: None,
        error: None,
        resources: vec![],
        attempts: vec![],
        attempt_total_count: 0,
        journal: vec![],
        journal_total_count: 0,
        journal_started_count: 0,
        journal_result_count: 0,
    }
}

fn observed_models(entry: &TimelineEntry) -> Vec<String> {
    let TimelineBody::ToolUse { tool } = &entry.body else {
        panic!("expected the workflow row");
    };
    let ToolAction::Workflow { run: Some(run), .. } = &tool.action else {
        panic!("the workflow run hydrates");
    };
    run.workers[0].observed_models.clone()
}

/// As `timeline_page_visible`: a range read hydrates a Workflow run, and the
/// barrier keeps a Pending child's observed model out of it.
#[test]
fn a_range_read_keeps_a_pending_childs_profile_out_behind_the_barrier() {
    let mut root = Rows::new("root");
    root.prompt("Review everything");
    let workflow = root.tool_with(
        ToolAction::Workflow {
            name: Some("review".into()),
            path: None,
            arguments: None,
            objective: None,
            resume_id: None,
            background: true,
            task_id: None,
            run_id: Some("wf".into()),
            attempt: Some(1),
            callback_summary: None,
            callback_result: None,
            usage: None,
            run: None,
        },
        |_| {},
    );
    root.reply("Reviewed.");
    let mut child = Rows::keyed("child", "c");
    child.reply("Looked.");
    child.rows[0].model = Some("child-model".into());

    let mut store = Store::open_in_memory().unwrap();
    let mut ops = base_ops();
    ops.push(IngestOp::SessionMeta(session_row(
        "root",
        None,
        StreamState::Indexed,
    )));
    ops.push(IngestOp::SessionMeta(session_row(
        "child",
        Some("root"),
        StreamState::Pending,
    )));
    ops.push(IngestOp::WorkflowRun {
        session_id: "root".into(),
        run: Box::new(workflow_run("child")),
    });
    ops.extend(
        root.rows
            .iter()
            .chain(&child.rows)
            .map(|row| IngestOp::Message(Box::new(row.clone()))),
    );
    store
        .apply(&Batch {
            ops,
            ..Batch::default()
        })
        .unwrap();
    let conn = store.conn();

    let hidden = queries::timeline_range_visible(conn, "root", 0, 2, None, 10, true).unwrap();
    assert!(observed_models(&hidden[usize::try_from(workflow).unwrap()]).is_empty());
    let shown = queries::timeline_range_visible(conn, "root", 0, 2, None, 10, false).unwrap();
    assert_eq!(
        observed_models(&shown[usize::try_from(workflow).unwrap()]),
        ["child-model"]
    );
    assert_eq!(
        shown,
        queries::timeline_page_visible(conn, "root", None, 10, false).unwrap()
    );
    assert_eq!(
        hidden,
        queries::timeline_page_visible(conn, "root", None, 10, true).unwrap()
    );
}

/// The read's first promise: a 10,000-row session of 500 turns opens on its
/// newest 20 turns in one call.
#[test]
fn a_ten_thousand_row_session_opens_on_its_newest_twenty_turns_in_one_call() {
    let mut rows = Rows::new("s1");
    for turn in 0..500 {
        rows.prompt(&format!("Step {turn}"));
        for _ in 0..16 {
            rows.shell();
        }
        rows.thinking();
        rows.reply("Done.");
        rows.end(TurnEndOutcome::Finished, None);
    }
    assert_eq!(rows.rows.len(), 10_000);
    let store = store_of(&rows);

    let window = turn_page(store.conn(), "s1", None, None, 20).unwrap();
    assert!(window.more_before);
    assert_eq!(
        window
            .turns
            .iter()
            .map(|turn| turn.first_ordinal)
            .collect::<Vec<_>>(),
        (480..500).map(|turn| turn * 20).collect::<Vec<_>>()
    );
    for turn in &window.turns {
        assert_eq!(turn.last_ordinal, turn.first_ordinal + 19);
        assert_eq!((turn.tools, turn.thoughts), (16, 1));
        assert_eq!(shape(turn).len(), 2);
        assert_eq!(turn.outcome.state, TurnState::Finished);
    }
}

/// Every run of digits read as one `0`.
fn without_digits(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_digits = false;
    for c in text.chars() {
        if !c.is_ascii_digit() {
            out.push(c);
        } else if !in_digits {
            out.push('0');
        }
        in_digits = c.is_ascii_digit();
    }
    out
}

/// The read's second promise: a turn whose run holds 2,000 tool rows is sent
/// closed at the size of a turn whose run holds 2.
#[test]
fn a_turn_of_two_thousand_tool_rows_is_sent_as_a_turn_of_two() {
    let mut rows = Rows::new("s1");
    for size in [2_000, 2] {
        rows.prompt("Run every check");
        for _ in 0..size {
            rows.shell();
        }
        rows.reply("All green.");
        rows.end(TurnEndOutcome::Finished, None);
    }
    let store = store_of(&rows);
    let turns = all_turns(&store, "s1");
    let [large, small] = &turns[..] else {
        panic!("two turns");
    };
    assert_eq!((large.tools, small.tools), (2_000, 2));

    let large = serde_json::to_string(large).unwrap();
    let small = serde_json::to_string(small).unwrap();
    assert_eq!(without_digits(&large), without_digits(&small));
    assert!(
        large.len() < small.len() + 64,
        "{} {}",
        large.len(),
        small.len()
    );
}
