//! What the agents' own roots hold now, for `/api/session-sources`.
//!
//! A root is walked as the roll call walks it: by the adapter's layout, no
//! file opened, each transcript's session read from its name by the adapter
//! alone. One walk answers for every session of a root and is kept for
//! [`ROSTER_TTL`]; a caller that asks for a fresh look gets one that began
//! after it asked. Nothing here writes, and nothing here is persisted: a
//! session whose transcript is gone stays in its store and reads as before.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rosetta_adapter_support::AgentAdapter;
use rosetta_pipeline::{IngestOptions, Instrument, SessionRoster, discover_root, expand_data_root};
use rosetta_server::SessionSourceProbe;

/// How long one walk of a root answers for callers that do not ask for a
/// fresh one. An agent clears its own old sessions when it starts and a
/// person deletes one by hand, so a list may trail the disk by this much.
const ROSTER_TTL: Duration = Duration::from_secs(60);

/// One root's last walk. `None`: the walk failed, or the agent's sessions are
/// not files of their own.
#[derive(Default)]
struct Walked {
    began: Option<Instant>,
    roster: Option<SessionRoster>,
}

/// One runtime's root: its agent kind and the identity string of its root.
type RootKey = (String, String);

pub(crate) struct RootRosters {
    adapters: Vec<&'static dyn AgentAdapter>,
    home: PathBuf,
    /// A root's slot is locked for the length of its walk, so callers that
    /// ask together share one walk.
    roots: Mutex<HashMap<RootKey, Arc<Mutex<Walked>>>>,
}

impl RootRosters {
    pub(crate) fn new(adapters: Vec<&'static dyn AgentAdapter>, home: PathBuf) -> Self {
        Self {
            adapters,
            home,
            roots: Mutex::default(),
        }
    }

    /// The roster of `data_root` for `adapter`, from a walk no older than
    /// [`ROSTER_TTL`], or, when `fresh`, from one that began after this call
    /// did.
    fn roster<R>(
        &self,
        adapter: &'static dyn AgentAdapter,
        data_root: &str,
        fresh: bool,
        read: impl FnOnce(Option<&SessionRoster>) -> R,
    ) -> R {
        let asked = Instant::now();
        let slot = self
            .roots
            .lock()
            .expect("session rosters poisoned")
            .entry((adapter.kind().to_owned(), data_root.to_owned()))
            .or_default()
            .clone();
        let mut walked = slot.lock().expect("session roster poisoned");
        let current = walked.began.is_some_and(|began| {
            if fresh {
                began >= asked
            } else {
                began.elapsed() < ROSTER_TTL
            }
        });
        if !current {
            let began = Instant::now();
            let root = expand_data_root(data_root, &self.home);
            walked.roster = discover_root(
                adapter,
                data_root,
                &root,
                &IngestOptions::default(),
                &Instrument::new(),
            )
            .ok()
            .and_then(|census| census.roster);
            walked.began = Some(began);
        }
        read(walked.roster.as_ref())
    }
}

impl SessionSourceProbe for RootRosters {
    fn present(
        &self,
        kind: &str,
        data_root: &str,
        native_session_ids: &[String],
        fresh: bool,
    ) -> Vec<Option<bool>> {
        let Some(adapter) = self
            .adapters
            .iter()
            .copied()
            .find(|adapter| adapter.kind() == kind)
        else {
            return vec![None; native_session_ids.len()];
        };
        self.roster(adapter, data_root, fresh, |roster| {
            native_session_ids
                .iter()
                .map(|id| roster.and_then(|roster| roster.holds(id)))
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use rosetta_adapter_claude_code::ClaudeCodeAdapter;
    use rosetta_adapter_codex::CodexAdapter;
    use rosetta_adapter_hermes::HermesAdapter;
    use tempfile::TempDir;

    use super::*;

    fn write(home: &Path, relative: &str) {
        let path = home.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"{}\n").unwrap();
    }

    fn rosters(home: &Path) -> RootRosters {
        RootRosters::new(
            vec![&ClaudeCodeAdapter, &CodexAdapter, &HermesAdapter],
            home.to_path_buf(),
        )
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    const THREAD: &str = "019c0000-0000-7000-8000-000000000001";

    #[test]
    fn a_session_is_present_while_a_transcript_of_its_name_is_in_the_root() {
        let home = TempDir::new().unwrap();
        write(home.path(), ".claude/projects/-w-app/main.jsonl");
        write(
            home.path(),
            ".claude/projects/-w-app/main/subagents/agent-child.jsonl",
        );
        let probe = rosters(home.path());
        assert_eq!(
            probe.present(
                "claude-code",
                "~/.claude",
                &ids(&["main", "child", "cleared"]),
                false
            ),
            [Some(true), Some(true), Some(false)]
        );
    }

    #[test]
    fn an_archived_or_compressed_transcript_still_names_its_session() {
        let home = TempDir::new().unwrap();
        write(
            home.path(),
            &format!(".codex/archived_sessions/rollout-2026-08-24T10-00-00-{THREAD}.jsonl.zst"),
        );
        let probe = rosters(home.path());
        assert_eq!(
            probe.present("codex", "~/.codex", &ids(&[THREAD, "other"]), false),
            [Some(true), Some(false)]
        );
    }

    #[test]
    fn a_root_that_is_not_there_holds_no_session() {
        let home = TempDir::new().unwrap();
        let probe = rosters(home.path());
        assert_eq!(
            probe.present("claude-code", "~/.claude", &ids(&["main"]), false),
            [Some(false)]
        );
        // An enrolled root is absolute, and is walked where it says.
        let enrolled = home.path().join("profile/.claude");
        let data_root = enrolled.to_str().unwrap();
        assert_eq!(
            probe.present("claude-code", data_root, &ids(&["main"]), false),
            [Some(false)]
        );
        write(&enrolled, "projects/-w-app/main.jsonl");
        assert_eq!(
            probe.present("claude-code", data_root, &ids(&["main"]), true),
            [Some(true)]
        );
    }

    #[test]
    fn what_cannot_be_said_is_never_said_as_absent() {
        let home = TempDir::new().unwrap();
        write(home.path(), ".hermes/state.db");
        // A transcript whose name does not say its session.
        write(
            home.path(),
            ".codex/sessions/2026/08/24/rollout-unnamed.jsonl",
        );
        write(
            home.path(),
            &format!(".codex/sessions/2026/08/24/rollout-2026-08-24T10-00-00-{THREAD}.jsonl"),
        );
        let probe = rosters(home.path());
        // Sessions that are rows of a shared database.
        assert_eq!(
            probe.present("hermes", "~/.hermes", &ids(&["s1"]), false),
            [None]
        );
        // A named session is present; one not named may be the unnamed file.
        assert_eq!(
            probe.present("codex", "~/.codex", &ids(&[THREAD, "other"]), false),
            [Some(true), None]
        );
        // An agent this daemon has no adapter for.
        assert_eq!(
            probe.present("unknown", "~/.unknown", &ids(&["s1"]), false),
            [None]
        );
    }

    #[test]
    fn a_kept_walk_answers_until_a_fresh_look_is_asked() {
        let home = TempDir::new().unwrap();
        write(home.path(), ".claude/projects/-w-app/main.jsonl");
        let probe = rosters(home.path());
        let ask = |fresh| probe.present("claude-code", "~/.claude", &ids(&["main"]), fresh);
        assert_eq!(ask(false), [Some(true)]);
        std::fs::remove_file(home.path().join(".claude/projects/-w-app/main.jsonl")).unwrap();
        assert_eq!(ask(false), [Some(true)], "the kept walk still answers");
        assert_eq!(ask(true), [Some(false)], "a fresh look sees it gone");
        assert_eq!(ask(false), [Some(false)], "and is the walk kept after");
    }
}
