//! A newer price book comes into use while stores are open
//! (docs/ARCHITECTURE.md §4.1.3). The book in use is the whole process's, so
//! this is one test in a program of its own.

use rosetta_core::IngestOp;
use rosetta_core::rows::{
    RuntimeRow, SessionRole, SessionRow, SessionUsageRow, StreamState, TokenSnapshot,
};
use rosetta_pricing::pricing_version;
use rosetta_store::spend::{SpendAsk, session_spend};
use rosetta_store::{Batch, Store, pricing, queries};
use serde_json::json;

#[path = "../../pricing/tests/price_file/mod.rs"]
mod price_file;

const HOUR_MS: i64 = 3_600_000;
const NOW_MS: i64 = 4_070_908_800_000; // 2099-01-01

fn setup() -> Vec<IngestOp> {
    vec![
        IngestOp::Runtime(RuntimeRow {
            id: "rt".into(),
            kind: "claude-code".into(),
            data_root: "~/.claude".into(),
            enabled: true,
            account: None,
            config: None,
            skills: None,
            versions_seen: None,
            discovered_at: 1_000,
            label: None,
            provenance: Default::default(),
        }),
        IngestOp::SessionMeta(SessionRow {
            id: "s".into(),
            native_session_id: "native-s".into(),
            runtime_id: "rt".into(),
            project_id: None,
            cwd: None,
            parent_session_id: None,
            delegation: None,
            root_session_id: "s".into(),
            role: SessionRole::Main,
            title: None,
            summary: None,
            started_at: 10_000,
            updated_at: 10_000,
            activity: None,
            stream_state: StreamState::Streaming,
        }),
    ]
}

/// A million input tokens of `model`, in an hour of its own.
fn million(hour: i64, model: &str) -> IngestOp {
    IngestOp::SessionUsage(SessionUsageRow {
        identity: None,
        session_id: "s".into(),
        key: format!("{model} {hour}"),
        ts: hour * HOUR_MS + 1,
        model: Some(model.into()),
        tokens: TokenSnapshot {
            input: Some(1_000_000),
            ..TokenSnapshot::default()
        },
    })
}

fn apply(store: &mut Store, ops: Vec<IngestOp>) {
    let batch = Batch {
        ops,
        ..Batch::default()
    };
    store.apply(&batch).unwrap();
}

/// Each hour's dollars, and the tokens nothing priced.
fn hours(store: &Store) -> Vec<(Option<f64>, i64)> {
    let mut statement = store
        .conn()
        .prepare("SELECT cost_pusd / 1e12, unpriced_tokens FROM usage_bucket ORDER BY hour_ts")
        .unwrap();
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)));
    rows.unwrap().map(Result::unwrap).collect()
}

/// The session's whole cost as its hour rows have it, and as its records add up
/// to it when it is split by kind, in millionths of a dollar.
fn spent(store: &Store) -> [Option<i64>; 2] {
    let session = queries::session(store.conn(), "s").unwrap().unwrap();
    [false, true].map(|kinds| {
        let ask = SpendAsk {
            since: 0,
            until: NOW_MS,
            step: None,
            kinds,
            members: false,
            worked: false,
        };
        let spend = session_spend(store.conn(), &session, "claude-code", &ask).unwrap();
        assert_eq!(spend.window.cost_micro_usd, spend.total.cost_micro_usd);
        spend.total.cost_micro_usd
    })
}

fn priced_by(store: &Store) -> String {
    pricing::stored_version(store.conn()).unwrap().unwrap()
}

#[test]
fn an_open_store_prices_its_rows_by_the_new_book_and_no_store_ever_mixes_two() {
    let mut recorded = setup();
    recorded.extend([million(1, "claude-opus-5"), million(2, "gpt-9")]);
    let mut live = Store::open_in_memory().unwrap();
    apply(&mut live, recorded.clone());
    let mut cold = Store::open_in_memory_for_rebuild().unwrap();
    apply(&mut cold, recorded);
    assert_eq!(hours(&live), [(Some(5.0), 0), (None, 1_000_000)]);
    assert!(!live.reprice().unwrap(), "nothing new to price by");

    let old = pricing_version();
    let newer = price_file::price_file(1, |book| {
        price_file::model(book, "claude-opus-5")["periods"][0]["input"] = 4_000_000.into();
        let gpt_9 = json!({"provider": "openai", "id": "gpt-9", "name": "GPT-9",
            "names": ["gpt-9"], "periods": [{"input": 1_000_000}]});
        book["models"].as_array_mut().unwrap().push(gpt_9);
    });
    rosetta_pricing::adopt(&newer, NOW_MS).unwrap();
    assert_ne!(pricing_version(), old);

    // Until its writer asks, a store goes on by the book it opened with, and
    // says so: also a build that began before the new book and ends after it.
    apply(&mut live, vec![million(3, "claude-opus-5")]);
    let by_the_old = [(Some(5.0), 0), (None, 1_000_000), (Some(5.0), 0)];
    assert_eq!(hours(&live), by_the_old);
    assert_eq!(priced_by(&live), old);
    assert_eq!(spent(&live), [Some(10_000_000); 2]);
    cold.finish_bulk_load().unwrap();
    assert_eq!(hours(&cold), by_the_old[..2]);
    assert_eq!(priced_by(&cold), old);

    assert!(live.reprice().unwrap());
    let by_the_new = [(Some(4.0), 0), (Some(1.0), 0), (Some(4.0), 0)];
    assert_eq!(hours(&live), by_the_new);
    assert_eq!(priced_by(&live), pricing_version());
    assert_eq!(spent(&live), [Some(9_000_000); 2]);
    apply(&mut live, vec![million(4, "claude-opus-5")]);
    assert_eq!(hours(&live)[3], (Some(4.0), 0));
    assert!(!live.reprice().unwrap());
    assert!(cold.reprice().unwrap());
    assert_eq!(hours(&cold), by_the_new[..2]);
}
