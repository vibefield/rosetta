//! The census names the sessions whose own transcript a root holds, from the
//! files' names alone: nothing is opened, and what a name does not say is
//! never read as a session that is absent.

use std::collections::BTreeSet;
use std::path::Path;

use rosetta_adapter_antigravity::AntigravityAdapter;
use rosetta_adapter_claude_code::ClaudeCodeAdapter;
use rosetta_adapter_codex::CodexAdapter;
use rosetta_adapter_copilot::CopilotAdapter;
use rosetta_adapter_grok::GrokAdapter;
use rosetta_adapter_hermes::HermesAdapter;
use rosetta_adapter_kimi_code::KimiCodeAdapter;
use rosetta_adapter_opencode::OpenCodeAdapter;
use rosetta_adapter_pi::PiAdapter;
use rosetta_adapter_support::AgentAdapter;
use rosetta_pipeline::{IngestOptions, Instrument, Metric, SessionRoster, discover_root};
use tempfile::TempDir;

const THREAD: &str = "019c0000-0000-7000-8000-000000000001";
const CHILD: &str = "019c0000-0000-7000-8000-000000000002";

fn roster(adapter: &dyn AgentAdapter, root: &Path, max_files: usize) -> Option<SessionRoster> {
    let instrument = Instrument::new();
    let census = discover_root(
        adapter,
        &adapter.layout().data_root,
        root,
        &IngestOptions {
            max_files,
            ..IngestOptions::default()
        },
        &instrument,
    )
    .unwrap();
    for metric in [Metric::FilesSkimmed, Metric::BytesRead, Metric::LinesParsed] {
        assert_eq!(instrument.get(metric), 0, "{}: {metric:?}", adapter.kind());
    }
    census.roster
}

fn write(root: &Path, relative: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    // Not a transcript: a name is all the roster may read.
    std::fs::write(path, b"not a transcript\n").unwrap();
}

fn set(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

#[test]
fn each_adapter_names_its_sessions_and_which_stand_at_a_root() {
    struct Case {
        adapter: &'static dyn AgentAdapter,
        files: Vec<String>,
        sessions: &'static [&'static str],
        conversations: &'static [&'static str],
    }
    let owned = |files: &[&str]| files.iter().map(|file| (*file).to_owned()).collect();
    let cases = [
        Case {
            adapter: &ClaudeCodeAdapter,
            files: owned(&[
                "projects/p/main.jsonl",
                "projects/p/main/subagents/agent-child.jsonl",
                "projects/p/main/subagents/nested/agent-grandchild.jsonl",
                // Sidecars and indexes name no session of their own here.
                "projects/p/main/subagents/agent-child.meta.json",
                "projects/p/sessions-index.json",
                "history.jsonl",
            ]),
            sessions: &["main", "child", "grandchild"],
            conversations: &["main"],
        },
        Case {
            adapter: &CodexAdapter,
            // One thread kept plain and compressed is one session; an
            // archived rollout names its thread as an active one does. A
            // rollout's name cannot tell a subagent's thread from a root.
            files: vec![
                format!("sessions/2026/08/24/rollout-2026-08-24T10-00-00-{THREAD}.jsonl"),
                format!("sessions/2026/08/24/rollout-2026-08-24T10-00-00-{THREAD}.jsonl.zst"),
                format!("archived_sessions/rollout-2026-08-23T09-00-00-{CHILD}.jsonl.zst"),
                "state_5.sqlite".to_owned(),
                "history.jsonl".to_owned(),
            ],
            sessions: &[THREAD, CHILD],
            conversations: &[THREAD, CHILD],
        },
        Case {
            adapter: &CopilotAdapter,
            files: owned(&[
                "session-state/a/events.jsonl",
                "session-state/b/events.jsonl",
                "session-state/a/workspace.yaml",
                "session-store.db",
            ]),
            sessions: &["a", "b"],
            conversations: &["a", "b"],
        },
        Case {
            adapter: &GrokAdapter,
            files: owned(&[
                "sessions/project/a/updates.jsonl",
                "sessions/project/b/updates.jsonl",
                "sessions/project/a/summary.json",
            ]),
            sessions: &["a", "b"],
            conversations: &["a", "b"],
        },
        Case {
            adapter: &KimiCodeAdapter,
            files: owned(&[
                "sessions/project/root/agents/main/wire.jsonl",
                "sessions/project/root/agents/agent-0/wire.jsonl",
                "sessions/project/root/state.json",
            ]),
            sessions: &["root", "root/agents/agent-0"],
            conversations: &["root"],
        },
        Case {
            adapter: &PiAdapter,
            files: owned(&[
                "agent/sessions/project/2026-08-24_a.jsonl",
                "agent/sessions/project/2026-08-24_b.jsonl",
                "agent/settings.json",
            ]),
            sessions: &["a", "b"],
            conversations: &["a", "b"],
        },
    ];
    for case in cases {
        let root = TempDir::new().unwrap();
        for file in &case.files {
            write(root.path(), file);
        }
        let kind = case.adapter.kind();
        let found = roster(case.adapter, root.path(), 100).expect(kind);
        assert_eq!(found.sessions, set(case.sessions), "{kind} sessions");
        assert_eq!(
            found.conversations,
            set(case.conversations),
            "{kind} conversations"
        );
        assert!(found.complete, "{kind}: every transcript was named");
        assert_eq!(found.holds(case.sessions[0]), Some(true), "{kind}");
        assert_eq!(found.holds("never-here"), Some(false), "{kind}");
    }
}

#[test]
fn sessions_that_are_rows_of_a_database_have_no_roster() {
    for (adapter, file) in [
        (&HermesAdapter as &dyn AgentAdapter, "state.db"),
        (&OpenCodeAdapter, "opencode.db"),
    ] {
        let root = TempDir::new().unwrap();
        write(root.path(), file);
        assert_eq!(
            roster(adapter, root.path(), 100),
            None,
            "{}",
            adapter.kind()
        );
    }
}

#[test]
fn a_root_with_no_transcript_holds_none_and_says_so() {
    let root = TempDir::new().unwrap();
    for path in [root.path().to_path_buf(), root.path().join("missing")] {
        let found = roster(&ClaudeCodeAdapter, &path, 100).unwrap();
        assert!(found.sessions.is_empty() && found.complete);
        assert_eq!(found.holds("main"), Some(false));
    }
}

#[test]
fn a_name_that_does_not_say_its_session_leaves_absence_unsaid() {
    let root = TempDir::new().unwrap();
    write(
        root.path(),
        &format!("sessions/2026/08/24/rollout-2026-08-24T10-00-00-{THREAD}.jsonl"),
    );
    // A rollout the layout claims whose name carries no thread.
    write(root.path(), "sessions/2026/08/24/rollout-unnamed.jsonl");
    let found = roster(&CodexAdapter, root.path(), 100).unwrap();
    assert_eq!(found.sessions, set(&[THREAD]));
    assert!(!found.complete);
    assert_eq!(found.holds(THREAD), Some(true));
    assert_eq!(found.holds(CHILD), None, "it may be the unnamed file");

    // A name that proves nothing without the agent's database.
    let root = TempDir::new().unwrap();
    write(
        root.path(),
        "brain/a/.system_generated/logs/transcript.jsonl",
    );
    let found = roster(&AntigravityAdapter, root.path(), 100).unwrap();
    assert!(found.sessions.is_empty() && !found.complete);
    assert_eq!(found.holds("a"), None);
}

#[test]
fn a_truncated_walk_leaves_absence_unsaid() {
    let root = TempDir::new().unwrap();
    write(root.path(), "projects/p/a.jsonl");
    write(root.path(), "projects/p/b.jsonl");
    let found = roster(&ClaudeCodeAdapter, root.path(), 1).unwrap();
    assert!(!found.complete);
    assert_eq!(found.sessions.len(), 1, "what it reached is still named");
    let named = found.sessions.iter().next().unwrap().clone();
    assert_eq!(found.holds(&named), Some(true));
    let other = if named == "a" { "b" } else { "a" };
    assert_eq!(found.holds(other), None);
    assert!(roster(&ClaudeCodeAdapter, root.path(), 2).unwrap().complete);
}
