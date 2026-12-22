//! An agent's files in, the hours of usage out: what a session tree adds up
//! to once its files are read, whatever stands in them twice or not at all.

use std::fs;
use std::path::Path;

use rosetta_adapter_claude_code::ClaudeCodeAdapter;
use rosetta_adapter_support::{AgentAdapter, rfc3339_ms};
use rosetta_core::{ids, rows::RuntimeRow};
use rosetta_pipeline::{IngestOptions, Instrument, meta_ingest, stream_backfill};
use rosetta_store::Store;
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
    read_into(&mut store, adapter, root);
    store
}

/// One pass over the files under `root`, on top of what `store` holds.
fn read_into(store: &mut Store, adapter: &dyn AgentAdapter, root: &TempDir) {
    let runtime = RuntimeRow {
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
    };
    let (options, instrument) = (IngestOptions::default(), Instrument::new());
    let (_, files) =
        meta_ingest(adapter, &runtime, root.path(), store, &options, &instrument).unwrap();
    stream_backfill(
        adapter,
        &runtime,
        root.path(),
        store,
        &files,
        &options,
        &instrument,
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
