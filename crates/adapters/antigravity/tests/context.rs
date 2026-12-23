//! The window by part, read from the stores the pinned programs wrote
//! themselves. Each is copied first, so SQLite's own files never touch the
//! committed corpus.

mod support;

use std::path::{Path, PathBuf};

use rosetta_adapter_antigravity::AntigravityAdapter;
use rosetta_adapter_support::AgentAdapter;
use rosetta_adapter_support::context::{ContextAnswer, ContextRecord};
use rosetta_capture::{InPlaceOutcome, open_in_place};
use rosetta_core::context::{ContextReading, ContextUnavailable};
use tempfile::TempDir;

fn ask(store: &Path) -> ContextAnswer {
    let source = AntigravityAdapter.context_source().expect("a source");
    let ContextRecord::Database(database) = &source.record else {
        panic!("the window is read from a database");
    };
    let dir = TempDir::new().unwrap();
    let copy = dir.path().join("conversation.db");
    std::fs::copy(store, &copy).unwrap();
    let wal = |db: &Path| PathBuf::from(format!("{}-wal", db.display()));
    if wal(store).is_file() {
        std::fs::copy(wal(store), wal(&copy)).unwrap();
    }
    let InPlaceOutcome::Ready(reader) = open_in_place(&copy).unwrap() else {
        panic!("the copy is there");
    };
    let rows = reader.read(|txn| txn.query_rows(database.sql, None));
    (database.read)(&rows.unwrap().expect("nobody else holds the copy"))
}

/// A line for each part: its figure, then its rows'.
fn lines(reading: &ContextReading) -> Vec<String> {
    let parts = reading.parts.iter().map(|part| {
        let rows = part.entries.iter();
        let rows = rows.map(|row| format!(" · {} {}", row.name, row.tokens.unwrap()));
        let rows: String = rows.collect();
        format!("{:?} {}{rows}", part.id, part.tokens.unwrap_or(0))
    });
    parts.collect()
}

#[test]
fn every_pinned_version_is_read_and_closes_on_the_models_count() {
    let mut read = 0;
    for (version, scenario, store) in support::conversation_dbs() {
        let answer = ask(&store);
        // Its one call divides the message alone.
        if (version.as_str(), scenario.as_str()) == ("1.1.20", "basic-chat") {
            assert_eq!(answer, Err(ContextUnavailable::Unreadable));
            continue;
        }
        let reading = answer.unwrap_or_else(|why| panic!("{version}/{scenario}: {why:?}"));
        let limit = if version == "1.1.20" {
            128_000
        } else {
            256_000
        };
        assert_eq!(reading.window_tokens, limit, "{version}/{scenario}");
        let parts: u64 = reading.parts.iter().filter_map(|part| part.tokens).sum();
        assert_eq!(parts, reading.used_tokens, "{version}/{scenario}");
        read += 1;
    }
    assert_eq!(read, 6);
}

/// 1.4.12, two calls: the model counted 6,012 of the first, which the agent
/// made 10,217, then 7,112 and an answer of 428. The agent makes 10,058 of
/// what stands around the messages, and 51, 408 and 159 of the messages.
#[test]
fn a_store_of_1_4_12_has_these_parts() {
    let stores = support::conversation_dbs();
    let (_, _, store) = stores
        .iter()
        .find(|(version, scenario, _)| version == "1.4.12" && scenario == "usage")
        .expect("the usage scenario");
    let reading = ask(store).unwrap();
    assert_eq!(reading.used_tokens, 7_540);
    assert_eq!(
        lines(&reading),
        [
            "System 5918 · builtin-tools 2775 · system-prompt 3143",
            "Mcp 0",
            "Skills 0",
            "Instructions 0",
            "Conversation 1622 · tool-results 98 · replies 1216 · your-messages 308",
        ]
    );
}
