//! Common legacy data and on-disk witnesses for split and reload tests.
use super::{Home, Path, PathBuf, json, succeeded};

/// A home whose index is today's single store over its own Claude Code root
/// (`basic-chat`) and two more roots: `one` (`tool-use`) and `two`
/// (`resume`). Answers the two roots.
pub(super) fn legacy_index(home: &Home) -> (PathBuf, PathBuf) {
    let one = home.root("one", &["tool-use"]);
    let two = home.root("two", &["resume"]);
    home.write_record_text(
        &json!({
            "format": 1,
            "enabled_kinds": ["claude-code"],
            "runtimes": [
                { "kind": "claude-code", "data_root": one },
                { "kind": "claude-code", "data_root": two },
            ],
        })
        .to_string(),
    );
    succeeded(&home.serve_once(&[]));
    assert!(home.db.is_file());
    (one, two)
}

/// The record of stores the split runs: `alpha` takes the home's own root,
/// `beta` root `one`, `gamma` a root the old index never read. Root `two`
/// is taken by no store.
pub(super) fn write_stores(home: &Home, one: &Path) -> PathBuf {
    let three = home.root("three", &["basic-chat"]);
    home.write_record(json!([
        { "name": "alpha", "sources": [{ "kind": "claude-code" }] },
        { "name": "beta", "sources": [{ "kind": "claude-code", "root": one }] },
        { "name": "gamma", "sources": [{ "kind": "claude-code", "root": three }] },
    ]));
    three
}

/// The top-level sessions of the old index read from root `two`.
pub(super) fn sessions_of_root(db: &Path, root: &Path) -> i64 {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM session s JOIN agent_runtime r ON r.id = s.runtime_id
         WHERE s.id = s.root_session_id AND r.data_root = ?1",
        [root.to_str().unwrap()],
        |row| row.get(0),
    )
    .unwrap()
}

pub(super) fn split_end(home: &Home) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(home.stores_root().join("split.json")).unwrap()).unwrap()
}
