//! Which session a path belongs to, read from its name, and which working
//! folder, read from Kimi Code's own index of folders.
//!
//! Kimi Code keeps a session as files in a folder named after it, inside a
//! folder named after the workspace it ran in:
//!
//! - `sessions/<workspace>/<session>/agents/main/wire.jsonl`, the session's
//!   own conversation;
//! - `sessions/<workspace>/<session>/agents/<agent>/wire.jsonl`, a subagent's,
//!   which rosetta knows as the session `<session>/agents/<agent>`;
//! - `sessions/<workspace>/<session>/state.json`, the session's state, which
//!   describes the session and each of its agents.
//!
//! The wire never says whose conversation it is: the folder does, so each name
//! gives the session its content stands for, and every file of a subagent sits
//! in its root's folder.
//!
//! `<workspace>` is `wd_<name>_<hash>`, a slug of the working folder's last
//! part and a hash of the whole folder, which cannot be read back. Kimi Code
//! keeps two indexes of what each stands for: `workspaces.json`
//! (`workspaces.<workspace>.root`) and `session_index.jsonl` (one line per
//! session: `sessionId`, `sessionDir`, `workDir`). The folder a session ran in
//! is the workspace's `root`, else its own index line's `workDir`.

use std::path::Path;

use rosetta_adapter_support::{FolderIndex, NamedPath};
use serde::Deserialize;

use crate::spec;

/// Kimi Code's index of workspaces, at the data root.
const WORKSPACES: &str = "workspaces.json";
/// Kimi Code's index of sessions, one JSON line each, at the data root.
const SESSION_INDEX: &str = "session_index.jsonl";

/// The session tree `relative_path` belongs to, and the session its content
/// stands for, from the path alone. `None` for a path of a stream that
/// carries no session, a path the layout does not claim, and a name with an
/// empty id. Pure: nothing is opened.
pub(crate) fn named_path(relative_path: &str) -> Option<NamedPath> {
    let stream = spec::doc().matching_stream(relative_path)?;
    let parts: Vec<&str> = relative_path.split('/').collect();
    match (stream.id.as_str(), parts.as_slice()) {
        (spec::WIRE, ["sessions", _, session, "agents", agent, "wire.jsonl"])
            if !session.is_empty() && !agent.is_empty() =>
        {
            let own = if *agent == "main" {
                (*session).to_owned()
            } else {
                format!("{session}/agents/{agent}")
            };
            Some(NamedPath {
                owner: (*session).to_owned(),
                session: Some(own),
                confirm: false,
            })
        }
        // The state describes the session and its agents; its `id` is the
        // session the folder names.
        (spec::SESSION_STATE, ["sessions", _, session, "state.json"]) if !session.is_empty() => {
            Some(NamedPath {
                owner: (*session).to_owned(),
                session: Some((*session).to_owned()),
                confirm: false,
            })
        }
        _ => None,
    }
}

/// The two indexes of folders among `names`. Where the names hold sessions
/// and neither index, both are asked for: no session's folder can be told
/// then, and a pass that finds them missing skips a take-in by project and
/// says so, rather than pick nothing without a word.
pub(crate) fn folder_index_paths(names: &[&str]) -> Vec<String> {
    let present: Vec<String> = names
        .iter()
        .filter(|name| matches!(**name, WORKSPACES | SESSION_INDEX))
        .map(|name| (*name).to_owned())
        .collect();
    if present.is_empty() && names.iter().any(|name| named_path(name).is_some()) {
        return vec![WORKSPACES.to_owned(), SESSION_INDEX.to_owned()];
    }
    present
}

/// The working folder of the session whose folder holds `relative_path`:
/// its workspace's `root` in `workspaces.json`, else the `workDir` of the
/// `session_index.jsonl` line whose `sessionDir` ends with the session's
/// folder. Only an absolute path is a folder.
///
/// The session index is searched for the session's folder and only the line
/// that holds it is parsed, so a lookup costs a scan of that file's bytes
/// (at most the pick's bound for an index file).
pub(crate) fn folder_of_path(relative_path: &str, index: &FolderIndex) -> Option<String> {
    let parts: Vec<&str> = relative_path.split('/').collect();
    let ["sessions", workspace, session, _, ..] = parts.as_slice() else {
        return None;
    };
    if workspace.is_empty() || session.is_empty() {
        return None;
    }
    let absolute = |folder: &String| Path::new(folder).is_absolute() && !folder.contains('\0');
    index
        .get(WORKSPACES)
        .and_then(|bytes| workspace_root(bytes, workspace))
        .filter(absolute)
        .or_else(|| {
            index
                .get(SESSION_INDEX)
                .and_then(|bytes| indexed_work_dir(bytes, workspace, session))
                .filter(absolute)
        })
}

#[derive(Deserialize)]
struct Workspaces {
    #[serde(default)]
    workspaces: std::collections::BTreeMap<String, Workspace>,
}

#[derive(Deserialize)]
struct Workspace {
    root: Option<String>,
}

/// `workspaces.<workspace>.root`, when the index is readable and names one.
fn workspace_root(bytes: &[u8], workspace: &str) -> Option<String> {
    let index: Workspaces = serde_json::from_slice(bytes).ok()?;
    index
        .workspaces
        .get(workspace)?
        .root
        .clone()
        .filter(|root| !root.is_empty())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IndexedSession {
    session_dir: Option<String>,
    work_dir: Option<String>,
}

/// The `workDir` of the line whose `sessionDir` ends `/<workspace>/<session>`.
/// Only the lines that hold that text are parsed.
fn indexed_work_dir(bytes: &[u8], workspace: &str, session: &str) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    let tail = format!("/{workspace}/{session}");
    let needle = format!("{tail}\"");
    let mut from = 0;
    while let Some(found) = text[from..].find(&needle) {
        let at = from + found;
        let start = text[..at].rfind('\n').map_or(0, |newline| newline + 1);
        let end = text[at..]
            .find('\n')
            .map_or(text.len(), |newline| at + newline);
        if let Ok(line) = serde_json::from_str::<IndexedSession>(&text[start..end])
            && line
                .session_dir
                .as_deref()
                .is_some_and(|dir| dir.ends_with(&tail))
            && let Some(work_dir) = line.work_dir.filter(|dir| !dir.is_empty())
        {
            return Some(work_dir);
        }
        from = end;
    }
    None
}

#[cfg(test)]
mod tests {
    use rosetta_adapter_support::{AgentAdapter, FolderIndex, NamedPath, ProjectTakeIn};

    use super::{folder_index_paths, folder_of_path, named_path};
    use crate::KimiCodeAdapter;

    /// The fixtures' two indexes, as the farm wrote them with the working
    /// folder left as `<PROJECT>` (`groundtruth/kimi-code/fixtures/0.38.0`).
    const WORKSPACES: &str = include_str!(
        "../../../../groundtruth/kimi-code/fixtures/0.38.0/subagent/kimi-home/workspaces.json"
    );
    const SESSION_INDEX: &str = include_str!(
        "../../../../groundtruth/kimi-code/fixtures/0.38.0/subagent/kimi-home/session_index.jsonl"
    );
    const WORKSPACE: &str = "wd_project_87dbbc8da657";
    const SESSION: &str = "session_873ba5dd-4e9d-4733-89a5-a7b411338f94";

    fn name(owner: &str, session: &str) -> Option<NamedPath> {
        Some(NamedPath {
            owner: owner.to_owned(),
            session: Some(session.to_owned()),
            confirm: false,
        })
    }

    fn index(entries: &[(&str, &str)]) -> FolderIndex {
        entries
            .iter()
            .map(|(path, text)| {
                (
                    (*path).to_owned(),
                    text.replace("<PROJECT>", "/w/project")
                        .replace("<SCENARIO_DIR>", "/h/scenario")
                        .into_bytes(),
                )
            })
            .collect()
    }

    #[test]
    fn a_sessions_files_name_it_and_a_subagents_name_its_root() {
        let dir = format!("sessions/{WORKSPACE}/{SESSION}");
        assert_eq!(
            named_path(&format!("{dir}/agents/main/wire.jsonl")),
            name(SESSION, SESSION)
        );
        assert_eq!(
            named_path(&format!("{dir}/agents/agent-0/wire.jsonl")),
            name(SESSION, &format!("{SESSION}/agents/agent-0"))
        );
        assert_eq!(
            named_path(&format!("{dir}/state.json")),
            name(SESSION, SESSION)
        );
    }

    #[test]
    fn a_file_that_carries_no_session_is_named_by_nothing() {
        for path in [
            "workspaces.json",
            "session_index.jsonl",
            "sessions/wd_a_1/s1/logs/run.log",
            "sessions/wd_a_1/s1/agents/main/blobs/b1",
            "sessions/wd_a_1/s1/tasks/t1.json",
            "sessions/wd_a_1/s1/upcoming-goals.json",
            "sessions/wd_a_1//state.json",
            "sessions/wd_a_1/s1/agents//wire.jsonl",
            "config.toml",
        ] {
            assert_eq!(named_path(path), None, "{path}");
        }
    }

    #[test]
    fn a_workspace_is_named_by_its_index_and_the_session_index_stands_in() {
        let path = format!("sessions/{WORKSPACE}/{SESSION}/agents/agent-0/wire.jsonl");
        // By the workspaces index.
        let both = index(&[
            ("workspaces.json", WORKSPACES),
            ("session_index.jsonl", SESSION_INDEX),
        ]);
        assert_eq!(folder_of_path(&path, &both).as_deref(), Some("/w/project"));
        // By the session index alone.
        let sessions = index(&[("session_index.jsonl", SESSION_INDEX)]);
        assert_eq!(
            folder_of_path(
                &format!("sessions/{WORKSPACE}/{SESSION}/state.json"),
                &sessions
            )
            .as_deref(),
            Some("/w/project")
        );
        // A session the session index has no line for, in a workspace the
        // other index does not list, has no folder.
        assert_eq!(
            folder_of_path(
                &format!("sessions/{WORKSPACE}/session_other/state.json"),
                &sessions
            ),
            None
        );
        assert_eq!(folder_of_path(&path, &FolderIndex::new()), None);
    }

    #[test]
    fn the_workspace_index_wins_and_a_relative_folder_is_none() {
        let path = "sessions/wd_a_1/s1/state.json";
        let index = index(&[
            (
                "workspaces.json",
                r#"{"version":1,"workspaces":{"wd_a_1":{"root":"/w/a"},"wd_b_2":{"root":"b"}}}"#,
            ),
            (
                "session_index.jsonl",
                concat!(
                    r#"{"sessionId":"s1","sessionDir":"/h/sessions/wd_a_1/s1","workDir":"/w/elsewhere"}"#,
                    "\n",
                    r#"{"sessionId":"s2","sessionDir":"/h/sessions/wd_b_2/s2","workDir":"/w/b"}"#,
                    "\n",
                    r#"{"sessionId":"s3","sessionDir":"/h/sessions/wd_c_3/s3x","workDir":"/w/c"}"#,
                    "\n",
                ),
            ),
        ]);
        assert_eq!(folder_of_path(path, &index).as_deref(), Some("/w/a"));
        // A relative root is no folder: the session's own line stands in.
        assert_eq!(
            folder_of_path("sessions/wd_b_2/s2/state.json", &index).as_deref(),
            Some("/w/b")
        );
        // Only a line whose session folder ends with the session's own folder.
        assert_eq!(
            folder_of_path("sessions/wd_c_3/s3/state.json", &index),
            None
        );
    }

    #[test]
    fn an_unreadable_index_names_no_folder() {
        let index = FolderIndex::from([
            ("workspaces.json".to_owned(), b"{not json".to_vec()),
            ("session_index.jsonl".to_owned(), vec![0xff, 0xfe]),
        ]);
        assert_eq!(
            folder_of_path("sessions/wd_a_1/s1/state.json", &index),
            None
        );
    }

    #[test]
    fn the_index_is_the_two_files_present() {
        assert_eq!(
            folder_index_paths(&[
                "session_index.jsonl",
                "sessions/wd_a_1/s1/state.json",
                "workspaces.json",
                "sessions/workspaces.json",
            ]),
            ["session_index.jsonl", "workspaces.json"]
        );
        // One index alone is enough to ask for.
        assert_eq!(
            folder_index_paths(&["workspaces.json", "sessions/wd_a_1/s1/state.json"]),
            ["workspaces.json"]
        );
        // Sessions and no index: both are asked for, so the pass finds them
        // missing and says the project clause was skipped.
        assert_eq!(
            folder_index_paths(&["sessions/wd_a_1/s1/state.json", "config.toml"]),
            ["workspaces.json", "session_index.jsonl"]
        );
        // One name alone, as the pick asks whether a path is an index.
        assert!(
            !folder_index_paths(&["sessions/wd_a_1/s1/state.json"])
                .contains(&"sessions/wd_a_1/s1/state.json".to_owned())
        );
        assert!(folder_index_paths(&["config.toml"]).is_empty());
    }

    #[test]
    fn the_adapter_names_sessions_and_folders() {
        let adapter = KimiCodeAdapter;
        assert_eq!(adapter.project_take_in(), ProjectTakeIn::Names);
        assert_eq!(
            adapter.named_path("sessions/wd_a_1/s1/state.json"),
            name("s1", "s1")
        );
        assert_eq!(
            adapter.folder_index_paths(&["workspaces.json"]),
            ["workspaces.json"]
        );
        let index = FolderIndex::from([(
            "workspaces.json".to_owned(),
            br#"{"workspaces":{"wd_a_1":{"root":"/w/a"}}}"#.to_vec(),
        )]);
        assert_eq!(
            adapter
                .folder_of_path("sessions/wd_a_1/s1/state.json", &index)
                .as_deref(),
            Some("/w/a")
        );
    }
}
