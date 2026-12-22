//! Wire-stability goldens: the serialized JSON of every wire type, pinned.
//! The TypeScript bindings regenerate from these Rust types, but nothing
//! else fails when a serde rename silently breaks every deployed client —
//! this does. If this test fails, the wire changed: either revert the
//! accidental break, or bump `PROTOCOL_VERSION` deliberately and refresh
//! the golden with `UPDATE_WIRE_GOLDEN=1 cargo test -p rosetta-protocol`.

use rosetta_core::TaskStatus;
use rosetta_core::html_artifacts::{
    HTML_MEDIA_TYPE, HtmlArtifactAvailability, HtmlArtifactPublication,
};
use rosetta_core::timeline::{
    ArtifactKind, CanonicalText, CollaborationChannel, CollaborationEvent, CollaborationEventKind,
    CollaborationStatus, CorrelationDerivation, GroupDerivation, GroupKind, NativeToolRef, Notice,
    ParticipantColor, Provenance, ResponseGroup, ShellOutcome, StatusBasis, TaskOp, TaskSnapshot,
    TaskSnapshotItem, TimelineBody, TimelineEntry, TimelineGroup, ToolAction, ToolActionKind,
    ToolCorrelation, ToolInteraction, ToolStatus, ToolStatusFact, TurnEndOutcome,
    WorkflowRunStatus,
};
use rosetta_protocol::{
    ActivityResponse, ActivitySession, DayUsageResponse, ModelHour, PriceBook, PricingResponse,
    PricingSource, SessionActivity, Spend, SpendFigure, SpendKind, SpendKinds, SpendMember,
    SpendModel, SpendPrices, SpendResponse, SpendSession, SpendStep, SpendTokens, TurnGap,
    TurnSpan, UnpricedModel, UsageCost,
};
use rosetta_protocol::{
    ApiError, BackfillState, BoostRequest, BoostResponse, CollaborationTimeline, CommandResponse,
    ContributionResponse, ContributionRow, DaemonMemory, DaemonStatus, DaemonStorage,
    DiscoveriesResponse, DiscoveryRow, EnableRequest, EnableResponse, ErrorCode, HeatmapDay,
    HeatmapResponse, HourTotal, HubStatus, IngestPhase, IngestProgress, ModelDay, Mutation,
    PROTOCOL_VERSION, ProjectBackfill, ProjectRow, ProjectsResponse, ResponseRuntime,
    RuntimeBackfill, RuntimeIngestStatus, RuntimeProvenance, RuntimeRow, RuntimesResponse,
    SearchHit, SearchReadiness, SearchRequest, SearchResponse, SearchState, ServerFrame,
    SessionResponse, SessionRole, SessionRow, SessionsResponse, Stamp, StatusResponse, StreamState,
    TimelineEntryResponse, TimelineMeta, TimelineMetaArtifact, TimelineMetaArtifactSource,
    TimelineMetaPlan, TimelineMetaPlanSource, TimelineMetaTask, TimelineMetaWorkflow, TimelinePage,
    TokenSnapshot, UsageResponse,
};
use rosetta_protocol::{
    ArtifactEntry, ArtifactExportRequest, ArtifactExportResponse, ArtifactListRequest,
    ArtifactPage, ExportEnvironment, ExportMethod, ExportShell, ExportedObject, ExportedShell,
};
use rosetta_protocol::{
    ContextEntry, ContextEntryKind, ContextItem, ContextPart, ContextPartId, ContextReading,
    ContextScope, ContextServerState, ContextUnavailable, SessionContextResponse,
};
use rosetta_protocol::{
    ConversationTurn, DeleteStoreResponse, KindCount, LegacyState, LegacyStore, McpCalls,
    ReloadResponse, ReloadedStore, SelectedSession, SelectionState, SessionSource,
    SessionSourcesResponse, SplitState, StoreChange, StoreRow, StoreSession, StoreSessionsResponse,
    StoreSource, StoreSourceState, StoreSplit, StoreState, StoreStatus, StoresResponse, TurnMark,
    TurnOutcome, TurnOutline, TurnPage, TurnPart, TurnRun, TurnState,
};

const GOLDEN_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/wire.json");

fn html_artifact() -> ArtifactEntry {
    ArtifactEntry {
        publication: HtmlArtifactPublication {
            id: "a".repeat(64),
            artifact_id: "b".repeat(64),
            session_id: "s1".into(),
            timeline_id: "artifact-message-1".into(),
            title: "Checkout design review".into(),
            filename: "checkout.html".into(),
            path: Some("/tmp/checkout.html".into()),
            url: Some("https://claude.ai/code/artifact/review".into()),
            native_id: Some("review".into()),
            version: Some("2".into()),
            published_at: Some(3_608_000),
            source_offset: 4096,
            description: Some("Two checkout flows to compare".into()),
            dropped_files: Some(2),
            icon: Some("chart".into()),
        },
        availability: HtmlArtifactAvailability::Captured,
        captured_at: Some(3_700_000),
        recovered_from: Some("/archive/checkout.html".into()),
        asset: Some(
            rosetta_core::ProjectionAsset::new(HTML_MEDIA_TYPE, b"<h1>Review</h1>".to_vec())
                .unwrap()
                .reference(),
        ),
        agent: "claude-code".into(),
        session_title: Some("Review checkout".into()),
        project_id: Some("p1".into()),
        project_name: Some("Rosetta".into()),
        presentations: 2,
    }
}

#[cfg(feature = "ts")]
#[test]
fn export_artifact_wire_bindings() {
    use ts_rs::TS;
    let config = ts_rs::Config::from_env();
    ArtifactPage::export_all(&config).unwrap();
    ArtifactListRequest::export_all(&config).unwrap();
}

fn runtime_row() -> RuntimeRow {
    RuntimeRow {
        id: "rt1".into(),
        kind: "claude-code".into(),
        data_root: "~/.claude".into(),
        enabled: true,
        account: Some(serde_json::json!({"email": "user@example.com"})),
        config: Some(serde_json::json!({"theme": "dark"})),
        skills: Some(serde_json::json!(["review"])),
        versions_seen: Some(serde_json::json!(["2.1.240"])),
        discovered_at: 1_000,
        label: None,
        provenance: Default::default(),
    }
}

/// A supervisor-enrolled runtime of the same kind (2026-09-12): an absolute
/// identity root, and the two serve-time fields only such a row carries.
fn enrolled_runtime_row() -> RuntimeRow {
    RuntimeRow {
        id: "rt-kim".into(),
        kind: "claude-code".into(),
        data_root: "/users/u1/agents/roots/claude-code/9a3d".into(),
        enabled: true,
        account: None,
        config: None,
        skills: None,
        versions_seen: None,
        discovered_at: 2_000,
        label: Some("Kim".into()),
        provenance: RuntimeProvenance::Enrolled,
    }
}

fn project_row() -> ProjectRow {
    ProjectRow {
        id: "p1".into(),
        name: "rosetta".into(),
        root_paths: vec!["/w/rosetta".into()],
        git_repo: Some("git@example.com:w/rosetta.git".into()),
    }
}

fn session_row() -> SessionRow {
    SessionRow {
        id: "s1".into(),
        native_session_id: "native-s1".into(),
        runtime_id: "rt1".into(),
        project_id: Some("p1".into()),
        cwd: Some("/w/rosetta".into()),
        parent_session_id: Some("s0".into()),
        delegation: None,
        root_session_id: "s0".into(),
        role: SessionRole::Subagent,
        title: Some("Named".into()),
        summary: Some("A summary".into()),
        started_at: 10_000,
        updated_at: 20_000,
        activity: Some(rosetta_protocol::SessionActivity {
            first_at: 11_000,
            last_at: 19_000,
        }),
        stream_state: StreamState::Streaming,
    }
}

fn tool_interaction() -> ToolInteraction {
    ToolInteraction {
        attachments: vec![rosetta_core::timeline::AttachmentRef::new(
            "tool-image-1",
            rosetta_core::timeline::AttachmentKind::Image,
            rosetta_core::timeline::AttachmentSource::Asset {
                asset: {
                    let mut asset = rosetta_core::ProjectionAsset::new(
                        "image/webp",
                        b"golden tool image".to_vec(),
                    )
                    .unwrap();
                    asset.image_variants = rosetta_core::assets::ImageVariant::DERIVED
                        .into_iter()
                        .map(|variant| rosetta_core::assets::ImageVariantBytes {
                            variant,
                            bytes: format!("golden tool {}", variant.name()).into_bytes(),
                        })
                        .collect();
                    asset.reference()
                },
            },
        )],
        correlation: ToolCorrelation {
            key: "toolu_1".into(),
            derivation: CorrelationDerivation::NativeId,
        },
        native: NativeToolRef {
            id: Some("toolu_1".into()),
            namespace: None,
            name: "Bash".into(),
            provider: None,
        },
        status: ToolStatusFact {
            value: ToolStatus::Succeeded,
            basis: StatusBasis::NativeTerminalRecord,
        },
        action: ToolAction::Shell {
            command: CanonicalText::inline("one").unwrap(),
            source_truncated: true,
            cwd: None,
            timeout_ms: None,
            background: false,
            outcome: Some(ShellOutcome {
                exit_code: Some(0),
                signal: None,
                process_id: None,
            }),
        },
        failure: None,
        timing: None,
    }
}

fn task_action() -> ToolAction {
    ToolAction::Task {
        operation: TaskOp::Update,
        task_id: Some("T-1".into()),
        subject: Some("Ship the task board".into()),
        description: None,
        status: Some(TaskStatus::Completed),
        owner: Some("architect".into()),
        blocker_ids: vec![],
        snapshot: Some(TaskSnapshot {
            tasks: vec![TaskSnapshotItem {
                task_id: "T-1".into(),
                subject: Some("Ship the task board".into()),
                status: Some(TaskStatus::Completed),
                owner: Some("architect".into()),
                blocker_ids: vec![],
            }],
            total_count: 1,
        }),
    }
}

fn timeline_entry() -> TimelineEntry {
    TimelineEntry {
        timeline_id: "t1".into(),
        session_id: "s1".into(),
        ordinal: 7,
        group: TimelineGroup {
            id: "turn-1".into(),
            kind: GroupKind::HumanTurn,
            derivation: GroupDerivation::Native,
        },
        response: Some(ResponseGroup {
            id: "response-1".into(),
            derivation: GroupDerivation::Native,
        }),
        block_index: Some(0),
        native_id: Some("u1".into()),
        parent_native_id: Some("u0".into()),
        at: Some(3_600_000),
        model: Some("claude-opus-5".into()),
        effort: Some("high".into()),
        body: TimelineBody::ToolUse {
            tool: Box::new(tool_interaction()),
        },
        parent_tool_native_id: Some("toolu_0".into()),
        usage: TokenSnapshot {
            input: Some(10),
            output: Some(5),
            cache_read: Some(3),
            cache_write: Some(2),
            thinking: Some(1),
            cache_write_1h: Some(4),
            web_searches: Some(1),
            service_tier: Some(rosetta_core::ServiceTier::Standard),
            route: Some("openrouter".into()),
            billed_pico_usd: Some(1_250_000),
            scope: rosetta_core::UsageScope::Request,
            requests: None,
        },
        cost: Some(UsageCost::Unpriced {
            reason: "unknown_model".into(),
        }),
        provenance: Provenance {
            agent_version: Some("2.1.240".into()),
            src_cursor: Some(4),
            src_offset: Some(1024),
        },
    }
}

fn command_output_entry() -> TimelineEntry {
    TimelineEntry {
        timeline_id: "t-command-output".into(),
        session_id: "s1".into(),
        ordinal: 8,
        group: TimelineGroup {
            id: "command-cycle".into(),
            kind: GroupKind::SystemCycle,
            derivation: GroupDerivation::Native,
        },
        response: None,
        block_index: None,
        native_id: Some("command-output-1".into()),
        parent_native_id: Some("command-1".into()),
        at: Some(3_700_000),
        model: None,
        effort: None,
        body: TimelineBody::Notice {
            notice: Notice::CommandOutput {
                output: CanonicalText::inline("Set model to Fable 5.1").unwrap(),
            },
        },
        parent_tool_native_id: None,
        usage: TokenSnapshot::default(),
        cost: None,
        provenance: Provenance {
            agent_version: Some("2.1.240".into()),
            src_cursor: Some(4),
            src_offset: Some(2048),
        },
    }
}

fn collaboration_entry() -> TimelineEntry {
    TimelineEntry {
        timeline_id: "team-report-1".into(),
        session_id: "s1".into(),
        ordinal: 9,
        group: TimelineGroup {
            id: "team-delivery-1".into(),
            kind: GroupKind::SystemCycle,
            derivation: GroupDerivation::Native,
        },
        response: None,
        block_index: None,
        native_id: Some("team-native-1".into()),
        parent_native_id: Some("team-parent-1".into()),
        at: Some(3_800_000),
        model: None,
        effort: None,
        body: TimelineBody::Collaboration {
            event: Box::new(CollaborationEvent {
                attachments: None,
                kind: CollaborationEventKind::Report,
                channel: CollaborationChannel::Team,
                sender: Some("w2-docs".into()),
                recipient: Some("coordinator".into()),
                team: Some("refinement".into()),
                color: Some(ParticipantColor::Green),
                summary: Some("design docs updated".into()),
                body: Some(CanonicalText::inline("All design deltas landed.").unwrap()),
                task_id: Some("task-2".into()),
                delivery_id: Some("delivery-2".into()),
                status: Some(CollaborationStatus::Completed),
                authored_at: Some(3_799_000),
                source_session_id: Some("team-member-s2".into()),
                source_response_id: Some("team-response-2".into()),
                work_start_timeline_id: Some("team-work-start".into()),
                work_end_timeline_id: Some("team-work-end".into()),
            }),
        },
        parent_tool_native_id: None,
        usage: TokenSnapshot::default(),
        cost: None,
        provenance: Provenance {
            agent_version: Some("2.1.240".into()),
            src_cursor: Some(4),
            src_offset: Some(3072),
        },
    }
}

fn search_state() -> SearchState {
    SearchState {
        readiness: SearchReadiness::CatchingUp,
        progress: None,
        projection_epoch: Some("epoch-1".into()),
        revision: Some(42),
    }
}

fn stamp() -> Stamp {
    Stamp { epoch: 9, seq: 3 }
}

fn timeline_meta() -> TimelineMeta {
    TimelineMeta {
        tasks: vec![TimelineMetaTask {
            id: "task-1".into(),
            subject: "Ship the work index".into(),
            status: Some(TaskStatus::Completed),
            started_at: Some(3_600_000),
            terminal_at: Some(3_610_000),
            timeline_id: Some("task-message-1".into()),
        }],
        workflows: vec![TimelineMetaWorkflow {
            id: "workflow-run-1".into(),
            name: "Review in parallel".into(),
            status: WorkflowRunStatus::Completed,
            started_at: Some(3_601_000),
            duration_ms: Some(8_000),
            worker_count: Some(3),
            child_session_ids: vec!["workflow-child-1".into()],
            timeline_id: Some("workflow-message-1".into()),
        }],
        plans: vec![
            TimelineMetaPlan {
                id: "revision:2".into(),
                name: "plan-r2.json".into(),
                updated_at: Some(3_605_000),
                byte_len: 128,
                source: TimelineMetaPlanSource::Revision { revision: 2 },
            },
            TimelineMetaPlan {
                id: "timeline:primary".into(),
                name: "Implementation plan.md".into(),
                updated_at: Some(3_606_000),
                byte_len: 96,
                source: TimelineMetaPlanSource::Timeline {
                    timeline_id: "plan-message-1".into(),
                },
            },
        ],
        artifacts: vec![
            TimelineMetaArtifact {
                id: "a".repeat(64),
                name: "Checkout design review".into(),
                artifact_kind: ArtifactKind::Document,
                created_at: Some(3_608_000),
                byte_len: Some(15),
                media_type: Some(HTML_MEDIA_TYPE.into()),
                source: TimelineMetaArtifactSource::HtmlPublication {
                    publication_id: "a".repeat(64),
                    timeline_id: "artifact-message-1".into(),
                    filename: "checkout.html".into(),
                    availability: HtmlArtifactAvailability::Captured,
                    url: Some("https://claude.ai/code/artifact/review".into()),
                },
            },
            TimelineMetaArtifact {
                id: "file:/w/rosetta/report.md".into(),
                name: "report.md".into(),
                artifact_kind: ArtifactKind::Document,
                created_at: Some(3_608_000),
                byte_len: None,
                media_type: Some("text/markdown".into()),
                source: TimelineMetaArtifactSource::TimelineFile {
                    timeline_id: "artifact-message-1".into(),
                    target_index: 0,
                    path: "/w/rosetta/report.md".into(),
                },
            },
            TimelineMetaArtifact {
                id: "asset:digest".into(),
                name: "preview.webp".into(),
                artifact_kind: ArtifactKind::Image,
                created_at: Some(3_609_000),
                byte_len: Some(42),
                media_type: Some("image/webp".into()),
                source: TimelineMetaArtifactSource::Asset {
                    asset: {
                        let mut asset = rosetta_core::ProjectionAsset::new(
                            "image/webp",
                            b"golden full image".to_vec(),
                        )
                        .unwrap();
                        asset.image_variants = rosetta_core::assets::ImageVariant::DERIVED
                            .into_iter()
                            .map(|variant| rosetta_core::assets::ImageVariantBytes {
                                variant,
                                bytes: format!("golden {}", variant.name()).into_bytes(),
                            })
                            .collect();
                        asset.reference()
                    },
                },
            },
        ],
    }
}

/// A turn's end, as an adapter projects it: a `system` row after the turn's
/// last row.
fn turn_ended_entry() -> TimelineEntry {
    TimelineEntry {
        timeline_id: "t-turn-end".into(),
        session_id: "s1".into(),
        ordinal: 10,
        group: TimelineGroup {
            id: "turn-end-1".into(),
            kind: GroupKind::SystemCycle,
            derivation: GroupDerivation::Native,
        },
        response: None,
        block_index: None,
        native_id: Some("api-error-1".into()),
        parent_native_id: Some("u1".into()),
        at: Some(3_900_000),
        model: None,
        effort: None,
        body: TimelineBody::Notice {
            notice: Notice::TurnEnded {
                outcome: TurnEndOutcome::Failed,
                reason: Some("API Error: 529 Overloaded".into()),
            },
        },
        parent_tool_native_id: None,
        usage: TokenSnapshot::default(),
        cost: None,
        provenance: Provenance {
            agent_version: Some("2.1.240".into()),
            src_cursor: Some(4),
            src_offset: Some(4096),
        },
    }
}

/// One row of a turn: the prompt (a `user` row) or the reply (an `agent` row).
fn turn_row(timeline_id: &str, ordinal: i64, at: i64, body: TimelineBody) -> TimelineEntry {
    let prompt = matches!(body, TimelineBody::User { .. });
    TimelineEntry {
        timeline_id: timeline_id.into(),
        session_id: "s1".into(),
        ordinal,
        group: TimelineGroup {
            id: if prompt { "t-41" } else { "t-41-cycle" }.into(),
            kind: if prompt {
                GroupKind::HumanTurn
            } else {
                GroupKind::AgentCycle
            },
            derivation: GroupDerivation::Native,
        },
        response: (!prompt).then(|| ResponseGroup {
            id: "response-46".into(),
            derivation: GroupDerivation::Native,
        }),
        block_index: (!prompt).then_some(0),
        native_id: Some(format!("native-{timeline_id}")),
        parent_native_id: None,
        at: Some(at),
        model: (!prompt).then(|| "claude-opus-5".into()),
        effort: None,
        body,
        parent_tool_native_id: None,
        usage: TokenSnapshot::default(),
        cost: None,
        provenance: Provenance {
            agent_version: Some("2.1.240".into()),
            src_cursor: Some(7),
            src_offset: Some(ordinal * 100),
        },
    }
}

/// Two calls on an MCP server, and the run's tool rows by canonical kind.
fn notes_digest() -> (Vec<McpCalls>, Vec<KindCount>) {
    (
        vec![McpCalls {
            server: "notes".into(),
            calls: 2,
        }],
        vec![
            KindCount {
                kind: ToolActionKind::FileChange,
                count: 2,
            },
            KindCount {
                kind: ToolActionKind::Shell,
                count: 5,
            },
        ],
    )
}

/// A closed turn: its prompt, one run of nine tools (two of them on an MCP
/// server) and its reply, finished.
fn finished_turn() -> ConversationTurn {
    let (mcp, kinds) = notes_digest();
    ConversationTurn {
        key: "t-41".into(),
        session_id: "s1".into(),
        first_ordinal: 812,
        last_ordinal: 847,
        prompt: Some(turn_row(
            "t-41",
            812,
            1_764_099_950_000,
            TimelineBody::User {
                text: Some(CanonicalText::inline("Add a notes tool and wire it in").unwrap()),
                attachments: vec![],
            },
        )),
        parts: vec![
            TurnPart::Run {
                run: TurnRun {
                    first_ordinal: 813,
                    last_ordinal: 845,
                    first_at: Some(1_764_099_960_000),
                    last_at: Some(1_764_099_990_000),
                    tools: 9,
                    mcp: mcp.clone(),
                    kinds: kinds.clone(),
                    thoughts: 3,
                    failed: 0,
                    running: 0,
                    media: vec![],
                    media_omitted: 0,
                },
            },
            TurnPart::Reply {
                row: Box::new(turn_row(
                    "t-46",
                    846,
                    1_764_100_000_000,
                    TimelineBody::Agent {
                        text: Some(CanonicalText::inline("The notes tool is in.").unwrap()),
                        attachments: vec![],
                        citations: vec![],
                    },
                )),
            },
        ],
        parts_omitted: 0,
        tools: 9,
        mcp,
        kinds,
        thoughts: 3,
        failed: 0,
        running: 0,
        first_at: Some(1_764_099_950_000),
        last_at: Some(1_764_100_000_000),
        outcome: TurnOutcome {
            state: TurnState::Finished,
            reason: None,
            at: Some(1_764_100_000_000),
        },
    }
}

/// The session's newest turn while its agent works: one tool still running,
/// no reply yet, no recorded end.
fn open_turn() -> ConversationTurn {
    ConversationTurn {
        key: "t-48".into(),
        session_id: "s1".into(),
        first_ordinal: 848,
        last_ordinal: 849,
        prompt: Some(turn_row(
            "t-48",
            848,
            1_764_100_100_000,
            TimelineBody::User {
                text: Some(CanonicalText::inline("Now run the tests").unwrap()),
                attachments: vec![],
            },
        )),
        parts: vec![TurnPart::Run {
            run: TurnRun {
                first_ordinal: 849,
                last_ordinal: 849,
                first_at: Some(1_764_100_101_000),
                last_at: Some(1_764_100_101_000),
                tools: 1,
                mcp: vec![],
                kinds: vec![KindCount {
                    kind: ToolActionKind::Shell,
                    count: 1,
                }],
                thoughts: 0,
                failed: 0,
                running: 1,
                media: vec![],
                media_omitted: 0,
            },
        }],
        parts_omitted: 0,
        tools: 1,
        mcp: vec![],
        kinds: vec![KindCount {
            kind: ToolActionKind::Shell,
            count: 1,
        }],
        thoughts: 0,
        failed: 0,
        running: 1,
        first_at: Some(1_764_100_100_000),
        last_at: Some(1_764_100_101_000),
        outcome: TurnOutcome {
            state: TurnState::Open,
            reason: None,
            at: None,
        },
    }
}

fn turn_outline() -> TurnOutline {
    TurnOutline {
        session_id: "s1".into(),
        watermark: "3.9.120".into(),
        turns: vec![
            TurnMark {
                key: "t-38".into(),
                first_ordinal: 790,
                last_ordinal: 811,
                first_at: Some(1_764_099_000_000),
                last_at: Some(1_764_099_900_000),
                preview: Some("Read the failing test".into()),
                state: TurnState::CutOff,
                media: 1,
            },
            TurnMark {
                key: "t-41".into(),
                first_ordinal: 812,
                last_ordinal: 847,
                first_at: Some(1_764_099_950_000),
                last_at: Some(1_764_100_000_000),
                preview: Some("Add a notes tool and wire it in".into()),
                state: TurnState::Finished,
                media: 0,
            },
            TurnMark {
                key: "t-48".into(),
                first_ordinal: 848,
                last_ordinal: 849,
                first_at: Some(1_764_100_100_000),
                last_at: Some(1_764_100_101_000),
                preview: Some("Now run the tests".into()),
                state: TurnState::Open,
                media: 0,
            },
        ],
        withheld: false,
    }
}

/// `GET /api/stores`, value for value the example hosts mirror.
fn stores_response() -> StoresResponse {
    StoresResponse {
        format: 2,
        stores: vec![StoreRow {
            name: "beta".into(),
            state: StoreState::Live,
            named: true,
            sources: vec![StoreSource {
                kind: "claude-code".into(),
                root: Some("/srv/agents/p1/claude".into()),
                runtime_id: "9a…".into(),
                label: Some("One".into()),
                state: StoreSourceState::Active,
            }],
            sessions: 412,
            bytes: Some(52_428_800),
            measured_at: Some(1_764_100_000_000),
            canonical_ready: true,
            search: SearchState {
                readiness: SearchReadiness::Ready,
                progress: None,
                projection_epoch: Some("…".into()),
                revision: Some(3),
            },
            error: None,
        }],
        legacy: Some(LegacyStore {
            state: LegacyState::Serving,
            bytes: Some(734_003_200),
        }),
        split: Some(StoreSplit {
            state: SplitState::Running,
            stores_done: 2,
            stores_total: 7,
            unassigned_sessions: 0,
        }),
    }
}

/// `GET /api/stores/{name}/sessions`, value for value the example hosts mirror.
fn store_sessions() -> StoreSessionsResponse {
    StoreSessionsResponse {
        name: "beta".into(),
        sessions: vec![StoreSession {
            kind: "claude-code".into(),
            root: Some("/srv/agents/p1/claude".into()),
            runtime_id: "9a…".into(),
            native_session_id: "5f0c2a9e-…".into(),
            session_id: "c41e…".into(),
            cwd: Some("/srv/work/app".into()),
            first_at: Some(1_764_090_000_000),
            last_at: Some(1_764_100_000_000),
            bytes: None,
        }],
        next: None,
    }
}

/// The three answers of `GET /api/session-sources`: the agent holds the
/// session, it does not, and the daemon cannot say.
fn session_sources() -> SessionSourcesResponse {
    SessionSourcesResponse {
        sources: [
            ("c41e…", Some(true)),
            ("7d02…", Some(false)),
            ("e9b3…", None),
        ]
        .into_iter()
        .map(|(session_id, present)| SessionSource {
            session_id: session_id.into(),
            present,
        })
        .collect(),
    }
}

fn context_entry(kind: ContextEntryKind, name: &str, tokens: Option<u64>) -> ContextEntry {
    ContextEntry {
        kind,
        name: name.into(),
        scope: None,
        tokens,
        state: None,
        holds: None,
    }
}

/// A window by part, with every word of the closed lists in it.
fn session_context() -> SessionContextResponse {
    use ContextEntryKind::{File, Section, Server, Skills};
    let server = |name: &str, state| ContextEntry {
        state: Some(state),
        ..context_entry(Server, name, None)
    };
    let skills = |name: &str, scope, tokens, folder: Option<&str>, held: &[&str]| ContextEntry {
        scope: Some(scope),
        holds: Some(
            held.iter()
                .map(|name| ContextItem {
                    name: (*name).into(),
                    tokens: None,
                    about: None,
                    path: folder.map(|folder| format!("{folder}/{name}/SKILL.md")),
                })
                .collect(),
        ),
        ..context_entry(Skills, name, tokens)
    };
    let part = |id, tokens: u64, entries| ContextPart {
        id,
        tokens: Some(tokens),
        count: None,
        entries,
    };
    SessionContextResponse::Read {
        reading: ContextReading {
            used_tokens: 61_240,
            window_tokens: 258_400,
            compacts_at_tokens: Some(244_800),
            parts: vec![
                part(
                    ContextPartId::System,
                    13_100,
                    vec![
                        context_entry(Section, "builtin-tools", Some(7_900)),
                        context_entry(Section, "system-prompt", Some(3_500)),
                        context_entry(Section, "other-instructions", Some(1_700)),
                    ],
                ),
                part(
                    ContextPartId::Mcp,
                    640,
                    vec![
                        ContextEntry {
                            holds: Some(vec![
                                ContextItem {
                                    name: "list_boards".into(),
                                    tokens: Some(240),
                                    about: Some("Every board, with who made it".into()),
                                    path: None,
                                },
                                ContextItem {
                                    name: "read_board".into(),
                                    tokens: Some(400),
                                    about: None,
                                    path: None,
                                },
                            ]),
                            ..context_entry(Server, "boards", Some(640))
                        },
                        server("mail", ContextServerState::NeedsAuth),
                        server("maps", ContextServerState::Pending),
                        server("paper", ContextServerState::Failed),
                        server("weather", ContextServerState::Disabled),
                    ],
                ),
                part(
                    ContextPartId::Skills,
                    900,
                    vec![
                        // Built in: there is no file to name.
                        skills(
                            "agent",
                            ContextScope::Agent,
                            Some(420),
                            None,
                            &["review", "loop"],
                        ),
                        skills(
                            "figures",
                            ContextScope::Plugin,
                            Some(280),
                            Some("/srv/agent/plugins/figures/skills"),
                            &["draw"],
                        ),
                        skills(
                            "user",
                            ContextScope::User,
                            Some(200),
                            Some("/srv/agent/skills"),
                            &["find-a-word"],
                        ),
                        // Held back until it is asked for: no figure.
                        skills(
                            "project",
                            ContextScope::Project,
                            None,
                            Some("/srv/work/app/.agents/skills"),
                            &["release"],
                        ),
                    ],
                ),
                part(
                    ContextPartId::Instructions,
                    2_600,
                    vec![
                        ContextEntry {
                            scope: Some(ContextScope::Project),
                            ..context_entry(File, "/srv/work/app/AGENTS.md", Some(2_100))
                        },
                        ContextEntry {
                            scope: Some(ContextScope::Managed),
                            ..context_entry(File, "/etc/agent/AGENTS.md", Some(500))
                        },
                    ],
                ),
                part(
                    ContextPartId::Conversation,
                    44_000,
                    vec![
                        context_entry(Section, "tool-results", Some(38_000)),
                        context_entry(Section, "tool-calls", Some(4_000)),
                        context_entry(Section, "reasoning", Some(1_200)),
                        context_entry(Section, "replies", Some(600)),
                        context_entry(Section, "your-messages", Some(200)),
                    ],
                ),
            ],
        },
    }
}

/// An agent that counts what a part holds and names none of it, says one
/// figure for the whole of another, and nothing of where it makes room.
fn session_context_counted() -> SessionContextResponse {
    let part = |id, tokens, count| ContextPart {
        id,
        tokens,
        count,
        entries: Vec::new(),
    };
    SessionContextResponse::Read {
        reading: ContextReading {
            used_tokens: 9_000,
            window_tokens: 200_000,
            compacts_at_tokens: None,
            parts: vec![
                part(ContextPartId::System, Some(4_000), None),
                part(ContextPartId::Mcp, Some(300), Some(2)),
                part(ContextPartId::Skills, None, Some(14)),
                part(ContextPartId::Instructions, None, None),
                part(ContextPartId::Conversation, Some(4_700), None),
            ],
        },
    }
}

/// Every reason there is no window to show.
fn session_context_unavailable() -> [SessionContextResponse; 4] {
    [
        (ContextUnavailable::Unsupported, false),
        (ContextUnavailable::Missing, true),
        (ContextUnavailable::Uncounted, true),
        (ContextUnavailable::Unreadable, true),
    ]
    .map(|(reason, retryable)| SessionContextResponse::Unavailable { reason, retryable })
}

/// `POST /api/enrollment/reload`, value for value the example hosts mirror.
fn reload_response() -> ReloadResponse {
    ReloadResponse {
        format: 2,
        stores: vec![
            ReloadedStore {
                name: "gamma".into(),
                change: StoreChange::Updated,
                sessions: None,
                bytes: None,
                removed: None,
            },
            ReloadedStore {
                name: "delta-g2".into(),
                change: StoreChange::Added,
                sessions: None,
                bytes: None,
                removed: None,
            },
            ReloadedStore {
                name: "delta".into(),
                change: StoreChange::Deleted,
                sessions: Some(1_842),
                bytes: Some(4_402_341_478),
                removed: Some(true),
            },
        ],
        selected: vec![SelectedSession {
            store: "gamma".into(),
            kind: "claude-code".into(),
            root: None,
            native_session_id: "5f0c2a9e-…".into(),
            session_id: "c41e…".into(),
            state: SelectionState::Listed,
        }],
        removed_sessions: 0,
        split: None,
    }
}

/// `POST /api/stores/{name}/delete`, value for value the example hosts mirror.
fn delete_store_response() -> DeleteStoreResponse {
    DeleteStoreResponse {
        deleted: "beta".into(),
        sessions: 412,
        bytes: Some(52_428_800),
        removed: true,
    }
}

/// A daemon serving two stores. One runtime has a source in each, so both of
/// its rows name their store; the top-level phase and readiness fold the
/// stores' (the first store that is not live gives the phase).
fn status_with_stores() -> StatusResponse {
    let live = |store: &str, ticks: u64, live_rows: u64| RuntimeIngestStatus {
        kind: "claude-code".into(),
        runtime_id: "rt-kim".into(),
        label: Some("Kim".into()),
        ticks,
        events: 0,
        polls: ticks / 4,
        rescans: 0,
        admissions: 0,
        live_rows,
        last_activity_ms: None,
        store: Some(store.into()),
    };
    let backfill = |store: &str, state: BackfillState, bytes_streamed: u64| RuntimeBackfill {
        kind: "claude-code".into(),
        runtime_id: "rt-kim".into(),
        label: Some("Kim".into()),
        state,
        files_total: 4,
        bytes_total: 65_536,
        files_skimmed: 4,
        bytes_streamed,
        sessions_total: 3,
        records: 120,
        admission_course: None,
        store: Some(store.into()),
    };
    StatusResponse {
        protocol_version: PROTOCOL_VERSION,
        schema_version: 16,
        canonical_ready: false,
        search: SearchState {
            readiness: SearchReadiness::Building,
            progress: None,
            projection_epoch: None,
            revision: None,
        },
        daemon: Some(DaemonStatus {
            started_at: 1_000,
            uptime_ms: 60_000,
            runtimes: vec![live("alpha", 40, 9), live("beta", 8, 0)],
            hub: HubStatus::default(),
            ingest: IngestProgress {
                phase: IngestPhase::Backfilling,
                run: None,
                metadata_ready_at: None,
                runtimes: vec![
                    backfill("alpha", BackfillState::Done, 65_536),
                    backfill("beta", BackfillState::Streaming, 16_384),
                ],
                projects: vec![],
            },
            storage: None,
            memory: None,
            stores: Some(vec![
                StoreStatus {
                    name: "alpha".into(),
                    state: StoreState::Live,
                    phase: IngestPhase::Live,
                    canonical_ready: true,
                    metadata_ready_at: Some(30_000),
                },
                StoreStatus {
                    name: "beta".into(),
                    state: StoreState::Building,
                    phase: IngestPhase::Backfilling,
                    canonical_ready: false,
                    metadata_ready_at: None,
                },
            ]),
        }),
        artifacts_revision: Some(7),
    }
}

/// Two sessions asked with everything: one with subagents on another model and
/// a web search, one on a model no price covers, whose cost is absent. The
/// first one's subagents are cut short: an answer names 40 before `others`.
fn spend_response() -> SpendResponse {
    let since = 1_798_000_020_000;
    // Costs in the order of the kinds: input, cache write, cache read, output,
    // other.
    let figure = |tokens: SpendTokens, costs: Option<[i64; 5]>| {
        let kind = |tokens, at: usize| SpendKind {
            tokens,
            cost_micro_usd: costs.map(|costs| costs[at]).or((tokens == 0).then_some(0)),
        };
        let prompt = tokens.input + tokens.cache_write + tokens.cache_write_1h + tokens.cache_read;
        SpendFigure {
            tokens,
            cost_micro_usd: costs.map(|costs| costs.iter().sum()),
            by_kind: Some(SpendKinds {
                input: kind(tokens.input, 0),
                cache_write: kind(tokens.cache_write + tokens.cache_write_1h, 1),
                cache_read: kind(tokens.cache_read, 2),
                output: kind(tokens.output + tokens.thinking, 3),
                other: kind(0, 4),
            }),
            unpriced_tokens: match costs {
                Some(_) => 0,
                None => prompt + tokens.output + tokens.thinking,
            },
            unrecorded_output: 0,
        }
    };
    let tokens = |input, cache_write, cache_read, output| SpendTokens {
        input,
        cache_write,
        cache_read,
        output,
        ..SpendTokens::default()
    };
    let step = |at_ms, tokens, figure: &SpendFigure, worked_ms| SpendStep {
        at_ms,
        tokens,
        cost_micro_usd: figure.cost_micro_usd,
        by_kind: figure.by_kind,
        worked_ms: Some(worked_ms),
    };
    let model = |model: &str, figure| SpendModel {
        model: model.into(),
        figure,
    };
    let member = |id: &str, model: &str, worked_ms, figure, steps| SpendMember {
        id: Some(id.into()),
        root: true,
        others: None,
        kind: None,
        model: Some(model.into()),
        worked_ms: Some(worked_ms),
        figure,
        steps: Some(steps),
    };
    let (opus, haiku) = ("claude-opus-5-5", "claude-haiku-4-5");
    let own = figure(
        SpendTokens {
            cache_write_1h: 10_000,
            ..tokens(2_000, 0, 100_000, 1_000)
        },
        Some([10_000, 100_000, 50_000, 25_000, 0]),
    );
    let explore = figure(
        tokens(500, 4_000, 20_000, 300),
        Some([500, 5_000, 2_000, 1_500, 10_000]),
    );
    let others = figure(tokens(100, 0, 1_000, 40), Some([100, 0, 100, 200, 0]));
    let subagents = figure(
        tokens(600, 4_000, 21_000, 340),
        Some([600, 5_000, 2_100, 1_700, 10_000]),
    );
    let whole = figure(
        SpendTokens {
            cache_write_1h: 10_000,
            ..tokens(2_600, 4_000, 121_000, 1_340)
        },
        Some([10_600, 105_000, 52_100, 26_700, 10_000]),
    );
    let nothing = figure(SpendTokens::default(), Some([0; 5]));
    let unpriced = figure(
        SpendTokens {
            thinking: 400,
            ..tokens(4_000, 0, 0, 600)
        },
        None,
    );
    let later = since + 30_000;
    SpendResponse {
        as_of_ms: since + 60_000,
        since_ms: since,
        until_ms: since + 60_000,
        step_ms: Some(30_000),
        prices: SpendPrices {
            name: "prices@2026-12-22+0123456789ab+calc3".into(),
            date: "2026-12-22".into(),
        },
        truncated: false,
        sessions: vec![
            SpendSession {
                id: "s1".into(),
                runtime: "claude-code".into(),
                first_ms: Some(since),
                last_ms: Some(since + 42_000),
                total: whole.clone(),
                window: whole,
                models: vec![model(opus, own.clone()), model(haiku, subagents.clone())],
                members: Some(vec![
                    member(
                        "s1",
                        opus,
                        42_000,
                        own.clone(),
                        vec![
                            step(since, 113_000, &own, 30_000),
                            step(later, 0, &nothing, 12_000),
                        ],
                    ),
                    SpendMember {
                        root: false,
                        kind: Some("Explore".into()),
                        ..member(
                            "s1-explore",
                            haiku,
                            10_000,
                            explore.clone(),
                            vec![step(later, 24_800, &explore, 10_000)],
                        )
                    },
                    SpendMember {
                        id: None,
                        root: false,
                        others: Some(3),
                        ..member(
                            "",
                            haiku,
                            5_000,
                            others.clone(),
                            vec![step(later, 1_140, &others, 5_000)],
                        )
                    },
                ]),
                worked_ms: Some(42_000),
                steps: Some(vec![
                    step(since, 113_000, &own, 30_000),
                    step(later, 25_940, &subagents, 12_000),
                ]),
            },
            SpendSession {
                id: "s2".into(),
                runtime: "antigravity".into(),
                first_ms: Some(since + 5_000),
                last_ms: Some(since + 9_000),
                total: unpriced.clone(),
                window: unpriced.clone(),
                models: vec![model("a-model-without-a-price", unpriced.clone())],
                members: Some(vec![member(
                    "s2",
                    "a-model-without-a-price",
                    4_000,
                    unpriced.clone(),
                    vec![step(since, 5_000, &unpriced, 4_000)],
                )]),
                worked_ms: Some(4_000),
                steps: Some(vec![step(since, 5_000, &unpriced, 4_000)]),
            },
        ],
    }
}

fn exemplars() -> serde_json::Value {
    let status = StatusResponse {
        protocol_version: PROTOCOL_VERSION,
        schema_version: 16,
        canonical_ready: true,
        search: search_state(),
        daemon: Some(DaemonStatus {
            started_at: 1_000,
            uptime_ms: 60_000,
            runtimes: vec![
                RuntimeIngestStatus {
                    kind: "claude-code".into(),
                    runtime_id: "rt1".into(),
                    label: None,
                    ticks: 100,
                    events: 5,
                    polls: 20,
                    rescans: 1,
                    admissions: 2,
                    live_rows: 12,
                    last_activity_ms: Some(50_000),
                    store: None,
                },
                RuntimeIngestStatus {
                    kind: "claude-code".into(),
                    runtime_id: "rt-kim".into(),
                    label: Some("Kim".into()),
                    ticks: 3,
                    events: 0,
                    polls: 1,
                    rescans: 0,
                    admissions: 0,
                    live_rows: 0,
                    last_activity_ms: None,
                    store: None,
                },
            ],
            hub: HubStatus {
                subscribers: 2,
                rings: 1,
                session_mutations: 12,
                meta_events: 4,
                resyncs: 1,
                rings_evicted: 0,
                overflow_rewarms: 0,
            },
            ingest: IngestProgress {
                run: Some(rosetta_protocol::Ingestion {
                    id: "ing_example".into(),
                    index_id: "idx_example".into(),
                    revision: 7,
                    state: rosetta_protocol::IngestionState::Paused,
                    phase: Some(rosetta_protocol::IngestionPhase::Capturing),
                    created_at: 1_000,
                    updated_at: 2_000,
                    progress_epoch: "ing_example:1".into(),
                    runtime_ids: vec!["rt1".into()],
                    allowed_actions: vec![rosetta_protocol::IngestionAction::Resume],
                    error: None,
                }),
                phase: IngestPhase::Backfilling,
                metadata_ready_at: None,
                runtimes: vec![
                    RuntimeBackfill {
                        kind: "claude-code".into(),
                        runtime_id: "rt1".into(),
                        label: None,
                        state: BackfillState::Streaming,
                        files_total: 1_209,
                        bytes_total: 2_147_483_648,
                        files_skimmed: 1_209,
                        bytes_streamed: 1_073_741_824,
                        sessions_total: 5_912,
                        records: 214_032,
                        admission_course: Some(rosetta_protocol::AdmissionCourse::PerTree),
                        store: None,
                    },
                    RuntimeBackfill {
                        kind: "claude-code".into(),
                        runtime_id: "rt-kim".into(),
                        label: Some("Kim".into()),
                        state: BackfillState::Queued,
                        files_total: 4,
                        bytes_total: 65_536,
                        files_skimmed: 0,
                        bytes_streamed: 0,
                        sessions_total: 0,
                        records: 0,
                        admission_course: None,
                        store: None,
                    },
                ],
                projects: vec![
                    ProjectBackfill {
                        project_id: Some("p1".into()),
                        sessions_total: 214,
                        sessions_done: 33,
                        bytes_total: 536_870_912,
                        bytes_streamed: 88_080_384,
                    },
                    ProjectBackfill {
                        project_id: None,
                        sessions_total: 12,
                        sessions_done: 12,
                        bytes_total: 1_048_576,
                        bytes_streamed: 1_048_576,
                    },
                ],
            },
            storage: Some(DaemonStorage {
                record_bytes: 3_700_000_000,
                archive_bytes: 0,
                search_bytes: 0,
                media_bytes: 342_000_000,
                measured_at: 59_000,
            }),
            memory: Some(DaemonMemory {
                footprint_bytes: 2_410_000_000,
                archive_bytes: Some(2_090_000_000),
            }),
            stores: None,
        }),
        artifacts_revision: Some(7),
    };
    let mutations = vec![
        Mutation::Message(Box::new(timeline_entry())),
        Mutation::Message(Box::new(command_output_entry())),
        Mutation::Message(Box::new(collaboration_entry())),
        Mutation::ToolUpdated {
            session_id: "s1".into(),
            timeline_id: "t1".into(),
            tool: Box::new(tool_interaction()),
            at: Some(3_700_000),
        },
        Mutation::Usage {
            session_id: "s1".into(),
            timeline_id: "t1".into(),
            ts: Some(3_600_000),
            model: Some("claude-opus-5".into()),
            tokens: Box::new(TokenSnapshot {
                input: Some(10),
                output: Some(5),
                ..TokenSnapshot::default()
            }),
            cost: Some(UsageCost::Priced {
                micro_usd: 175,
                long_context: false,
            }),
        },
        Mutation::SessionSwept {
            session_id: "s1".into(),
        },
        Mutation::TimelineMetaChanged {
            session_id: "s1".into(),
        },
        Mutation::Session(Box::new(session_row())),
        Mutation::Project(Box::new(project_row())),
        Mutation::Runtime(Box::new(runtime_row())),
        Mutation::ArtifactsChanged { revision: 7 },
        Mutation::UsageMoved {
            root_session_id: Some("s1".into()),
        },
        Mutation::UsageMoved {
            root_session_id: None,
        },
    ];
    let frames = vec![
        ServerFrame::Hello {
            protocol_version: PROTOCOL_VERSION,
            stamp: Some(stamp()),
        },
        ServerFrame::TimelineSnapshot {
            stamp: stamp(),
            entries: vec![timeline_entry(), collaboration_entry()],
            timeline_meta: timeline_meta(),
            cursor: None,
            watermark: "1.2.3".into(),
        },
        ServerFrame::TimelineMetaSnapshot {
            stamp: Some(stamp()),
            timeline_meta: timeline_meta(),
        },
        ServerFrame::CaughtUp { stamp: stamp() },
        ServerFrame::CollaborationSnapshot {
            entries: vec![collaboration_entry()],
            response_runtimes: vec![],
        },
        ServerFrame::ResponseRuntime {
            observation: ResponseRuntime {
                response_id: "r1".into(),
                model: Some("model".into()),
                effort: None,
            },
        },
        ServerFrame::MetaSnapshot {
            runtimes: vec![runtime_row()],
            projects: vec![project_row()],
            sessions: vec![session_row()],
            artifacts_revision: Some(7),
        },
        ServerFrame::Mutation {
            stamp: Some(stamp()),
            mutation: Mutation::SessionSwept {
                session_id: "s1".into(),
            },
        },
        ServerFrame::Resync,
        ServerFrame::Error {
            error: ApiError {
                details: None,
                code: ErrorCode::Internal,
                message: "boom".into(),
            },
        },
    ];
    let mut wire = serde_json::json!({
        "protocol_version": PROTOCOL_VERSION,
        "status": status,
        "runtimes": RuntimesResponse { runtimes: vec![runtime_row(), enrolled_runtime_row()] },
        "projects": ProjectsResponse { projects: vec![project_row()] },
        "sessions": SessionsResponse { sessions: vec![session_row()] },
        "session": SessionResponse { session: session_row() },
        "artifact_request": ArtifactListRequest {
            q: Some("checkout".into()), agent: Some("claude-code".into()), project: Some("p1".into()),
            artifact_id: None, cursor: None, limit: Some(50),
        },
        "artifact_page": ArtifactPage { entries: vec![html_artifact()], next_cursor: Some("opaque".into()), canonical_ready: true },
        "artifact_export_request": ArtifactExportRequest { into: "/exports/s1/review".into(), shell: None },
        "artifact_export_request_room": ArtifactExportRequest {
            into: "/exports/s1/review-room".into(),
            shell: Some(ExportShell::Room),
        },
        "artifact_export_response": ArtifactExportResponse {
            page: ExportedObject { path: "index.html".into(), blake3: "c".repeat(64), bytes: 15 },
            members: Vec::new(),
            captured_at: Some(3_700_000),
            method: ExportMethod::Link,
            environment: ExportEnvironment::room(),
            shell: None,
        },
        "artifact_export_response_room": ArtifactExportResponse {
            page: ExportedObject { path: "index.html".into(), blake3: "d".repeat(64), bytes: 1_234 },
            members: Vec::new(),
            captured_at: None,
            method: ExportMethod::Copy,
            environment: ExportEnvironment::room(),
            shell: Some(ExportedShell {
                version: rosetta_core::html_artifacts::SHELL_VERSION.into(),
                source_blake3: "c".repeat(64),
                hosts: rosetta_core::html_artifacts::SHELL_HOSTS.all().into_iter().map(str::to_owned).collect(),
            }),
        },
        "timeline_page": TimelinePage {
            watermark: "1.2.3".into(),
            entries: vec![timeline_entry(), collaboration_entry()],
            cursor: Some("{\"session_id\":\"s1\",\"before\":7,\"watermark\":\"1.2.3\"}".into()),
        },
        "collaboration_timeline": CollaborationTimeline {
            entries: vec![collaboration_entry()],
            response_runtimes: vec![ResponseRuntime {
                response_id: "response-team-1".into(),
                model: Some("claude-opus-4-1".into()),
                effort: Some("high".into()),
            }],
        },
        "timeline_entry": TimelineEntryResponse { entry: timeline_entry(), watermark: "1.2.3".into() },
        "task_action": task_action(),
        "command": CommandResponse { command: "printf 'full source'".into() },
        "search_request": SearchRequest {
            q: "needle".into(),
            limit: Some(50),
            session: Some("s1".into()),
            sessions: Some("s1,s1c".into()),
            prefix: Some(true),
            runtime: Some("rt1".into()),
            agent: Some("claude-code".into()),
            project: Some("p1".into()),
            kind: Some("tool_use".into()),
            is_error: Some(false),
            after_ts: Some(1),
            before_ts: Some(2),
        },
        "search_response": SearchResponse {
            state: search_state(),
            hits: vec![SearchHit {
                timeline_id: "t1".into(),
                session_id: "s1".into(),
                kind: "user".into(),
                at: Some(1),
                snippet: "[needle] in a haystack".into(),
                score: -1.5,
            }],
        },
        "search_readiness": [
            SearchReadiness::Ready,
            SearchReadiness::Building,
            SearchReadiness::CatchingUp,
            SearchReadiness::Stale,
            SearchReadiness::Failed,
        ],
        "error_codes": [
            ErrorCode::IncompatibleProtocol,
            ErrorCode::NotFound,
            ErrorCode::BadRequest,
            ErrorCode::NotReady,
            ErrorCode::CursorExpired,
            ErrorCode::ExportConflict,
            ErrorCode::Internal,
        ],
        "heatmap": HeatmapResponse {
            days: vec![HeatmapDay {
                day: "2026-08-26".into(),
                tokens: 123,
                spend: Spend {
                    cost_micro_usd: Some(4_210),
                    billed_micro_usd: None,
                    unpriced_tokens: 23,

                    unrecorded_output: 0,
                    reported_cost_adjustment_micro_usd: 0,
                },
            }],
        },
        "usage": UsageResponse {
            models: vec![
                ModelDay {
                    day: "2026-08-26".into(),
                    model: "claude-opus-5".into(),
                    tokens: 100,
                    spend: Spend {
                        cost_micro_usd: Some(4_210),
                        billed_micro_usd: None,
                        unpriced_tokens: 0,

                        unrecorded_output: 0,
                    reported_cost_adjustment_micro_usd: 0,
                    },
                },
                ModelDay {
                    day: "2026-08-26".into(),
                    model: "unknown".into(),
                    tokens: 23,
                    spend: Spend {
                        cost_micro_usd: None,
                        billed_micro_usd: None,
                        unpriced_tokens: 23,

                        unrecorded_output: 0,
                    reported_cost_adjustment_micro_usd: 0,
                    },
                },
            ],
            hours: vec![HourTotal {
                hour: 15,
                tokens: 123,
                spend: Spend::default(),
            }],
        },
        "day_usage": DayUsageResponse {
            day: "2026-09-30".into(),
            models: vec![ModelHour { hour: 16, model: "claude-opus-5-5".into(), tokens: 123 }],
        },
        "activity": ActivityResponse {
            since_ms: 1_791_460_800_000,
            until_ms: 1_791_547_200_000,
            gap_ms: 900_000,
            sessions: vec![ActivitySession {
                // a top-level session: the route answers roots only
                session: SessionRow {
                    parent_session_id: None,
                    root_session_id: "s1".into(),
                    role: SessionRole::Main,
                    activity: Some(SessionActivity {
                        first_at: 1_791_536_400_000,
                        last_at: 1_791_545_400_000,
                    }),
                    ..session_row()
                },
                turns: vec![
                    TurnSpan {
                        group_id: "g1".into(),
                        kind: GroupKind::HumanTurn,
                        first_at: 1_791_536_400_000,
                        last_at: 1_791_540_000_000,
                        gaps: vec![TurnGap {
                            from_ms: 1_791_537_000_000,
                            to_ms: 1_791_539_400_000,
                        }],
                    },
                    TurnSpan {
                        group_id: "g2".into(),
                        kind: GroupKind::AgentCycle,
                        first_at: 1_791_544_000_000,
                        last_at: 1_791_545_400_000,
                        gaps: vec![],
                    },
                ],
                turns_withheld: false,
            }],
            truncated: false,
        },
        "spend": spend_response(),
        "ingest_phases": [
            IngestPhase::Discovering,
            IngestPhase::AwaitingConsent,
            IngestPhase::Backfilling,
            IngestPhase::MetadataReady,
            IngestPhase::Restoring,
            IngestPhase::Finalizing,
            IngestPhase::Publishing,
            IngestPhase::Live,
        ],
        "discoveries": DiscoveriesResponse {
            discoveries: vec![DiscoveryRow {
                kind: "claude-code".into(),
                data_root: "~/.claude".into(),
                installed: true,
                files: 1_209,
                sessions: Some(1_204),
                conversations: Some(353),
                held: Some(312),
                bytes: 2_147_483_648,
                newest_modified_ms: 1_000,
                enabled: false,
            }, DiscoveryRow {
                kind: "hermes".into(),
                data_root: "~/.hermes".into(),
                installed: true,
                files: 3,
                sessions: None,
                conversations: None,
                held: None,
                bytes: 4_096,
                newest_modified_ms: 1_000,
                enabled: false,
            }],
        },
        "enable_request": EnableRequest { kinds: vec!["claude-code".into()] },
        "enable_response": EnableResponse { enabled: vec!["claude-code".into()] },
        "boost_request": BoostRequest { session_id: "s1".into() },
        "boost_response": BoostResponse { queued: true },
        "contribution": ContributionResponse {
            rows: vec![ContributionRow {
                session_id: "s1".into(),
                project_id: Some("p1".into()),
                tokens: 5,
                spend: Spend {
                    cost_micro_usd: Some(88),
                    billed_micro_usd: Some(12),
                    unpriced_tokens: 0,

                    unrecorded_output: 0,
                    reported_cost_adjustment_micro_usd: 0,
                },
                commits: 1,
                edits: 2,
                loc: 30,
                messages: 41,
            }],
        },
        "pricing": PricingResponse {
            basis: "list_price_equivalent".into(),
            catalog_version: "prices@2026-12-22T06:00:00Z+45948abf9132+calc3".into(),
            projection_version: Some("prices@2026-12-22T06:00:00Z+45948abf9132+calc3".into()),
            book: Some(PriceBook {
                version: "prices@2026-12-22T06:00:00Z+45948abf9132+calc3".into(),
                date: "2026-12-22T06:00:00Z".into(),
                built_in: false,
            }),
            models: 400,
            sources: vec![PricingSource {
                name: "pydantic/genai-prices".into(),
                url: "https://github.com/pydantic/genai-prices".into(),
                revision: "02cb80a15dcea25ca66c76321f6cfdcc635d81fb".into(),
                sha256: "71d66c12".into(),
                license: "MIT".into(),
            }],
            unpriced: vec![UnpricedModel {
                model: "claude-opus-5-5".into(),
                reason: "unknown_model".into(),
                tokens: 3_488_371_239,
                first_hour_ms: 1_790_096_400_000,
                last_hour_ms: 1_790_190_000_000,
            }],
        },
        "mutations": mutations,
        "frames": frames,
    });
    // The turn read and the stores, outside the macro above (its expansion
    // has a recursion limit). The rendered object is ordered by key either way.
    let turn_frames = [
        ServerFrame::TurnsSnapshot {
            stamp: stamp(),
            session_id: "s1".into(),
            turns: vec![finished_turn()],
            watermark: "3.9.120".into(),
            more_before: true,
            withheld: false,
        },
        ServerFrame::TurnChanged {
            stamp: Some(stamp()),
            turn: Box::new(open_turn()),
        },
    ];
    let turn_page = TurnPage {
        session_id: "s1".into(),
        watermark: "3.9.120".into(),
        turns: vec![finished_turn()],
        more_before: true,
        withheld: false,
    };
    let added = [
        ("turn_ended_notice", to_value(turn_ended_entry())),
        ("turn_page", to_value(turn_page)),
        ("turn_outline", to_value(turn_outline())),
        ("turn_frames", to_value(turn_frames)),
        ("stores_response", to_value(stores_response())),
        ("store_sessions", to_value(store_sessions())),
        ("reload_response", to_value(reload_response())),
        ("delete_store_response", to_value(delete_store_response())),
        ("status_stores", to_value(status_with_stores())),
        ("session_sources", to_value(session_sources())),
        ("session_context", to_value(session_context())),
        (
            "session_context_counted",
            to_value(session_context_counted()),
        ),
        (
            "session_context_unavailable",
            to_value(session_context_unavailable()),
        ),
    ];
    let object = wire.as_object_mut().expect("the exemplars are an object");
    for (key, value) in added {
        assert!(object.insert(key.into(), value).is_none(), "{key} is new");
    }
    wire
}

fn to_value(value: impl serde::Serialize) -> serde_json::Value {
    serde_json::to_value(value).expect("wire types serialize")
}

#[test]
fn the_wire_shape_is_pinned() {
    let rendered = serde_json::to_string_pretty(&exemplars()).expect("wire types serialize");
    if std::env::var_os("UPDATE_WIRE_GOLDEN").is_some() {
        std::fs::create_dir_all(std::path::Path::new(GOLDEN_PATH).parent().unwrap()).unwrap();
        std::fs::write(GOLDEN_PATH, rendered + "\n").unwrap();
        return;
    }
    let golden = std::fs::read_to_string(GOLDEN_PATH).expect(
        "tests/golden/wire.json missing — generate it with \
         UPDATE_WIRE_GOLDEN=1 cargo test -p rosetta-protocol",
    );
    assert_eq!(
        golden.trim_end(),
        rendered,
        "\nTHE WIRE CHANGED. Every deployed client parses the old shape.\n\
         Either revert the accidental serde change, or — for a deliberate\n\
         contract change — bump PROTOCOL_VERSION, regenerate the TypeScript\n\
         bindings, and refresh this golden with\n\
         UPDATE_WIRE_GOLDEN=1 cargo test -p rosetta-protocol\n"
    );
}

#[test]
fn typescript_protocol_version_matches() {
    let expected = format!(
        "// Shared wire version; checked against Rust in the wire tests.\nexport const PROTOCOL_VERSION = {PROTOCOL_VERSION};\n"
    );
    assert_eq!(
        include_str!("../../../clients/ts/protocol-version.mjs"),
        expected
    );
}

#[test]
fn the_library_fields_of_protocol_30_are_additive_and_unknown_from_an_older_daemon() {
    let mut legacy_status = serde_json::to_value(StatusResponse {
        protocol_version: 29,
        schema_version: 29,
        canonical_ready: true,
        search: search_state(),
        daemon: None,
        artifacts_revision: None,
    })
    .unwrap();
    legacy_status
        .as_object_mut()
        .unwrap()
        .remove("artifacts_revision");
    let status: StatusResponse = serde_json::from_value(legacy_status).unwrap();
    assert_eq!(
        status.artifacts_revision, None,
        "an older daemon names no revision"
    );

    let mut legacy_entry = serde_json::to_value(html_artifact()).unwrap();
    let publication = legacy_entry["publication"].as_object_mut().unwrap();
    publication.remove("description");
    publication.remove("dropped_files");
    publication.remove("icon");
    let entry: ArtifactEntry = serde_json::from_value(legacy_entry).unwrap();
    assert_eq!(
        (
            entry.publication.description,
            entry.publication.dropped_files,
            entry.publication.icon
        ),
        (None, None, None),
        "a schema 29 publication's request words are unknown, never empty"
    );
    let mut before_icon = serde_json::to_value(html_artifact()).unwrap();
    before_icon["publication"]
        .as_object_mut()
        .unwrap()
        .remove("icon");
    let entry: ArtifactEntry = serde_json::from_value(before_icon).unwrap();
    assert_eq!(
        entry.publication.icon, None,
        "a daemon before RO-41 names no icon: an additive field, protocol 30 still"
    );
}

/// An export asks for a shell only to get one: absent is the page's own
/// bytes, and a shell rosetta does not write is refused, never ignored.
#[test]
fn an_export_request_names_its_shell_only_to_ask_for_one() {
    let raw: ArtifactExportRequest = serde_json::from_str(r#"{"into":"/exports/a"}"#).unwrap();
    assert_eq!(raw.shell, None);
    assert_eq!(
        serde_json::to_value(&raw).unwrap(),
        serde_json::json!({"into": "/exports/a"})
    );
    let room: ArtifactExportRequest =
        serde_json::from_str(r#"{"into":"/exports/a","shell":"room"}"#).unwrap();
    assert_eq!(room.shell, Some(ExportShell::Room));
    let dark = serde_json::from_str::<ArtifactExportRequest>(r#"{"into":"/a","shell":"dark"}"#);
    assert!(dark.is_err(), "rosetta writes no other shell");
}

#[test]
fn the_first_pass_stamp_is_additive_and_preserves_null_and_zero() {
    let legacy = serde_json::json!({
        "phase": "backfilling", "runtimes": [], "projects": [],
    });
    let mut ingest: IngestProgress = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(ingest.metadata_ready_at, None);
    for stamp in [None, Some(0), Some(1_791_216_000_000)] {
        ingest.metadata_ready_at = stamp;
        let mut expected = legacy.clone();
        expected["metadata_ready_at"] = serde_json::json!(stamp);
        expected["run"] = serde_json::Value::Null;
        let wire = serde_json::to_value(&ingest).unwrap();
        assert_eq!(wire, expected);
        assert_eq!(
            serde_json::from_value::<IngestProgress>(wire).unwrap(),
            ingest
        );
    }
}

#[test]
fn discovery_session_estimates_are_additive_and_distinguish_unknown_from_zero() {
    let legacy = serde_json::json!({
        "kind": "claude-code", "data_root": "~/.claude", "installed": true,
        "files": 10, "bytes": 1_000, "newest_modified_ms": 5, "enabled": false,
    });
    let mut row: DiscoveryRow = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(row.sessions, None, "an older daemon has no estimate");

    assert_eq!(
        (row.conversations, row.held),
        (None, None),
        "an older daemon names no conversations"
    );

    for sessions in [None, Some(0), Some(1_204)] {
        row.sessions = sessions;
        let mut expected = legacy.clone();
        expected["sessions"] = serde_json::json!(sessions);
        expected["conversations"] = serde_json::Value::Null;
        expected["held"] = serde_json::Value::Null;
        let wire = serde_json::to_value(&row).unwrap();
        assert_eq!(wire, expected, "only the additive fields change");
        assert_eq!(serde_json::from_value::<DiscoveryRow>(wire).unwrap(), row);
    }
    // The conversations among the sessions, and how many the daemon holds:
    // zero is a count, never the same as unknown.
    for (conversations, held) in [
        (Some(353), Some(312)),
        (Some(353), Some(0)),
        (Some(0), Some(0)),
    ] {
        row.conversations = conversations;
        row.held = held;
        let wire = serde_json::to_value(&row).unwrap();
        assert_eq!(wire["conversations"], serde_json::json!(conversations));
        assert_eq!(wire["held"], serde_json::json!(held));
        assert_eq!(serde_json::from_value::<DiscoveryRow>(wire).unwrap(), row);
    }
}

#[test]
fn the_admission_course_is_additive_and_unknown_from_an_older_daemon() {
    let legacy = serde_json::json!({
        "kind": "codex", "runtime_id": "rt1", "label": null, "state": "streaming",
        "files_total": 3, "bytes_total": 30, "files_skimmed": 3, "bytes_streamed": 10,
        "sessions_total": 2, "records": 7,
    });
    let mut row: RuntimeBackfill = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(
        row.admission_course, None,
        "an older daemon names no course"
    );

    for (course, word) in [
        (None, serde_json::Value::Null),
        (
            Some(rosetta_protocol::AdmissionCourse::PerTree),
            "per_tree".into(),
        ),
        (
            Some(rosetta_protocol::AdmissionCourse::AtRuntimeClose),
            "at_runtime_close".into(),
        ),
        (
            Some(rosetta_protocol::AdmissionCourse::AtPublication),
            "at_publication".into(),
        ),
    ] {
        row.admission_course = course;
        let mut expected = legacy.clone();
        expected["admission_course"] = word;
        let wire = serde_json::to_value(&row).unwrap();
        assert_eq!(wire, expected, "only the additive field changes");
        assert_eq!(
            serde_json::from_value::<RuntimeBackfill>(wire).unwrap(),
            row
        );
    }
}

/// The storage and memory blocks (2026-11-23) are additive: an older
/// daemon's status parses with both unknown, never zero, and a daemon that has
/// not measured yet says null rather than an empty disk.
#[test]
fn the_storage_and_memory_blocks_are_additive_and_unknown_from_an_older_daemon() {
    let legacy = serde_json::json!({
        "started_at": 1_000, "uptime_ms": 5_000, "runtimes": [],
        "hub": serde_json::to_value(HubStatus::default()).unwrap(),
        "ingest": {"phase": "live", "runtimes": [], "projects": []},
    });
    let mut status: DaemonStatus = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(
        (status.storage, status.memory),
        (None, None),
        "an older daemon measures nothing"
    );

    let storage = DaemonStorage {
        record_bytes: 1,
        archive_bytes: 2,
        search_bytes: 3,
        media_bytes: 0,
        measured_at: 4_000,
    };
    let on_disk = DaemonMemory {
        footprint_bytes: 9,
        archive_bytes: None,
    };
    for (storage, memory) in [(None, None), (Some(storage), Some(on_disk))] {
        status.storage = storage;
        status.memory = memory;
        let wire = serde_json::to_value(&status).unwrap();
        assert_eq!(wire["storage"], serde_json::json!(storage));
        assert_eq!(wire["memory"], serde_json::json!(memory));
        assert_eq!(
            serde_json::from_value::<DaemonStatus>(wire).unwrap(),
            status
        );
    }
    let wire = serde_json::to_value(on_disk).unwrap();
    assert_eq!(
        wire["archive_bytes"],
        serde_json::Value::Null,
        "an archive on disk holds no memory of its own"
    );
}

fn round_trips<T: serde::Serialize + serde::de::DeserializeOwned>(
    key: &str,
    value: &serde_json::Value,
) {
    let parsed: T = serde_json::from_value(value.clone())
        .unwrap_or_else(|error| panic!("{key} does not parse: {error}"));
    assert_eq!(
        &serde_json::to_value(&parsed).unwrap(),
        value,
        "{key} does not round trip to the same JSON"
    );
}

/// Every key the turn read and the stores added parses back into its type
/// and serializes to the same JSON. `ServerFrame` is written, never read, so
/// each turn frame is held to its keys and its turns round trip.
#[test]
fn the_turn_and_store_keys_round_trip_to_the_same_json() {
    let wire = exemplars();
    round_trips::<TimelineEntry>("turn_ended_notice", &wire["turn_ended_notice"]);
    round_trips::<TurnPage>("turn_page", &wire["turn_page"]);
    round_trips::<TurnOutline>("turn_outline", &wire["turn_outline"]);
    round_trips::<StoresResponse>("stores_response", &wire["stores_response"]);
    round_trips::<StoreSessionsResponse>("store_sessions", &wire["store_sessions"]);
    round_trips::<ReloadResponse>("reload_response", &wire["reload_response"]);
    round_trips::<DeleteStoreResponse>("delete_store_response", &wire["delete_store_response"]);
    round_trips::<StatusResponse>("status_stores", &wire["status_stores"]);
    round_trips::<SessionSourcesResponse>("session_sources", &wire["session_sources"]);

    assert_eq!(
        wire["turn_ended_notice"]["body"],
        serde_json::json!({"type": "notice", "notice": {
            "type": "turn_ended", "outcome": "failed", "reason": "API Error: 529 Overloaded",
        }})
    );
    let frames = wire["turn_frames"].as_array().unwrap();
    let keys = |frame: &serde_json::Value| -> Vec<String> {
        let mut keys: Vec<String> = frame.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    };
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["frame"], "turns_snapshot");
    assert_eq!(
        keys(&frames[0]),
        [
            "frame",
            "more_before",
            "session_id",
            "stamp",
            "turns",
            "watermark",
            "withheld"
        ]
    );
    round_trips::<Vec<ConversationTurn>>("turns_snapshot.turns", &frames[0]["turns"]);
    assert_eq!(frames[1]["frame"], "turn_changed");
    assert_eq!(keys(&frames[1]), ["frame", "stamp", "turn"]);
    round_trips::<ConversationTurn>("turn_changed.turn", &frames[1]["turn"]);

    let turn = &wire["turn_page"]["turns"][0];
    assert_eq!(turn["parts"][0]["kind"], "run");
    assert_eq!(turn["parts"][1]["kind"], "reply");
    assert_eq!(turn["outcome"]["state"], "finished");
    assert_eq!(frames[1]["turn"]["outcome"]["state"], "open");
    assert_eq!(wire["turn_outline"]["turns"][0]["state"], "cut_off");
}

/// The four store answers are, value for value, the examples a host mirrors
/// in its own contract fixtures; the two are compared as JSON.
#[test]
fn the_store_answers_are_their_documented_examples() {
    let wire = exemplars();
    for (key, example) in [
        (
            "stores_response",
            r#"{ "format": 2,
  "stores": [
    { "name": "beta", "state": "live", "named": true,
      "sources": [ { "kind": "claude-code", "root": "/srv/agents/p1/claude", "runtime_id": "9a…",
                     "label": "One", "state": "active" } ],
      "sessions": 412, "bytes": 52428800, "measured_at": 1764100000000, "canonical_ready": true,
      "search": { "readiness": "ready", "progress": null, "projection_epoch": "…", "revision": 3 },
      "error": null } ],
  "legacy": { "state": "serving", "bytes": 734003200 },
  "split": { "state": "running", "stores_done": 2, "stores_total": 7, "unassigned_sessions": 0 } }"#,
        ),
        (
            "store_sessions",
            r#"{ "name": "beta",
  "sessions": [ { "kind": "claude-code", "root": "/srv/agents/p1/claude", "runtime_id": "9a…",
                  "native_session_id": "5f0c2a9e-…", "session_id": "c41e…", "cwd": "/srv/work/app",
                  "first_at": 1764090000000, "last_at": 1764100000000, "bytes": null } ],
  "next": null }"#,
        ),
        (
            "reload_response",
            r#"{ "format": 2,
  "stores": [ { "name": "gamma", "change": "updated" },
              { "name": "delta-g2", "change": "added" },
              { "name": "delta", "change": "deleted", "sessions": 1842, "bytes": 4402341478, "removed": true } ],
  "selected": [ { "store": "gamma", "kind": "claude-code", "root": null,
                  "native_session_id": "5f0c2a9e-…", "session_id": "c41e…", "state": "listed" } ],
  "removed_sessions": 0,
  "split": null }"#,
        ),
        (
            "delete_store_response",
            r#"{ "deleted": "beta", "sessions": 412, "bytes": 52428800, "removed": true }"#,
        ),
    ] {
        let example: serde_json::Value = serde_json::from_str(example).unwrap();
        assert_eq!(
            wire[key], example,
            "{key} differs from its documented example"
        );
    }
}

/// The window's keys parse back, an absent figure is left out and never null,
/// and a window's parts add up to what the model counted.
#[test]
fn the_context_keys_round_trip_and_the_parts_add_up() {
    let wire = exemplars();
    round_trips::<SessionContextResponse>("session_context", &wire["session_context"]);
    round_trips::<SessionContextResponse>(
        "session_context_counted",
        &wire["session_context_counted"],
    );
    round_trips::<Vec<SessionContextResponse>>(
        "session_context_unavailable",
        &wire["session_context_unavailable"],
    );
    let SessionContextResponse::Read { reading } = session_context() else {
        panic!("the exemplar is a reading");
    };
    let parts: u64 = reading.parts.iter().filter_map(|part| part.tokens).sum();
    assert_eq!(parts, reading.used_tokens);
    assert!(!wire["session_context"].to_string().contains("null"));
    assert_eq!(
        wire["session_context_counted"]["reading"]["parts"][3],
        serde_json::json!({ "id": "instructions", "entries": [] })
    );
    assert_eq!(
        wire["session_context_unavailable"][0],
        serde_json::json!({
            "status": "unavailable", "reason": "unsupported", "retryable": false,
        })
    );
}

/// The session-sources answer is the example a host mirrors: `present` is
/// always written, and "cannot say" is `null`, never absent and never false.
#[test]
fn the_session_sources_answer_is_its_documented_example() {
    let example: serde_json::Value = serde_json::from_str(
        r#"{ "sources": [ { "session_id": "c41e…", "present": true },
               { "session_id": "7d02…", "present": false },
               { "session_id": "e9b3…", "present": null } ] }"#,
    )
    .unwrap();
    assert_eq!(exemplars()["session_sources"], example);
    // A reader takes a row with no verdict as "cannot say".
    let unsaid: SessionSource =
        serde_json::from_value(serde_json::json!({ "session_id": "e9b3…" })).unwrap();
    assert_eq!(unsaid.present, None);
}

/// A daemon that serves one store answers today's status byte for byte: the
/// store fields are absent, never null. An older daemon's status, backfill row
/// and runtime row parse with no store.
#[test]
fn the_store_fields_of_status_are_additive_and_absent_for_one_store() {
    let wire = exemplars();
    let today = &wire["status"];
    let status: StatusResponse = serde_json::from_value(today.clone()).unwrap();
    let daemon = status.daemon.as_ref().unwrap();
    assert_eq!(daemon.stores, None);
    assert!(daemon.runtimes.iter().all(|row| row.store.is_none()));
    assert!(daemon.ingest.runtimes.iter().all(|row| row.store.is_none()));
    assert_eq!(&serde_json::to_value(&status).unwrap(), today);
    let text = serde_json::to_string(&status).unwrap();
    assert!(!text.contains("\"stores\"") && !text.contains("\"store\""));

    let backfill = serde_json::json!({
        "kind": "codex", "runtime_id": "rt1", "label": null, "state": "streaming",
        "files_total": 3, "bytes_total": 30, "files_skimmed": 3, "bytes_streamed": 10,
        "sessions_total": 2, "records": 7, "admission_course": null,
    });
    let mut row: RuntimeBackfill = serde_json::from_value(backfill.clone()).unwrap();
    assert_eq!(row.store, None, "an older daemon names no store");
    assert_eq!(serde_json::to_value(&row).unwrap(), backfill);
    row.store = Some("alpha".into());
    let mut expected = backfill.clone();
    expected["store"] = "alpha".into();
    assert_eq!(serde_json::to_value(&row).unwrap(), expected);
    assert_eq!(
        serde_json::from_value::<RuntimeBackfill>(expected).unwrap(),
        row
    );

    let live = serde_json::json!({
        "kind": "codex", "runtime_id": "rt1", "label": null, "ticks": 4, "events": 1,
        "polls": 2, "rescans": 0, "admissions": 1, "live_rows": 3, "last_activity_ms": null,
    });
    let mut row: RuntimeIngestStatus = serde_json::from_value(live.clone()).unwrap();
    assert_eq!(row.store, None, "an older daemon names no store");
    assert_eq!(serde_json::to_value(&row).unwrap(), live);
    row.store = Some("beta".into());
    assert_eq!(serde_json::to_value(&row).unwrap()["store"], "beta");

    let two = &wire["status_stores"]["daemon"];
    assert_eq!(
        two["stores"],
        serde_json::json!([
            {"name": "alpha", "state": "live", "phase": "live", "canonical_ready": true,
             "metadata_ready_at": 30_000},
            {"name": "beta", "state": "building", "phase": "backfilling", "canonical_ready": false,
             "metadata_ready_at": null},
        ])
    );
    let pairs = |rows: &serde_json::Value| -> Vec<(String, String)> {
        rows.as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["store"].as_str().unwrap().to_owned(),
                    row["runtime_id"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    };
    let expected = vec![
        ("alpha".to_owned(), "rt-kim".to_owned()),
        ("beta".to_owned(), "rt-kim".to_owned()),
    ];
    assert_eq!(
        pairs(&two["runtimes"]),
        expected,
        "keyed by (store, runtime id)"
    );
    assert_eq!(pairs(&two["ingest"]["runtimes"]), expected);
}

/// The documented spend answer reads back to the same JSON, and a cost that
/// nothing has a price for is absent, never null and never 0.
#[test]
fn the_spend_answer_round_trips_and_leaves_an_unknown_cost_out() {
    let value = to_value(spend_response());
    round_trips::<SpendResponse>("spend", &value);
    let unpriced = value["sessions"][1].as_object().unwrap();
    for part in [
        &unpriced["total"],
        &unpriced["models"][0],
        &unpriced["steps"][0],
    ] {
        assert!(part.get("cost_micro_usd").is_none(), "{part}");
        assert!(part["by_kind"]["input"].get("cost_micro_usd").is_none());
    }
    // What was not asked is left out as well.
    let mut bare = spend_response();
    bare.step_ms = None;
    bare.sessions.truncate(1);
    let session = &mut bare.sessions[0];
    (session.members, session.worked_ms, session.steps) = (None, None, None);
    session.window.by_kind = None;
    let bare = to_value(bare);
    assert!(bare.get("step_ms").is_none());
    for key in ["members", "worked_ms", "steps"] {
        assert!(bare["sessions"][0].get(key).is_none(), "{key}");
    }
    assert!(bare["sessions"][0]["window"].get("by_kind").is_none());
}

/// New shapes take new keys: the frame list other clients' goldens count is
/// unchanged, and a mutation is added at the end of its own.
#[test]
fn the_frame_and_mutation_lists_keep_their_counts() {
    let wire = exemplars();
    assert_eq!(wire["frames"].as_array().unwrap().len(), 10);
    assert_eq!(wire["mutations"].as_array().unwrap().len(), 13);
}
