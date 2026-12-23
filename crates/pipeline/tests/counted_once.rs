//! An agent's files in, the hours of usage out: what a session tree adds up
//! to once its files are read, whatever stands in them twice, not at all, or
//! against the store's own rules.

use std::fs;
use std::path::Path;

use rosetta_adapter_claude_code::ClaudeCodeAdapter;
use rosetta_adapter_codex::CodexAdapter;
use rosetta_adapter_grok::GrokAdapter;
use rosetta_adapter_support::{AgentAdapter, rfc3339_ms};
use rosetta_capture::{Ledger, LedgerEntry, scan_ledger};
use rosetta_core::{IngestOp, ids, rows::RuntimeRow};
use rosetta_pipeline::{
    IngestOptions, Instrument, LedgerMetadata, meta_ingest_into, rebuild_runtime,
    stream_backfill_into,
};
use rosetta_store::{Batch, Store, queries};
use serde_json::{Value, json};
use tempfile::TempDir;

const MODEL: &str = "claude-haiku-4-5";

/// `HH:MM` on the day every test uses.
fn at(time: &str) -> String {
    format!("2026-12-20T{time}:00.000Z")
}

fn ms(time: &str) -> i64 {
    rfc3339_ms(&at(time)).unwrap()
}

/// One reply of `input` tokens.
fn reply(session: &str, time: &str, input: i64) -> Value {
    json!({
        "type": "assistant", "uuid": format!("u-{session}-{time}"), "parentUuid": null,
        "sessionId": session, "isSidechain": false, "timestamp": at(time),
        "version": "2.1.350", "cwd": "/w/app", "gitBranch": "main",
        "userType": "external", "requestId": format!("req-{session}-{time}"),
        "message": {
            "id": format!("msg-{session}-{time}"), "type": "message", "role": "assistant",
            "model": MODEL, "content": [{"type": "text", "text": "answer"}],
            "stop_reason": "end_turn", "stop_sequence": null,
            "usage": {
                "input_tokens": input, "output_tokens": 0,
                "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0,
                "cache_creation": {}, "speed": "standard"
            }
        }
    })
}

/// The counter started at `since` says `input` tokens in all.
fn counter(session: &str, since: &str, model: &str, input: i64) -> Value {
    json!({
        "type": "cost-state", "sessionId": session, "totalCostUSD": input as f64 / 1e6,
        "totalAPIDuration": 1, "totalAPIDurationWithoutRetries": 1, "totalToolDuration": 0,
        "totalLinesAdded": 0, "totalLinesRemoved": 0, "totalDuration": 1,
        "startTime": ms(since), "hasUnknownModelCost": false,
        "modelUsage": {model: {
            "inputTokens": input, "outputTokens": 0, "cacheReadInputTokens": 0,
            "cacheCreationInputTokens": 0, "webSearchRequests": 0,
            "costUSD": input as f64 / 1e6
        }}
    })
}

fn write(root: &Path, path: &str, lines: &[Value]) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    fs::write(path, text).unwrap();
}

/// Every session `adapter` finds under `root`, read whole.
fn read(adapter: &dyn AgentAdapter, root: &TempDir) -> Store {
    let mut store = Store::open_in_memory().unwrap();
    read_into(&mut store, adapter, root, None);
    store
}

fn runtime(adapter: &dyn AgentAdapter, root: &TempDir) -> RuntimeRow {
    RuntimeRow {
        id: ids::runtime_id(adapter.kind(), root.path().to_str().unwrap()),
        kind: adapter.kind().into(),
        data_root: root.path().to_string_lossy().into_owned(),
        enabled: true,
        account: None,
        config: None,
        skills: None,
        versions_seen: None,
        discovered_at: 1,
        label: None,
        provenance: Default::default(),
    }
}

/// One pass over the files under `root`, on top of what `store` holds.
fn read_into(
    store: &mut Store,
    adapter: &dyn AgentAdapter,
    root: &TempDir,
    mut ledger: Option<&mut Ledger>,
) {
    let runtime = runtime(adapter, root);
    let (options, instrument) = (IngestOptions::default(), Instrument::new());
    let (_, files) = meta_ingest_into(
        adapter,
        &runtime,
        root.path(),
        store,
        &options,
        &instrument,
        ledger.as_deref_mut(),
    )
    .unwrap();
    stream_backfill_into(
        adapter,
        &runtime,
        root.path(),
        store,
        &files,
        &options,
        &instrument,
        ledger,
    )
    .unwrap();
}

/// (hour, model, source, input tokens, cost in millionths of a dollar) of
/// everything Claude Code wrote under `root`, zero rows left out.
fn hours(root: &TempDir) -> Vec<(String, String, String, i64, i64)> {
    read(&ClaudeCodeAdapter, root)
        .conn()
        .prepare(
            "SELECT strftime('%H', hour_ts / 1000, 'unixepoch'), model, source,
                    COALESCE(in_tokens, 0), COALESCE(cost_pusd, 0) / 1000000
             FROM usage_bucket
             WHERE COALESCE(in_tokens, 0) > 0 OR COALESCE(cost_pusd, 0) > 0
             ORDER BY hour_ts, source, model",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn line(hour: &str, source: &str, tokens: i64) -> (String, String, String, i64, i64) {
    (hour.into(), MODEL.into(), source.into(), tokens, tokens)
}

#[test]
fn each_counter_adds_what_its_own_span_did_not_record() {
    // Two runs of one session. Each run's counter knows of requests the
    // transcript never got: 60 tokens, then 30.
    let root = TempDir::new().unwrap();
    write(
        root.path(),
        "projects/-w-app/s.jsonl",
        &[
            reply("s", "10:01", 100),
            counter("s", "10:00", MODEL, 160),
            reply("s", "12:01", 500),
            counter("s", "12:00", MODEL, 530),
        ],
    );
    assert_eq!(
        hours(&root),
        [
            line("10", "recorded", 100),
            line("10", "reported", 60),
            line("12", "recorded", 500),
            line("12", "reported", 30),
        ]
    );
}

#[test]
fn a_counter_read_again_adds_only_what_is_new_since_its_last_reading() {
    let root = TempDir::new().unwrap();
    write(
        root.path(),
        "projects/-w-app/s.jsonl",
        &[
            reply("s", "10:01", 100),
            counter("s", "10:00", MODEL, 160),
            reply("s", "13:01", 200),
            counter("s", "10:00", MODEL, 400),
        ],
    );
    assert_eq!(
        hours(&root),
        [
            line("10", "recorded", 100),
            line("10", "reported", 60),
            line("13", "recorded", 200),
            line("13", "reported", 40),
        ]
    );
}

#[test]
fn work_after_a_reading_takes_nothing_back() {
    let root = TempDir::new().unwrap();
    write(
        root.path(),
        "projects/-w-app/s.jsonl",
        &[
            reply("s", "10:01", 100),
            counter("s", "10:00", MODEL, 160),
            reply("s", "10:31", 1_000),
        ],
    );
    assert_eq!(
        hours(&root),
        [line("10", "recorded", 1_100), line("10", "reported", 60)]
    );
}

#[test]
fn a_model_named_with_its_window_is_the_same_model() {
    let root = TempDir::new().unwrap();
    write(
        root.path(),
        "projects/-w-app/s.jsonl",
        &[
            reply("s", "10:01", 100),
            counter("s", "10:00", "claude-haiku-4-5[1m]", 160),
            counter("s", "12:00", "claude-haiku-4-5[1m]", 7),
        ],
    );
    // The second counter's run recorded nothing, so only its own name is
    // left to file the tokens under.
    assert_eq!(
        hours(&root),
        [line("10", "recorded", 100), line("10", "reported", 67)]
    );
}

/// One reply of `session`'s subagent.
fn agent_reply(session: &str, time: &str, input: i64) -> Value {
    let mut line = reply(session, time, input);
    line["isSidechain"] = json!(true);
    line["agentId"] = json!("a1");
    line
}

/// A session with a subagent, and a fork of it. A fork's folder holds copies
/// of its origin's sidecars, without the transcripts that stood beside them,
/// and here it is read first.
fn a_fork_with_its_origins_sidecar() -> TempDir {
    let root = TempDir::new().unwrap();
    let agent = agent_reply("origin", "10:05", 300);
    let origin = [
        reply("origin", "10:06", 100),
        counter("origin", "10:00", MODEL, 460),
    ];
    let sidecar = [json!({"agentType": "Explore", "description": "look"})];
    for (path, lines) in [
        ("origin.jsonl", &origin[..]),
        ("origin/subagents/agent-a1.jsonl", &[agent]),
        ("origin/subagents/agent-a1.meta.json", &sidecar),
        ("fork.jsonl", &[reply("fork", "11:01", 20)]),
        ("fork/subagents/agent-a1.meta.json", &sidecar),
    ] {
        write(root.path(), &format!("projects/-w-app/{path}"), lines);
    }
    root
}

/// (native session id, input tokens) of each session with its subagents.
fn trees(store: &Store) -> Vec<(String, i64)> {
    store
        .conn()
        .prepare(
            "SELECT r.native_session_id, SUM(b.in_tokens)
             FROM usage_bucket b JOIN session s ON s.id = b.session_id
             JOIN session r ON r.id = s.root_session_id
             GROUP BY 1 ORDER BY 1",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn a_subagent_counts_for_the_session_that_made_it_not_for_a_fork_with_its_sidecar() {
    let root = a_fork_with_its_origins_sidecar();
    let store = read(&ClaudeCodeAdapter, &root);
    assert_eq!(trees(&store), [("fork".into(), 20), ("origin".into(), 460)]);
}

#[test]
fn a_subagent_filed_under_a_fork_goes_back_to_its_session_and_stays_there() {
    let root = a_fork_with_its_origins_sidecar();
    let mut store = read(&ClaudeCodeAdapter, &root);
    let counted = [("fork".into(), 20), ("origin".into(), 460)];
    // As an earlier version left it.
    let id = |native: &str| {
        let found = "SELECT id FROM session WHERE native_session_id = ?1";
        let conn = store.conn();
        conn.query_row(found, [native], |row| row.get::<_, String>(0))
            .unwrap()
    };
    let mut agent = queries::session(store.conn(), &id("a1")).unwrap().unwrap();
    agent.root_session_id = id("fork");
    agent.parent_session_id = Some(id("fork"));
    let ops = vec![IngestOp::SessionMeta(agent)];
    store
        .apply(&Batch {
            ops,
            ..Batch::default()
        })
        .unwrap();
    // Its origin's counter can't see the subagent's requests from there.
    assert_eq!(
        trees(&store),
        [("fork".into(), 320), ("origin".into(), 460)]
    );

    read_into(&mut store, &ClaudeCodeAdapter, &root, None);
    assert_eq!(trees(&store), counted);

    // Only the fork's copy of the sidecar is left to say whose it is.
    let project = root.path().join("projects/-w-app");
    fs::remove_dir_all(project.join("origin")).unwrap();
    fs::remove_file(project.join("origin.jsonl")).unwrap();
    read_into(&mut store, &ClaudeCodeAdapter, &root, None);
    assert_eq!(trees(&store), counted);
}

const WENT_ON: &str = "projects/-w-app/fork/subagents/agent-a1.jsonl";

/// Both sides of the fork go on with the subagent. The fork's own file of it
/// opens with a copy of what it took over.
fn both_go_on(root: &TempDir) {
    let origin = [
        agent_reply("origin", "10:05", 300),
        agent_reply("origin", "11:20", 500),
    ];
    let fork = [
        agent_reply("origin", "10:05", 300),
        agent_reply("fork", "11:10", 40),
    ];
    let path = "projects/-w-app/origin/subagents/agent-a1.jsonl";
    write(root.path(), path, &origin);
    write(root.path(), WENT_ON, &fork);
}

/// (parent, title, input tokens) of each session that is the subagent `a1`.
fn parts(store: &Store) -> Vec<(String, String, i64)> {
    store
        .conn()
        .prepare(
            "SELECT p.native_session_id, s.title, SUM(b.in_tokens)
             FROM session s JOIN session p ON p.id = s.parent_session_id
             JOIN usage_bucket b ON b.session_id = s.id
             WHERE s.native_session_id = 'a1' GROUP BY s.id ORDER BY 1",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// What `both_go_on` adds up to.
fn assert_each_side_has_its_part(store: &Store) {
    assert_eq!(trees(store), [("fork".into(), 60), ("origin".into(), 960)]);
    let part = |side: &str, tokens| (side.into(), "Explore".into(), tokens);
    assert_eq!(parts(store), [part("fork", 40), part("origin", 800)]);
    // The reply the fork took over stands in its part, marked as a copy.
    let copied = "SELECT s.native_session_id FROM message m JOIN session s ON s.id = m.session_id
                  JOIN session p ON p.id = s.parent_session_id
                  WHERE m.response_derivation = 'copied' AND p.native_session_id = 'fork'";
    let conn = store.conn();
    let marked = conn.query_row(copied, [], |row| row.get::<_, String>(0));
    assert_eq!(marked.unwrap(), "a1");
}

#[test]
fn a_fork_that_goes_on_with_its_origins_subagent_has_its_own_part_of_it() {
    let root = a_fork_with_its_origins_sidecar();
    // The fork has the sidecar's copy before it goes on, and until then that
    // stands for the origin's subagent.
    let mut grown = read(&ClaudeCodeAdapter, &root);
    both_go_on(&root);
    read_into(&mut grown, &ClaudeCodeAdapter, &root, None);
    assert_each_side_has_its_part(&grown);
    assert_each_side_has_its_part(&read(&ClaudeCodeAdapter, &root));
}

#[test]
fn a_forks_part_filed_under_the_origin_moves_to_the_fork_and_stays_there() {
    let root = a_fork_with_its_origins_sidecar();
    let kept = TempDir::new().unwrap();
    let (db, archive) = (kept.path().join("db"), kept.path().join("ledger"));
    let pass = || {
        let mut store = Store::open(&db).unwrap();
        let mut ledger = Ledger::open(&archive).unwrap();
        read_into(&mut store, &ClaudeCodeAdapter, &root, Some(&mut ledger));
        ledger.flush().unwrap();
        store
    };
    // As an earlier version left it: one session for both files. This one
    // does the same while the file doesn't open with what it took over.
    both_go_on(&root);
    write(root.path(), WENT_ON, &[agent_reply("fork", "11:10", 40)]);
    assert_eq!(
        trees(&pass()),
        [("fork".into(), 20), ("origin".into(), 1000)]
    );
    both_go_on(&root);
    let store = pass();
    assert_each_side_has_its_part(&store);
    assert_each_side_has_its_part(&pass());

    // What was read is archived under the fork's own part.
    let mut rebuilt = Store::open_in_memory().unwrap();
    rebuild_runtime(
        &ClaudeCodeAdapter,
        &runtime(&ClaudeCodeAdapter, &root),
        &archive,
        &mut rebuilt,
        &Instrument::new(),
    )
    .unwrap();
    assert_each_side_has_its_part(&rebuilt);
}

/// The archive an earlier version left of the files under `root`: one session
/// for both sides' parts of the subagent, under the session whose folder it
/// read first, with that of the last one as its parent. It was running when the
/// subagent came, so that has a batch after its parents'.
fn archived_before(root: &TempDir, read: [&str; 2]) -> TempDir {
    let (now, before) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ledger = Ledger::open(now.path()).unwrap();
    let mut store = Store::open_in_memory().unwrap();
    read_into(&mut store, &ClaudeCodeAdapter, root, Some(&mut ledger));
    ledger.flush().unwrap();
    let runtime = runtime(&ClaudeCodeAdapter, root).id;
    let plain = |native: &str| ids::session_id(&runtime, native);
    let known = ["origin", "fork", "a1"].map(plain);
    let [first_read, last_read] = read.map(plain);
    let mut ledger = Ledger::open(before.path()).unwrap();
    for entry in scan_ledger(now.path()).unwrap().entries {
        match entry {
            LedgerEntry::Meta {
                schema_version,
                payload,
            } => {
                let mut ops = LedgerMetadata::decode(&payload).unwrap().ops;
                ops.retain(|op| {
                    op.named_session()
                        .is_none_or(|id| known.iter().any(|known| known == id))
                });
                for op in &mut ops {
                    if let IngestOp::SessionMeta(row) = op
                        && row.id == known[2]
                    {
                        row.root_session_id.clone_from(&first_read);
                        row.parent_session_id = Some(last_read.clone());
                    }
                }
                let (later, first): (Vec<_>, Vec<_>) = ops
                    .into_iter()
                    .partition(|op| op.named_session() == Some(known[2].as_str()));
                let batch = |ops: &Vec<IngestOp>| serde_json::to_string(ops).unwrap();
                ledger
                    .append_meta(schema_version, &batch(&first))
                    .and_then(|_| ledger.append_meta(schema_version, &batch(&later)))
            }
            LedgerEntry::Raw {
                mut source,
                generation,
                start_offset,
                payload,
            } => {
                source.session_id = plain(&source.native_session_id);
                ledger.append_raw(&source, generation, [(start_offset, payload)])
            }
            LedgerEntry::GenerationComplete {
                mut source,
                generation,
                normalizer_version,
                normalized_clean,
            } => {
                source.session_id = plain(&source.native_session_id);
                ledger.complete_generation(
                    &source,
                    generation,
                    normalizer_version,
                    normalized_clean,
                )
            }
            LedgerEntry::Document { .. } => unreachable!("no file was sent"),
        }
        .unwrap();
    }
    ledger.flush().unwrap();
    before
}

/// What a rebuild makes of that archive. The files may be gone by then, so the
/// archive alone has to say it.
fn rebuilt_from(root: &TempDir, archive: &TempDir) -> Store {
    let mut rebuilt = Store::open_in_memory_for_rebuild().unwrap();
    rebuild_runtime(
        &ClaudeCodeAdapter,
        &runtime(&ClaudeCodeAdapter, root),
        archive.path(),
        &mut rebuilt,
        &Instrument::new(),
    )
    .unwrap();
    rebuilt.finish_bulk_load().unwrap();
    rebuilt
}

#[test]
fn a_rebuild_puts_a_subagent_back_under_the_session_that_made_it() {
    let root = a_fork_with_its_origins_sidecar();
    for read in [["fork", "origin"], ["origin", "fork"]] {
        let rebuilt = rebuilt_from(&root, &archived_before(&root, read));
        // Under the fork, it would be out of sight of its origin's counter.
        let counted = [("fork".into(), 20), ("origin".into(), 460)];
        assert_eq!(trees(&rebuilt), counted, "{read:?}");
        let made = [("origin".into(), "Explore".into(), 300)];
        assert_eq!(parts(&rebuilt), made, "{read:?}");
    }
}

#[test]
fn a_rebuild_tells_the_two_parts_apart_in_an_archive_that_has_them_as_one() {
    let root = a_fork_with_its_origins_sidecar();
    both_go_on(&root);
    let archive = archived_before(&root, ["fork", "origin"]);
    let mut rebuilt = rebuilt_from(&root, &archive);
    assert_each_side_has_its_part(&rebuilt);
    // And where they still stand, the next pass over them takes nothing back.
    let mut ledger = Ledger::open(archive.path()).unwrap();
    read_into(&mut rebuilt, &ClaudeCodeAdapter, &root, Some(&mut ledger));
    assert_each_side_has_its_part(&rebuilt);
}

/// What the files under `root` leave, read as they lie there and replayed
/// from the archive of that reading.
fn read_and_replayed(adapter: &dyn AgentAdapter, root: &TempDir) -> [Store; 2] {
    let archive = TempDir::new().unwrap();
    let mut ledger = Ledger::open(archive.path()).unwrap();
    let mut read = Store::open_in_memory().unwrap();
    read_into(&mut read, adapter, root, Some(&mut ledger));
    ledger.flush().unwrap();
    let mut replayed = Store::open_in_memory_for_rebuild().unwrap();
    rebuild_runtime(
        adapter,
        &runtime(adapter, root),
        archive.path(),
        &mut replayed,
        &Instrument::new(),
    )
    .unwrap();
    replayed.finish_bulk_load().unwrap();
    [read, replayed]
}

#[test]
fn a_row_whose_place_is_taken_stops_nothing_after_it() {
    // A reply that goes on in a second file of its subagent, written before
    // lines named each block's place: both files begin at the first.
    let root = TempDir::new().unwrap();
    let begun = agent_reply("origin", "10:05", 300);
    let mut goes_on = begun.clone();
    goes_on["uuid"] = json!("u-goes-on");
    let next = agent_reply("origin", "10:06", 500);
    for (path, lines) in [
        ("origin.jsonl", &[reply("origin", "10:01", 100)][..]),
        ("origin/subagents/agent-a1.jsonl", &[goes_on, next]),
        ("origin/subagents/workflows/wf-1/agent-a1.jsonl", &[begun]),
    ] {
        write(root.path(), &format!("projects/-w-app/{path}"), lines);
    }
    for store in read_and_replayed(&ClaudeCodeAdapter, &root) {
        assert_eq!(trees(&store), [("origin".into(), 900)]);
    }
}

#[test]
fn a_result_stamped_before_its_call_stops_nothing_after_it() {
    // The clock was set back while the command ran.
    let line = |time, kind: &str, payload: Value| json!({"timestamp": at(time), "type": kind, "payload": payload});
    let result = json!({"chunk_id": "a", "wall_time_seconds": 0.1, "exit_code": 0, "output": ""});
    let lines = [
        line(
            "10:00",
            "session_meta",
            json!({
                "id": CHILD, "timestamp": at("10:00"), "cwd": "/w/app",
                "originator": "codex_cli", "cli_version": "0.149.1", "source": "cli",
                "model_provider": "openai"
            }),
        ),
        line(
            "10:05",
            "response_item",
            json!({
                "type": "function_call", "id": "f1", "call_id": "c1",
                "name": "exec_command", "arguments": "{\"cmd\":\"true\"}"
            }),
        ),
        line(
            "10:04",
            "response_item",
            json!({"type": "function_call_output", "call_id": "c1", "output": result.to_string()}),
        ),
        line(
            "10:06",
            "response_item",
            json!({
                "type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "answer"}]
            }),
        ),
    ];
    let root = TempDir::new().unwrap();
    let path = format!("sessions/2026/12/20/rollout-2026-12-20T10-00-00-{CHILD}.jsonl");
    write(root.path(), &path, &lines);
    for store in read_and_replayed(&CodexAdapter, &root) {
        let rows = "SELECT group_concat(type || ':' || COALESCE(tool_status, ''), ' ')
                    FROM (SELECT * FROM message ORDER BY ordinal)";
        let rows = store
            .conn()
            .query_row(rows, [], |row| row.get::<_, String>(0));
        assert_eq!(rows.unwrap(), "tool_use:unknown agent:");
    }
}

const PARENT: &str = "01a03752-db6d-7210-a3d4-672b775ae289";
const CHILD: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";
const RESUMED: &str = "2b1f0c5e-98a4-4c1d-b0a7-5f7d2a6c9e11";

/// One line of `session`'s Grok file, first written by `maker`.
fn event(session: &str, maker: &str, n: u32, time: &str, update: Value) -> Value {
    json!({
        "timestamp": ms(time) / 1_000, "method": "_x.ai/session/update",
        "params": {
            "sessionId": session, "update": update,
            "_meta": {"eventId": format!("{maker}-{n}"), "agentTimestampMs": ms(time)}
        }
    })
}

/// One finished turn: `own` model calls of its own among `calls`, `input`
/// tokens in all.
fn turn(session: &str, maker: &str, n: u32, time: &str, calls: i64, own: i64, input: i64) -> Value {
    let usage = json!({
        "inputTokens": input, "outputTokens": 0, "totalTokens": input,
        "cachedReadTokens": 0, "cacheCreationTokens": 0, "reasoningTokens": 0,
        "modelCalls": calls, "apiDurationMs": 4, "costUsdTicks": input * 1_000
    });
    let mut all = usage.clone();
    all["modelUsage"] = json!({"grok-4.7-build": usage});
    all["numTurns"] = json!(own);
    let update = json!({
        "sessionUpdate": "turn_completed", "prompt_id": format!("{maker}-p{n}"),
        "stop_reason": "end_turn", "usage": all
    });
    event(session, maker, n, time, update)
}

/// A Grok session's own file and summary, and its record in `parent`'s folder.
fn grok_session(root: &Path, session: &str, parent: Option<&str>, lines: &[Value]) {
    let folder = format!("sessions/%2Fw%2Fapp/{session}");
    write(root, &format!("{folder}/updates.jsonl"), lines);
    let summary = json!({
        "info": {"id": session, "cwd": "/w/app"}, "session_summary": "s",
        "created_at": at("10:00"), "updated_at": at("11:00"),
        "num_messages": 1, "num_chat_messages": 1, "current_model_id": "grok-4.7-build",
        "next_trace_turn": 1, "chat_format_version": 1, "grok_home": "/w/.grok",
        "agent_name": "grok-build"
    });
    write(root, &format!("{folder}/summary.json"), &[summary]);
    if let Some(parent) = parent {
        let record = json!({
            "child_session_id": session, "parent_session_id": parent, "child_cwd": "/w/app",
            "started_at": at("10:01"), "completed_at": at("10:30"), "status": "completed"
        });
        let path = format!("sessions/%2Fw%2Fapp/{parent}/subagents/{session}/meta.json");
        write(root, &path, &[record]);
    }
}

fn part(session: &str, source: &str, tokens: i64) -> (String, String, i64, i64) {
    // `turn` charges a tenth of a millionth of a dollar for each token.
    (session.into(), source.into(), tokens, tokens / 10)
}

/// (native session id, source, input tokens, charged millionths of a dollar).
fn grok_sessions(root: &TempDir) -> Vec<(String, String, i64, i64)> {
    read(&GrokAdapter, root)
        .conn()
        .prepare(
            "SELECT s.native_session_id, b.source, SUM(b.in_tokens),
                    COALESCE(SUM(b.billed_pusd), 0) / 1000000
             FROM usage_bucket b JOIN session s ON s.id = b.session_id
             GROUP BY 1, 2 HAVING SUM(b.in_tokens) > 0 ORDER BY 1, 2",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn a_grok_turn_that_took_its_child_in_adds_only_its_own_part() {
    // The parent's turn says 5 calls and 500 tokens; 3 calls and 300 tokens of
    // them are the child's, which the child's own file holds as well.
    let root = TempDir::new().unwrap();
    grok_session(
        root.path(),
        PARENT,
        None,
        &[
            turn(PARENT, PARENT, 1, "10:00", 1, 1, 70),
            event(
                PARENT,
                PARENT,
                2,
                "10:20",
                json!({"sessionUpdate": "hook_execution"}),
            ),
            turn(PARENT, PARENT, 3, "10:40", 5, 2, 500),
        ],
    );
    let child = turn(CHILD, CHILD, 1, "10:30", 3, 3, 300);
    grok_session(root.path(), CHILD, Some(PARENT), &[child]);
    assert_eq!(
        grok_sessions(&root),
        [
            part(PARENT, "recorded", 70),
            part(PARENT, "reported", 200),
            part(CHILD, "recorded", 300),
        ]
    );
}

#[test]
fn a_grok_child_without_a_file_stays_in_the_turn_that_took_it_in() {
    let root = TempDir::new().unwrap();
    let turns = [turn(PARENT, PARENT, 1, "10:40", 5, 2, 500)];
    grok_session(root.path(), PARENT, None, &turns);
    assert_eq!(grok_sessions(&root), [part(PARENT, "reported", 500)]);
}

#[test]
fn a_resumed_grok_childs_copied_turns_count_once() {
    // A resumed child's file opens with copies of the first child's turns,
    // under its own session id and at the time of the resume. Only the event
    // id still names the session that made them.
    let root = TempDir::new().unwrap();
    grok_session(
        root.path(),
        PARENT,
        None,
        &[turn(PARENT, PARENT, 1, "10:00", 1, 1, 70)],
    );
    let first = [turn(CHILD, CHILD, 1, "10:10", 3, 3, 300)];
    grok_session(root.path(), CHILD, Some(PARENT), &first);
    let resumed = [
        turn(RESUMED, CHILD, 1, "10:20", 3, 3, 300),
        turn(RESUMED, RESUMED, 2, "10:30", 1, 1, 40),
    ];
    grok_session(root.path(), RESUMED, Some(PARENT), &resumed);
    assert_eq!(
        grok_sessions(&root),
        [
            part(PARENT, "recorded", 70),
            part(RESUMED, "recorded", 40),
            part(CHILD, "recorded", 300),
        ]
    );
}
