//! Which session a path belongs to, read from its name alone.
//!
//! Claude Code keeps a session as files under its project's folder, and every
//! one of them carries the id of the session whose tree it belongs to:
//!
//! - `projects/<project>/<session>.jsonl`, the session's transcript;
//! - `projects/<project>/<session>/subagents/**/agent-<child>.jsonl` and
//!   `….meta.json`, a subagent's transcript and its sidecar;
//! - `projects/<project>/<session>/subagents/workflows/<run>/journal.jsonl`
//!   and `projects/<project>/<session>/workflows/wf_<run>.json`, a workflow
//!   run's journal and snapshot, which the session itself reports.
//!
//! So each name gives both the tree (the root session's id) and the session
//! the file's own content reports, and a pass that reads only chosen sessions
//! can pick a session's files without opening any other session's.
//!
//! The project folder's name is a slug of the working folder that cannot be
//! read back (the fixtures' `/private/tmp/rosetta-farm/tool-use/project` is
//! `-private-tmp-rosetta-farm-tool-use-project`: a `/` and a `-` are both
//! written `-`), so no path is named by its folder.

use rosetta_adapter_support::NamedPath;

use crate::spec;

/// The session tree `relative_path` belongs to, and the session its content
/// reports, from the path alone. `None` for a path of a stream that carries
/// no session, a path the layout does not claim, and a name with an empty id.
/// Pure: nothing is opened.
pub(crate) fn named_path(relative_path: &str) -> Option<NamedPath> {
    let stream = spec::doc().matching_stream(relative_path)?;
    let parts: Vec<&str> = relative_path.split('/').collect();
    match stream.id.as_str() {
        spec::TRANSCRIPT => match parts.as_slice() {
            ["projects", _, name] => {
                let session = name.strip_suffix(".jsonl")?;
                own(session)
            }
            _ => None,
        },
        spec::SUBAGENT_TRANSCRIPT => child(&parts, ".jsonl"),
        spec::SUBAGENT_METADATA => child(&parts, ".meta.json"),
        // A run's journal and its snapshot are the session's own: their skim
        // reports the session whose folder holds them.
        spec::WORKFLOW_JOURNAL | spec::WORKFLOW_RUN => own(parts.get(2)?),
        _ => None,
    }
}

/// The root session whose folder holds the subagent's file at `path`.
pub(crate) fn subagent_root(path: &str) -> Option<&str> {
    let mut parts = path.split('/').skip(2);
    let root = parts.next()?;
    (parts.next() == Some("subagents")).then_some(root)
}

/// A file of a root session's own: its tree and its content are that session.
fn own(session: &str) -> Option<NamedPath> {
    (!session.is_empty()).then(|| NamedPath {
        owner: session.to_owned(),
        session: Some(session.to_owned()),
        confirm: false,
    })
}

/// A subagent's file, `projects/<project>/<root>/subagents/**/agent-<child>`
/// with `suffix`: in `<root>`'s tree, and its content is `<child>`'s. A
/// teammate's sidecar may name another subagent as its parent; the name says
/// only the root, which every file under the root's folder shares.
fn child(parts: &[&str], suffix: &str) -> Option<NamedPath> {
    let ["projects", _, root, "subagents", .., name] = parts else {
        return None;
    };
    let child = name.strip_prefix("agent-")?.strip_suffix(suffix)?;
    (!root.is_empty() && !child.is_empty()).then(|| NamedPath {
        owner: (*root).to_owned(),
        session: Some(child.to_owned()),
        confirm: false,
    })
}

#[cfg(test)]
mod tests {
    use rosetta_adapter_support::{AgentAdapter, NamedPath};

    use super::named_path;
    use crate::{ClaudeCodeAdapter, spec};

    fn name(owner: &str, session: &str) -> Option<NamedPath> {
        Some(NamedPath {
            owner: owner.to_owned(),
            session: Some(session.to_owned()),
            confirm: false,
        })
    }

    #[test]
    fn a_transcript_names_its_own_session() {
        assert_eq!(
            named_path("projects/-w-app/5f0c1d2e.jsonl"),
            name("5f0c1d2e", "5f0c1d2e")
        );
        // The fixture's own path.
        assert_eq!(
            named_path(
                "projects/-private-tmp-rosetta-farm-tool-use-project/\
                 13f3a252-bd0a-415b-a20b-d6d6b139aaa1.jsonl"
            ),
            name(
                "13f3a252-bd0a-415b-a20b-d6d6b139aaa1",
                "13f3a252-bd0a-415b-a20b-d6d6b139aaa1"
            )
        );
    }

    #[test]
    fn a_subagents_files_name_its_root_and_itself_at_any_depth() {
        for path in [
            "projects/-w-app/root/subagents/agent-kid.jsonl",
            "projects/-w-app/root/subagents/task/agent-kid.jsonl",
            "projects/-w-app/root/subagents/nested/deeper/agent-kid.jsonl",
            "projects/-w-app/root/subagents/workflows/wf_review/agent-kid.jsonl",
            "projects/-w-app/root/subagents/agent-kid.meta.json",
            "projects/-w-app/root/subagents/workflows/wf_review/agent-kid.meta.json",
        ] {
            assert_eq!(named_path(path), name("root", "kid"), "{path}");
        }
    }

    #[test]
    fn a_workflow_runs_journal_and_snapshot_are_the_sessions_own() {
        for path in [
            "projects/-w-app/root/subagents/workflows/wf_review/journal.jsonl",
            "projects/-w-app/root/workflows/wf_review.json",
        ] {
            assert_eq!(named_path(path), name("root", "root"), "{path}");
        }
    }

    #[test]
    fn a_path_that_carries_no_session_is_not_named() {
        for path in [
            // Streams the adapter does not read, some under a session's folder.
            ".claude.json",
            "projects/-w-app/sessions-index.json",
            "projects/-w-app/memory/notes.md",
            "todos/root-agent-root.json",
            "sessions/root.json",
            "plans/plan.md",
            "file-history/root/abc@v1",
            // Paths no stream claims.
            "projects/-w-app/root.json",
            "projects/-w-app/root/notes.jsonl",
            "projects/-w-app/root/subagents/kid.jsonl",
            "elsewhere/-w-app/root.jsonl",
            // A member's key is not a file's name.
            "projects/-w-app/root/workflows/wf_review.json#root",
        ] {
            assert_eq!(named_path(path), None, "{path}");
        }
    }

    #[test]
    fn a_name_with_an_empty_id_is_not_named() {
        for path in [
            "projects/-w-app/.jsonl",
            "projects/-w-app/root/subagents/agent-.jsonl",
            "projects/-w-app/root/subagents/agent-.meta.json",
            "projects/-w-app//subagents/agent-kid.jsonl",
            "projects/-w-app//workflows/wf_review.json",
            "projects/-w-app//subagents/workflows/wf_review/journal.jsonl",
        ] {
            assert_eq!(named_path(path), None, "{path}");
        }
    }

    /// Every stream the adapter reads names its paths, and none of the others
    /// does, so a pass that opens only chosen sessions misses no transcript.
    #[test]
    fn every_stream_the_adapter_reads_is_named_and_no_other() {
        let sample = |stream: &str| match stream {
            spec::TRANSCRIPT => Some("projects/p/root.jsonl"),
            spec::SUBAGENT_TRANSCRIPT => Some("projects/p/root/subagents/agent-kid.jsonl"),
            spec::SUBAGENT_METADATA => Some("projects/p/root/subagents/agent-kid.meta.json"),
            spec::WORKFLOW_JOURNAL => {
                Some("projects/p/root/subagents/workflows/wf_r/journal.jsonl")
            }
            spec::WORKFLOW_RUN => Some("projects/p/root/workflows/wf_r.json"),
            _ => None,
        };
        let layout = ClaudeCodeAdapter.layout();
        for stream in &layout.streams {
            let read = ClaudeCodeAdapter.stream_driver(&stream.id).is_some();
            match sample(&stream.id) {
                Some(path) => {
                    assert!(read, "{} has a sample but no driver", stream.id);
                    assert_eq!(
                        layout.matching_stream(path).map(|s| s.id.as_str()),
                        Some(stream.id.as_str())
                    );
                    assert!(named_path(path).is_some(), "{path}");
                }
                None => assert!(!read, "{} is read and has no named sample", stream.id),
            }
        }
    }

    #[test]
    fn the_adapter_names_paths_and_takes_in_no_project_by_name() {
        assert_eq!(
            ClaudeCodeAdapter.named_path("projects/p/root/subagents/agent-kid.jsonl"),
            name("root", "kid")
        );
        assert_eq!(
            ClaudeCodeAdapter.project_take_in(),
            rosetta_adapter_support::ProjectTakeIn::None
        );
        // Nothing here waits for a database's word.
        assert!(
            ClaudeCodeAdapter
                .named_path("projects/p/root.jsonl")
                .is_some_and(|name| !name.confirm)
        );
    }
}
