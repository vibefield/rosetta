//! Children a history gains after its first import, and a reply appended
//! while a reader watches.
//!
//! `add_subagents` and `append_assistant_line` write what the live budgets
//! harness (`crates/rosettad/tests/live_budgets.rs`) measures, so what they
//! write is held to the same standard as a generated corpus: the Claude Code
//! adapter places every file on its layout, skims each subagent to the root
//! session it belongs to, and parses every line with no drift.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use rosetta_adapter_claude_code::ClaudeCodeAdapter;
use rosetta_adapter_claude_code::raw::{ParsedLine, parse_line};
use rosetta_adapter_support::{AgentAdapter, Drift, FileStat, SkimResult};
use rosetta_bench_corpus::claude_code::{add_subagents, append_assistant_line};
use rosetta_bench_corpus::{Agent, CorpusSpec, generate};
use serde_json::Value;

const SEED: u64 = 61;
const SESSIONS: u64 = 12;

/// A scratch directory, emptied on the way in. Each test passes its own label.
fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join("rosetta-bench-corpus-subagents")
        .join(label);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// A generated Claude Code root (the directory holding `projects/`).
fn corpus(label: &str) -> PathBuf {
    let root = scratch(label);
    generate(
        &CorpusSpec::new(Agent::ClaudeCode, SESSIONS, SESSIONS * 30, SEED),
        &root,
    )
    .expect("generate");
    root
}

/// Every file under `root`, relative to it with `/` separators, in order.
fn files(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).expect("readable dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let relative = path.strip_prefix(root).expect("under root");
                out.push(relative.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out.sort();
    out
}

/// The stream the adapter's layout places `relative` on.
fn stream_of(relative: &str) -> Option<String> {
    ClaudeCodeAdapter
        .layout()
        .matching_stream(relative)
        .map(|stream| stream.id.clone())
}

/// What the adapter's metadata phase reads from a file: its head and tail.
fn skim(root: &Path, relative: &str, stream: &str) -> SkimResult {
    let bytes = fs::read(root.join(relative)).expect("readable file");
    let stat = FileStat {
        relative_path: relative.to_owned(),
        size: bytes.len() as u64,
        modified_ms: 0,
    };
    let head = &bytes[..bytes.len().min(64 * 1024)];
    let tail = &bytes[bytes.len().saturating_sub(16 * 1024)..];
    ClaudeCodeAdapter.skim(stream, &stat, head, tail)
}

/// Every line of `path` parses as a record the adapter types, with no field
/// its raw types do not name.
fn assert_parses_clean(path: &Path) {
    let text = fs::read_to_string(path).expect("readable file");
    for (index, line) in text.lines().enumerate() {
        let at = format!("{}:{}", path.display(), index + 1);
        match parse_line(line) {
            Ok(ParsedLine::Known(record)) => {
                let drift = record.drift_paths();
                assert!(drift.is_empty(), "{at}: drift {drift:?}");
            }
            Ok(ParsedLine::UnknownType { rtype, .. }) => panic!("{at}: unknown type {rtype:?}"),
            Err(error) => panic!("{at}: {error}"),
        }
    }
}

fn records(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .expect("readable file")
        .lines()
        .map(|line| serde_json::from_str(line).expect("a JSON line"))
        .collect()
}

#[test]
fn each_added_subagent_names_its_root_session() {
    let root = corpus("names-its-root");
    let before = files(&root);
    let made = add_subagents(&root, 3, SEED).expect("add subagents");
    assert_eq!(made, (SESSIONS / 3) as usize);

    let after = files(&root);
    let added: Vec<&String> = after.iter().filter(|file| !before.contains(file)).collect();
    assert_eq!(added.len(), made, "{added:?}");
    assert!(before.iter().all(|file| after.contains(file)));

    // The roots, as the adapter names them.
    let mut roots = BTreeMap::new();
    for file in &before {
        assert_eq!(stream_of(file).as_deref(), Some("transcript"), "{file}");
        let skim = skim(&root, file, "transcript");
        roots.insert(skim.session_id.expect("a root's session id"), file.clone());
    }

    let mut agents = BTreeSet::new();
    for file in added {
        assert_eq!(
            stream_of(file).as_deref(),
            Some("subagent-transcript"),
            "{file} is not on the subagent stream"
        );
        let skim = skim(&root, file, "subagent-transcript");
        let parent = skim.parent_session_id.expect("a subagent names its parent");
        assert_eq!(skim.root_session_id.as_deref(), Some(parent.as_str()));
        let root_file = roots
            .get(&parent)
            .unwrap_or_else(|| panic!("{file} names {parent}, which is no root"));
        // The child sits in its root's folder: projects/<slug>/<root>/subagents/.
        let slug = root_file.rsplit_once('/').unwrap().0;
        assert!(
            file.starts_with(&format!("{slug}/{parent}/subagents/agent-")),
            "{file} is not under its root {root_file}"
        );
        let agent = skim.session_id.expect("a subagent's own id");
        assert_ne!(agent, parent);
        assert!(agents.insert(agent.clone()), "{agent} written twice");
        assert_eq!(
            file.rsplit('/').next(),
            Some(format!("agent-{agent}.jsonl").as_str())
        );

        let path = root.join(file);
        assert_parses_clean(&path);
        let lines = records(&path);
        assert!(
            !lines.is_empty() && lines.len() <= 6,
            "{} records",
            lines.len()
        );
        let mut previous = Value::Null;
        let parent_records: BTreeSet<String> = records(&root.join(root_file))
            .iter()
            .filter_map(|record| record["uuid"].as_str().map(str::to_owned))
            .collect();
        for record in &lines {
            assert_eq!(record["isSidechain"], true);
            assert_eq!(record["agentId"], agent.as_str());
            assert_eq!(record["sessionId"], parent.as_str());
            assert!(matches!(
                record["type"].as_str(),
                Some("user" | "assistant")
            ));
            // Its own chain, never its parent's records.
            assert_eq!(record["parentUuid"], previous);
            let uuid = record["uuid"].as_str().expect("a uuid");
            assert!(!parent_records.contains(uuid), "{uuid} is the parent's");
            previous = record["uuid"].clone();
        }
    }
}

#[test]
fn added_subagents_are_the_same_for_the_same_seed() {
    let first = corpus("same-seed-a");
    let second = corpus("same-seed-b");
    let other = corpus("same-seed-c");
    assert_eq!(add_subagents(&first, 4, 7).unwrap(), 3);
    assert_eq!(add_subagents(&second, 4, 7).unwrap(), 3);
    assert_eq!(add_subagents(&other, 4, 8).unwrap(), 3);
    let names = files(&first);
    assert_eq!(names, files(&second));
    for name in &names {
        assert_eq!(
            fs::read(first.join(name)).unwrap(),
            fs::read(second.join(name)).unwrap(),
            "{name}"
        );
    }
    assert_ne!(names, files(&other), "the seed names the subagents");
    assert!(add_subagents(&first, 0, 7).is_err());
}

#[test]
fn an_appended_line_is_one_more_reply_on_the_chain() {
    let root = corpus("append");
    let file = files(&root).into_iter().next().expect("a transcript");
    let path = root.join(&file);
    let before = records(&path);
    let session = skim(&root, &file, "transcript").session_id;
    let leaf = before
        .iter()
        .rev()
        .find(|record| record["uuid"].is_string())
        .expect("a chain")
        .clone();

    append_assistant_line(&path, "budget-token-1").expect("append");
    append_assistant_line(&path, "budget-token-2").expect("append");
    assert_parses_clean(&path);
    let after = records(&path);
    assert_eq!(after.len(), before.len() + 2);
    assert_eq!(
        &after[..before.len()],
        &before[..],
        "the file is only appended to"
    );

    let (one, two) = (&after[before.len()], &after[before.len() + 1]);
    for (record, text) in [(one, "budget-token-1"), (two, "budget-token-2")] {
        assert_eq!(record["type"], "assistant");
        assert_eq!(record["message"]["content"][0]["type"], "text");
        assert_eq!(record["message"]["content"][0]["text"], text);
        assert_eq!(record["message"]["content"].as_array().unwrap().len(), 1);
        assert_eq!(record["message"]["stop_reason"], "end_turn");
        assert_eq!(record["sessionId"], leaf["sessionId"]);
    }
    assert_eq!(one["parentUuid"], leaf["uuid"]);
    assert_eq!(two["parentUuid"], one["uuid"]);
    let uuids: BTreeSet<&str> = after.iter().filter_map(|r| r["uuid"].as_str()).collect();
    assert_eq!(
        uuids.len(),
        after.iter().filter(|r| r["uuid"].is_string()).count(),
        "every uuid is new"
    );
    let ids: BTreeSet<&str> = after
        .iter()
        .filter_map(|r| r["message"]["id"].as_str())
        .collect();
    assert!(ids.contains(one["message"]["id"].as_str().unwrap()));
    assert_ne!(one["message"]["id"], two["message"]["id"]);
    assert_ne!(one["requestId"], two["requestId"]);
    assert!(one["timestamp"].as_str() > leaf["timestamp"].as_str());
    assert!(two["timestamp"].as_str() > one["timestamp"].as_str());
    assert_eq!(skim(&root, &file, "transcript").session_id, session);
}

#[test]
fn an_append_reads_only_as_far_back_as_it_needs() {
    // A transcript far longer than the first window still appends: the
    // window doubles back to the last assistant record.
    let root = scratch("append-far");
    generate(&CorpusSpec::new(Agent::ClaudeCode, 1, 6, SEED), &root).expect("generate");
    let file = files(&root).into_iter().next().unwrap();
    let path = root.join(&file);
    let mut text = fs::read_to_string(&path).unwrap();
    let marker = text.lines().last().unwrap().to_owned();
    // Ninety-odd KiB of markers after the last reply, none of them on the chain.
    for _ in 0..(96 * 1024 / marker.len() + 1) {
        text.push_str(&marker);
        text.push('\n');
    }
    fs::write(&path, &text).unwrap();
    append_assistant_line(&path, "far-token").expect("append");
    let last = records(&path).pop().unwrap();
    assert_eq!(last["message"]["content"][0]["text"], "far-token");

    // A file with no reply to clone is refused, not invented.
    let bare = root.join("bare.jsonl");
    fs::write(&bare, format!("{marker}\n")).unwrap();
    assert!(append_assistant_line(&bare, "x").is_err());
}
