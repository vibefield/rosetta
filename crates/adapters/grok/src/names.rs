//! Which session a path belongs to, and which working folder, read from its
//! name alone.
//!
//! Grok Build keeps a session as files in a folder named after the session,
//! inside a folder named after the working folder it ran in:
//!
//! - `sessions/<folder>/<session>/updates.jsonl`, the conversation, whose
//!   records carry the session's id;
//! - `sessions/<folder>/<session>/summary.json`, its summary, whose `info.id`
//!   is the session;
//! - `sessions/<folder>/<parent>/subagents/<child>/meta.json`, the record of a
//!   subagent, kept in its parent's folder.
//!
//! So each name gives the session its content reports, and a subagent's
//! record also teaches which session it hangs under. A subagent's own
//! conversation sits in a folder of its own (`sessions/<folder>/<child>/`),
//! named by nothing but its id: it comes with its root through the record.
//!
//! `<folder>` is the working folder percent-encoded (`/w/app` is
//! `%2Fw%2Fapp`). Where that name would pass the 255 bytes a file name may
//! take, Grok names the folder by a slug and a hash instead and writes the
//! working folder into `sessions/<folder>/.cwd`. The folder a session ran in
//! is therefore that marker's text where it exists, else the folder's name
//! decoded; a name that decodes to no absolute path names no folder.

use rosetta_adapter_support::{FolderIndex, NamedPath};

use crate::spec;

/// The file that holds a working folder whose encoded name would be too
/// long (`layout.toml`, stream `cwd-marker`).
const CWD_MARKER: &str = ".cwd";

/// The session tree `relative_path` belongs to, and the session its content
/// reports, from the path alone. `None` for a path of a stream that carries
/// no session, a path the layout does not claim, and a name with an empty id.
/// Pure: nothing is opened.
pub(crate) fn named_path(relative_path: &str) -> Option<NamedPath> {
    let stream = spec::doc().matching_stream(relative_path)?;
    let parts: Vec<&str> = relative_path.split('/').collect();
    match (stream.id.as_str(), parts.as_slice()) {
        (spec::UPDATES | spec::SUMMARY, ["sessions", _, session, _]) => own(session),
        (spec::SUBAGENTS, ["sessions", _, parent, "subagents", child, "meta.json"]) => {
            (!parent.is_empty() && !child.is_empty()).then(|| NamedPath {
                owner: (*parent).to_owned(),
                session: Some((*child).to_owned()),
                confirm: false,
            })
        }
        _ => None,
    }
}

/// A file of a session's own folder: its tree, as far as the name knows, and
/// its content are that session.
fn own(session: &str) -> Option<NamedPath> {
    (!session.is_empty()).then(|| NamedPath {
        owner: session.to_owned(),
        session: Some(session.to_owned()),
        confirm: false,
    })
}

/// The working-folder markers among `names`: `sessions/<folder>/.cwd`.
pub(crate) fn folder_index_paths(names: &[&str]) -> Vec<String> {
    names
        .iter()
        .filter(|name| marker_folder(name).is_some())
        .map(|name| (*name).to_owned())
        .collect()
}

/// The working folder the session folder holding `relative_path` stands
/// for: the folder's marker, when `index` holds one, else its decoded name.
/// Only an absolute path is a folder.
pub(crate) fn folder_of_path(relative_path: &str, index: &FolderIndex) -> Option<String> {
    let parts: Vec<&str> = relative_path.split('/').collect();
    let ["sessions", folder, _session, _, ..] = parts.as_slice() else {
        return None;
    };
    if folder.is_empty() {
        return None;
    }
    let named = match index.get(&format!("sessions/{folder}/{CWD_MARKER}")) {
        Some(marker) => std::str::from_utf8(marker).ok()?.trim().to_owned(),
        None => percent_encoding::percent_decode_str(folder)
            .decode_utf8()
            .ok()?
            .into_owned(),
    };
    (named.starts_with('/') && !named.contains('\0')).then_some(named)
}

/// The encoded folder a marker path stands in, when `relative_path` is one.
fn marker_folder(relative_path: &str) -> Option<&str> {
    let parts: Vec<&str> = relative_path.split('/').collect();
    match parts.as_slice() {
        ["sessions", folder, CWD_MARKER] if !folder.is_empty() => Some(*folder),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use rosetta_adapter_support::{AgentAdapter, FolderIndex, NamedPath, ProjectTakeIn};

    use super::{folder_index_paths, folder_of_path, named_path};
    use crate::GrokAdapter;

    fn name(owner: &str, session: &str) -> Option<NamedPath> {
        Some(NamedPath {
            owner: owner.to_owned(),
            session: Some(session.to_owned()),
            confirm: false,
        })
    }

    #[test]
    fn a_sessions_files_name_it() {
        for file in ["updates.jsonl", "summary.json"] {
            assert_eq!(
                named_path(&format!("sessions/%2Fu%2Fw/abc/{file}")),
                name("abc", "abc"),
                "{file}"
            );
        }
        // The fixture's own path.
        assert_eq!(
            named_path(
                "sessions/%2Fprivate%2Ftmp%2Frosetta-farm%2Ftool-use%2Fproject/\
                 01a03752-db6d-7210-a3d4-672b775ae289/updates.jsonl"
            ),
            name(
                "01a03752-db6d-7210-a3d4-672b775ae289",
                "01a03752-db6d-7210-a3d4-672b775ae289"
            )
        );
    }

    #[test]
    fn a_subagents_record_names_its_parent_and_itself() {
        assert_eq!(
            named_path("sessions/%2Fu%2Fw/abc/subagents/def/meta.json"),
            name("abc", "def")
        );
    }

    #[test]
    fn a_file_that_carries_no_session_is_named_by_nothing() {
        for path in [
            "sessions/%2Fu%2Fw/abc/chat_history.jsonl",
            "sessions/%2Fu%2Fw/abc/events.jsonl",
            "sessions/%2Fu%2Fw/abc/signals.json",
            "sessions/%2Fu%2Fw/abc/terminal/call_1.log",
            "sessions/%2Fu%2Fw/prompt_history.jsonl",
            "sessions/%2Fu%2Fw/.cwd",
            "sessions/session_search.sqlite",
            "config.toml",
            "elsewhere/abc/updates.jsonl",
        ] {
            assert_eq!(named_path(path), None, "{path}");
        }
    }

    #[test]
    fn a_folder_is_its_decoded_name_and_the_marker_wins() {
        let empty = FolderIndex::new();
        assert_eq!(
            folder_of_path("sessions/%2Fu%2Fw/abc/updates.jsonl", &empty).as_deref(),
            Some("/u/w")
        );
        assert_eq!(
            folder_of_path("sessions/%2Fu%2Fw/abc/subagents/def/meta.json", &empty).as_deref(),
            Some("/u/w")
        );
        // A `%` in the folder is itself escaped, so it decodes exactly.
        assert_eq!(
            folder_of_path("sessions/%2Fu%2F50%25%20off/abc/summary.json", &empty).as_deref(),
            Some("/u/50% off")
        );

        let index = FolderIndex::from([(
            "sessions/long-slug-1f2e3d/.cwd".to_owned(),
            b"/u/a very long folder\n".to_vec(),
        )]);
        assert_eq!(
            folder_of_path("sessions/long-slug-1f2e3d/abc/updates.jsonl", &index).as_deref(),
            Some("/u/a very long folder")
        );
        // Without its marker, a slug decodes to no absolute path.
        assert_eq!(
            folder_of_path("sessions/long-slug-1f2e3d/abc/updates.jsonl", &empty),
            None
        );
        // A marker that names no absolute path names no folder.
        let relative = FolderIndex::from([(
            "sessions/%2Fu%2Fw/.cwd".to_owned(),
            b"relative/folder".to_vec(),
        )]);
        assert_eq!(
            folder_of_path("sessions/%2Fu%2Fw/abc/updates.jsonl", &relative),
            None
        );
    }

    #[test]
    fn a_name_that_decodes_to_no_folder_names_none() {
        let empty = FolderIndex::new();
        for path in [
            "sessions/%FF%FE/abc/updates.jsonl",
            "sessions/u%2Fw/abc/updates.jsonl",
            "sessions/%2Fu%00w/abc/updates.jsonl",
            "sessions/%2Fu%2Fw/.cwd",
            "sessions/%2Fu%2Fw/prompt_history.jsonl",
            "sessions//abc/updates.jsonl",
        ] {
            assert_eq!(folder_of_path(path, &empty), None, "{path}");
        }
    }

    #[test]
    fn the_index_is_the_markers_present() {
        assert_eq!(
            folder_index_paths(&[
                "sessions/%2Fu%2Fw/.cwd",
                "sessions/long-slug-1f2e3d/.cwd",
                "sessions/%2Fu%2Fw/abc/updates.jsonl",
                "sessions/.cwd",
                "sessions//.cwd",
                "config.toml",
            ]),
            ["sessions/%2Fu%2Fw/.cwd", "sessions/long-slug-1f2e3d/.cwd"]
        );
    }

    #[test]
    fn the_adapter_names_sessions_and_folders() {
        let adapter = GrokAdapter;
        assert_eq!(adapter.project_take_in(), ProjectTakeIn::Names);
        assert_eq!(
            adapter.named_path("sessions/%2Fu%2Fw/abc/subagents/def/meta.json"),
            name("abc", "def")
        );
        assert_eq!(
            adapter
                .folder_of_path("sessions/%2Fu%2Fw/abc/updates.jsonl", &FolderIndex::new())
                .as_deref(),
            Some("/u/w")
        );
        assert_eq!(
            adapter.folder_index_paths(&["sessions/%2Fu%2Fw/.cwd"]),
            ["sessions/%2Fu%2Fw/.cwd"]
        );
    }
}
