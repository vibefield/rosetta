//! A leg's history on disk, under the work folder: a synthetic Claude Code
//! home from `bench-corpus`, or a clone of a frozen snapshot, beside the
//! projection the leg builds and the enrollment files it serves with.
//!
//! The work folder is `ROSETTA_BUDGET_WORK` when it is set, and a temporary
//! folder otherwise, removed at the end unless `ROSETTA_BUDGET_KEEP=1`.
//! Nothing is ever removed from a work folder that was named: a leg whose
//! folder is already there takes the next free `<leg>.N`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use rosetta_bench_corpus::{Agent, CorpusSpec, generate};

/// The work folder of one test.
pub struct Work {
    root: PathBuf,
    _temp: Option<tempfile::TempDir>,
}

impl Work {
    pub fn from_env() -> Self {
        if let Some(root) = std::env::var_os("ROSETTA_BUDGET_WORK") {
            let root = PathBuf::from(root);
            std::fs::create_dir_all(&root).expect("creating ROSETTA_BUDGET_WORK");
            return Self { root, _temp: None };
        }
        let temp = tempfile::Builder::new()
            .prefix("rosetta-budgets-")
            .tempdir()
            .expect("a temporary work folder");
        if std::env::var("ROSETTA_BUDGET_KEEP").as_deref() == Ok("1") {
            let root = temp.keep();
            eprintln!("# work folder kept: {}", root.display());
            Self { root, _temp: None }
        } else {
            Self {
                root: temp.path().to_path_buf(),
                _temp: Some(temp),
            }
        }
    }

    /// A folder of the leg's own, made empty.
    pub fn leg(&self, name: &str) -> PathBuf {
        let mut dir = self.root.join(name);
        let mut n = 2;
        while dir.exists() {
            dir = self.root.join(format!("{name}.{n}"));
            n += 1;
        }
        std::fs::create_dir_all(&dir).expect("creating the leg's folder");
        dir
    }
}

/// A leg's home, projection and enrollment files.
pub struct Home {
    pub dir: PathBuf,
    /// `--home`: the agents' own folders are under it.
    pub home: PathBuf,
    /// `--db`.
    pub db: PathBuf,
}

impl Home {
    fn at(dir: &Path) -> Self {
        let db = dir.join("idx/rosetta.db");
        std::fs::create_dir_all(db.parent().unwrap()).expect("the index folder");
        Self {
            dir: dir.to_path_buf(),
            home: dir.join("home"),
            db,
        }
    }

    /// A generated Claude Code history: `bench-corpus gen claude-code
    /// --sessions <sessions> --lines <lines> --seed <seed>`.
    pub fn generated(dir: &Path, sessions: u64, lines: u64, seed: u64) -> Self {
        let home = Self::at(dir);
        let spec = CorpusSpec::new(Agent::ClaudeCode, sessions, lines, seed);
        generate(&spec, &home.claude()).expect("generating the history");
        home
    }

    /// A clone of a frozen snapshot's `home` (a `bench-corpus snapshot`
    /// output): `cp -Rc` on macOS, `cp -R` elsewhere. Its files are frozen
    /// read-only; an append makes its own target writable.
    pub fn cloned(dir: &Path, snapshot: &Path) -> Self {
        let home = Self::at(dir);
        let source = snapshot.join("home");
        assert!(
            source.is_dir(),
            "{} is not a snapshot: it has no home/",
            snapshot.display()
        );
        let flags = if cfg!(target_os = "macos") {
            "-Rc"
        } else {
            "-R"
        };
        let status = Command::new("cp")
            .arg(flags)
            .arg(&source)
            .arg(&home.home)
            .status()
            .expect("running cp");
        assert!(status.success(), "cloning {}: {status}", source.display());
        home
    }

    /// The Claude Code root under the home.
    pub fn claude(&self) -> PathBuf {
        self.home.join(".claude")
    }

    /// A format-1 enrollment file consenting to `kinds`, with each extra
    /// root enrolled as a runtime of its own (`(root, label)`).
    pub fn enrollment(&self, name: &str, kinds: &[&str], roots: &[(&Path, &str)]) -> PathBuf {
        let runtimes: Vec<serde_json::Value> = roots
            .iter()
            .map(|(root, label)| {
                serde_json::json!({
                    "kind": "claude-code",
                    "data_root": root.to_string_lossy(),
                    "label": label,
                })
            })
            .collect();
        let file = serde_json::json!({
            "format": 1,
            "enabled_kinds": kinds,
            "runtimes": runtimes,
        });
        let path = self.dir.join(format!("{name}.json"));
        std::fs::write(&path, serde_json::to_vec_pretty(&file).unwrap())
            .expect("writing an enrollment file");
        path
    }

    /// A small Claude Code root beside the home, for a restart to add: its
    /// path and its conversations' native ids.
    pub fn extra_root(&self, name: &str, sessions: u64, seed: u64) -> (PathBuf, Vec<String>) {
        let root = self.dir.join(name).join(".claude");
        let spec = CorpusSpec::new(Agent::ClaudeCode, sessions, sessions * 30, seed);
        generate(&spec, &root).expect("generating the added root");
        let natives = transcripts(&root).into_keys().collect();
        (root, natives)
    }
}

/// One conversation's transcript.
#[derive(Debug, Clone)]
pub struct Transcript {
    pub path: PathBuf,
    pub bytes: u64,
}

/// The conversations of a Claude Code root, by native id: the
/// `projects/<slug>/<id>.jsonl` files (subagents are not conversations).
pub fn transcripts(claude_root: &Path) -> BTreeMap<String, Transcript> {
    let mut out = BTreeMap::new();
    let Ok(projects) = std::fs::read_dir(claude_root.join("projects")) else {
        return out;
    };
    for folder in projects.map_while(Result::ok) {
        let Ok(files) = std::fs::read_dir(folder.path()) else {
            continue;
        };
        for file in files.map_while(Result::ok) {
            let path = file.path();
            if path.extension().is_none_or(|ext| ext != "jsonl") || !path.is_file() {
                continue;
            }
            let native = path.file_stem().unwrap().to_string_lossy().into_owned();
            let bytes = file.metadata().map(|meta| meta.len()).unwrap_or(0);
            out.insert(native, Transcript { path, bytes });
        }
    }
    out
}

/// The native ids of the subagents under a Claude Code root:
/// `projects/<slug>/<session>/subagents/agent-<id>.jsonl`.
pub fn subagents(claude_root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(projects) = std::fs::read_dir(claude_root.join("projects")) else {
        return out;
    };
    for folder in projects.map_while(Result::ok) {
        let Ok(sessions) = std::fs::read_dir(folder.path()) else {
            continue;
        };
        for session in sessions.map_while(Result::ok) {
            let Ok(files) = std::fs::read_dir(session.path().join("subagents")) else {
                continue;
            };
            for file in files.map_while(Result::ok) {
                let name = file.file_name().to_string_lossy().into_owned();
                if let Some(id) = name
                    .strip_prefix("agent-")
                    .and_then(|rest| rest.strip_suffix(".jsonl"))
                {
                    out.push(id.to_owned());
                }
            }
        }
    }
    out.sort();
    out
}

/// Make a frozen file writable by its owner, so a leg can append to it.
pub fn writable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .expect("a transcript")
            .permissions()
            .mode();
        if mode & 0o200 == 0 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | 0o200))
                .expect("making a transcript writable");
        }
    }
    #[cfg(not(unix))]
    {
        let mut permissions = std::fs::metadata(path).expect("a transcript").permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(path, permissions).expect("making a transcript writable");
    }
}

/// What the projection's statistics say of the parent index, and how many
/// sessions have a parent: read from a stopped daemon's file, never written.
pub fn parent_statistic(db: &Path) -> String {
    use rusqlite::OpenFlags;
    let uri = format!("file:{}?immutable=1", db.display());
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    ) else {
        return "unreadable".into();
    };
    let stat: Option<String> = conn
        .query_row(
            "SELECT stat FROM sqlite_stat1 WHERE idx = 'session_parent'",
            [],
            |row| row.get(0),
        )
        .ok();
    let children: Option<i64> = conn
        .query_row(
            "SELECT COUNT(*) FROM session WHERE parent_session_id IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .ok();
    format!(
        "session_parent statistic {}, {} sessions with a parent",
        stat.map_or("none".into(), |stat| format!("{stat:?}")),
        children.map_or("unknown".into(), |count| count.to_string())
    )
}
