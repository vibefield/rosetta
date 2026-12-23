use rosetta_core::IngestOp;
use rosetta_core::rows::{MessageKind, MessageRow, TokenSnapshot};
use rusqlite::{Connection, StatementStatus, params, types::Value};

use super::{APPEND_ONE, TREE_RECORDS};
use crate::{Batch, SourceMode, SourceWrite, Store, bulk};

const TS: i64 = 1_788_264_000_000;

fn store() -> Store {
    let store = Store::open_in_memory().unwrap();
    store.conn().execute_batch(
        "INSERT INTO agent_runtime(id, kind, data_root, discovered_at)
           VALUES ('rt','test','/',0);
         INSERT INTO session(id, native_session_id, runtime_id, root_session_id, started_at, updated_at)
           VALUES ('a','a','rt','a',1,1), ('b','b','rt','b',2,2);
         INSERT INTO ingest_cursor(id, runtime_id, stream, path, session_id, active_generation,
                                   highest_generation, checkpoint)
           VALUES (1,'rt','log','log','a',1,1,'x');",
    ).unwrap();
    store
}

fn message(session: &str, ordinal: i64, usage: TokenSnapshot) -> IngestOp {
    let row = MessageRow {
        timeline_id: format!("{session}-{ordinal}"),
        session_id: session.into(),
        ordinal,
        kind: MessageKind::Agent,
        subtype: None,
        uuid: None,
        parent_uuid: None,
        ts: Some(TS),
        model: Some("claude-opus-4-8".into()),
        effort: None,
        content: Some("reply".into()),
        tool: None,
        attachments: vec![],
        citations: vec![],
        group: None,
        response: None,
        block_index: None,
        branch_tool_id: None,
        usage: Some(usage),
        agent_version: None,
        src_cursor: (session == "a").then_some(1),
        src_offset: Some(ordinal),
    };
    IngestOp::project_message(row).pop().unwrap()
}

fn append(ordinal: i64, usage: TokenSnapshot) -> Batch {
    Batch {
        ops: vec![message("a", ordinal, usage)],
        source: Some(SourceWrite {
            cursor_id: 1,
            generation: 1,
            first_sequence: ordinal as u64,
            session_id: "a".into(),
            mode: SourceMode::Append,
        }),
        ..Batch::default()
    }
}

fn buckets(conn: &Connection) -> Vec<Vec<Value>> {
    let mut stmt = conn
        .prepare("SELECT * FROM usage_bucket ORDER BY session_id, hour_ts, model, source")
        .unwrap();
    let columns = stmt.column_count();
    stmt.query_map([], |row| (0..columns).map(|i| row.get(i)).collect())
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn assert_full_fold(conn: &Connection) {
    let incremental = buckets(conn);
    conn.execute_batch("SAVEPOINT expected").unwrap();
    bulk::refold_usage_buckets(conn).unwrap();
    assert_eq!(incremental, buckets(conn));
    conn.execute_batch("ROLLBACK TO expected; RELEASE expected")
        .unwrap();
}

#[test]
fn inserts_replay_and_corrections_match_full_fold() {
    let mut store = store();
    store
        .conn()
        .execute(
            "INSERT INTO session_usage_total(session_id, model, since, ts, in_tokens, output_total,
                                         cache_r_tokens, cache_write_total, web_searches)
         VALUES ('a','claude-opus-4-8',?1,?1,500,100,0,0,0)",
            [TS],
        )
        .unwrap();
    for (i, usage) in [
        TokenSnapshot::default(),
        TokenSnapshot {
            input: Some(100),
            ..Default::default()
        },
        TokenSnapshot {
            output: Some(0),
            billed_pico_usd: Some(40),
            ..Default::default()
        },
        TokenSnapshot {
            input: Some(10),
            output: Some(3),
            cache_write_1h: Some(9),
            route: Some("unknown-provider/region".into()),
            ..Default::default()
        },
        TokenSnapshot {
            output: Some(4),
            thinking: Some(2),
            ..Default::default()
        },
    ]
    .into_iter()
    .enumerate()
    {
        let batch = append(i as i64, usage);
        assert_eq!(store.apply(&batch).unwrap().messages_inserted, 1);
        assert_full_fold(store.conn());
        assert_eq!(store.apply(&batch).unwrap().messages_updated, 1);
        assert_full_fold(store.conn());
    }
    let mixed: (bool, i64) = store
        .conn()
        .query_row(
            "SELECT cost_pusd IS NOT NULL, unpriced_tokens FROM usage_bucket WHERE source='recorded'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(mixed, (true, 22));
    let corrected = append(
        1,
        TokenSnapshot {
            output: Some(55),
            ..Default::default()
        },
    );
    store.apply(&corrected).unwrap();
    assert_full_fold(store.conn());
}

#[test]
fn late_usage_and_ownership_transfer_match_full_fold() {
    let mut store = store();
    let usage = |s: &str| IngestOp::Usage {
        session_id: s.into(),
        response: format!("{s}-0"),
        ts: TS,
        model: None,
        tokens: TokenSnapshot {
            input: Some(17),
            ..Default::default()
        },
        identity: Some("shared".into()),
    };
    for ops in [
        vec![usage("b")],
        vec![message("b", 0, TokenSnapshot::default())],
        vec![message("a", 0, TokenSnapshot::default()), usage("a")],
    ] {
        store
            .apply(&Batch {
                ops,
                ..Batch::default()
            })
            .unwrap();
        assert_full_fold(store.conn());
    }
    assert_eq!(store.usage_owner("shared"), Some("a"));
}

#[test]
fn bucket_overflow_rolls_back_the_insert() {
    let mut store = store();
    let billed = |n| TokenSnapshot {
        billed_pico_usd: Some(n),
        ..Default::default()
    };
    store.apply(&append(0, billed(i64::MAX))).unwrap();
    let err = store.apply(&append(1, billed(1))).unwrap_err();
    assert!(err.to_string().contains("integer overflow"), "{err}");
    assert_full_fold(store.conn());
    assert_eq!(
        store
            .apply(&append(1, billed(0)))
            .unwrap()
            .messages_inserted,
        1
    );
}

#[test]
fn single_insert_fold_cost_is_independent_of_prior_bucket_size() {
    let cost = |count| {
        let mut store = store();
        let token = TokenSnapshot {
            input: Some(7),
            ..Default::default()
        };
        let ops = (0..count).map(|n| message("a", n, token.clone())).collect();
        store
            .apply(&Batch {
                ops,
                ..Batch::default()
            })
            .unwrap();
        store.apply(&append(count, token)).unwrap();
        let steps = store
            .conn()
            .prepare_cached(&APPEND_ONE)
            .unwrap()
            .get_status(StatementStatus::VmStep);
        assert_full_fold(store.conn());
        steps
    };
    let (few, many) = (cost(10), cost(1_000));
    assert!(
        few > 0 && many > 0 && many < 2 * few,
        "{few} vs {many} steps"
    );
}

/// Found by session alone, each hour would read all the session's records.
#[test]
fn a_spend_read_finds_an_hours_records_by_their_whole_key() {
    let store = store();
    let mut plan = store
        .conn()
        .prepare(&format!("EXPLAIN QUERY PLAN {}", *TREE_RECORDS))
        .unwrap();
    let ask = params!["a", false, 0, 1, None::<i64>];
    let plan: Vec<String> = plan
        .query_map(ask, |row| row.get(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for search in [
        "message USING INDEX message_bucket_key (session_id=? AND <expr>=? AND <expr>>? AND <expr><?)",
        "session_usage USING INDEX session_usage_bucket_key (session_id=? AND <expr>=? AND ts>? AND ts<?)",
    ] {
        assert!(plan.iter().any(|step| step.ends_with(search)), "{plan:#?}");
    }
}
