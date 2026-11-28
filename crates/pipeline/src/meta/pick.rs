//! Which files a pass that opens only chosen sessions reads, decided from
//! names alone.
//!
//! A source that takes in by session or by project is never read whole. The
//! pick turns its take-in into a list of the inventory's files without
//! opening one transcript: an adapter says which session a path belongs to
//! from the path alone ([`AgentAdapter::named_path`]), and, where its folders
//! carry a working folder's name, which folder a path stands for. The only
//! files the pick itself opens are the small folder index files an adapter
//! asks for. A path whose name says nothing is not picked, and so an adapter
//! that names no path reads nothing: there is no fall back to a whole read.
//!
//! A path is picked by session when the root of its tree, as the names teach
//! it, is a taken-in id: a child goes where its root goes, so naming a child
//! whose root is not taken in opens nothing of that tree.
//!
//! What the names said is then checked against what the files hold
//! ([`super::verify`]).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;

use rosetta_adapter_support::{AgentAdapter, FolderIndex, NamedPath, ProjectTakeIn};
use rosetta_capture::ScannedFile;
use rosetta_core::ids;
use rosetta_core::rows::RuntimeRow;

use super::bound_db::{self, DbSelection};
use crate::instrument::{Instrument, Metric};
use crate::{CwdExclusions, IngestOptions, PipelineError, TakeIn};

/// The most links followed from a session to the session whose tree holds
/// it, as names teach them. A longer chain, or a cycle, reaches nothing.
const MAX_ROOT_LINKS: usize = 16;

/// The most bytes of one folder index file that are read.
const FOLDER_INDEX_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// The most bytes of folder index files one pass reads in all. What is read
/// is kept with the pick's names for as long as they are asked.
const FOLDER_INDEX_MAX_TOTAL_BYTES: u64 = 32 * 1024 * 1024;

/// The most bytes of folder index files read: of one file, and of all.
#[derive(Debug, Clone, Copy)]
struct IndexBounds {
    each: u64,
    total: u64,
}

/// The bounds every pass reads its folder index files within.
const FOLDER_INDEX_BOUNDS: IndexBounds = IndexBounds {
    each: FOLDER_INDEX_MAX_BYTES,
    total: FOLDER_INDEX_MAX_TOTAL_BYTES,
};

/// What one pass picked.
#[derive(Debug)]
pub(super) struct Pick {
    /// The inventory's files the pass reads, in inventory order.
    pub files: Vec<ScannedFile>,
    /// Each picked file's name, keyed as the source read from it is rostered
    /// ([`name_key`]).
    pub named: BTreeMap<String, NamedPath>,
    /// Every native id picked: named by the source, found by a database, or
    /// found under a taken-in project.
    pub ids: BTreeSet<String>,
    /// Projects were taken in and could not be applied by name: nothing was
    /// picked by project.
    pub project_clause_skipped: bool,
    /// Session ids of the sessions whose folder, by its name or by a
    /// database's row, the source leaves out. Nothing of them was picked.
    pub left_out: BTreeSet<String>,
    /// The named ids that picked no path and that no database confirmed.
    pub not_found: BTreeSet<String>,
    /// The names, for whatever looks at a path after this pass.
    pub names: PickNames,
}

/// The names one pass picked by. It travels with the roster's dependency
/// index, so that a path seen later (a hint, a poll's sighting, a source to
/// re-read) can be asked about without opening it.
#[derive(Debug, Clone, Default)]
pub(crate) struct PickNames {
    /// Every native id picked.
    ids: BTreeSet<String>,
    /// Of `ids`, those found under a taken-in project and by nothing else.
    by_project: BTreeSet<String>,
    /// A session, and the session whose tree holds its paths, as a name said
    /// it. `None` where two names disagree: such a link leads nowhere.
    roots: BTreeMap<String, Option<String>>,
    /// Native ids whose folder, by its name or by a database's row, the
    /// source leaves out.
    left_out: BTreeSet<String>,
    /// The folders by name, where the project clause was applied by name.
    folders: Option<Folders>,
    /// What the databases answered.
    db: DbSelection,
}

/// A working folder for each path, by name, and the source's two project
/// lists it is matched against.
#[derive(Debug, Clone)]
struct Folders {
    index: FolderIndex,
    taken_in: CwdExclusions,
    left_out: CwdExclusions,
}

/// Where a path's folder, by its name, stands in the source's project lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// Under a folder the source leaves out.
    LeftOut,
    /// Under a taken-in project, and not left out.
    TakenIn,
    /// Under neither, or the name does not say.
    Elsewhere,
}

impl PickNames {
    /// Whether these names pick the file at `relative_path`: a path whose
    /// tree's root (its owner, or its owner's learned root) was picked; a
    /// path whose folder,
    /// by its name, is under a taken-in project; a folder index file; a
    /// database the pick keeps. Pure: nothing is opened.
    ///
    /// A path in a folder the source leaves out is never admitted, and
    /// neither is one whose name says nothing.
    pub(crate) fn admits(&self, adapter: &dyn AgentAdapter, relative_path: &str) -> bool {
        if self.is_index_path(adapter, relative_path)
            || bound_db::keeps_database(adapter, relative_path, &self.db)
        {
            return true;
        }
        adapter
            .named_path(relative_path)
            .is_some_and(|name| self.picks(adapter, relative_path, &name))
    }

    /// Whether these names pick the member `native` of the file at `file`
    /// (rostered as `<file>#<native>`). A member of a database the pick
    /// keeps is picked only when that database opened its session for the
    /// pick: a shared database kept for one session holds others the pass
    /// does not read, and one that did not answer the pick opened nothing.
    /// Any other member goes with its file, as a document's members go with
    /// the document its name picks. Pure: nothing is opened.
    pub(crate) fn admits_member(
        &self,
        adapter: &dyn AgentAdapter,
        file: &str,
        native: &str,
    ) -> bool {
        if bound_db::keeps_database(adapter, file, &self.db) {
            bound_db::opens(file, native, &self.db)
        } else {
            self.admits(adapter, file)
        }
    }

    /// Every native id the pass picked.
    pub(crate) fn ids(&self) -> &BTreeSet<String> {
        &self.ids
    }

    /// What the databases answered the pick.
    pub(crate) fn db(&self) -> &DbSelection {
        &self.db
    }

    /// Whether `native` was found under a taken-in project and named by
    /// nothing else, so that its folder is the only reason it was opened.
    pub(super) fn by_project_alone(&self, native: &str) -> bool {
        self.by_project.contains(native)
    }

    fn is_index_path(&self, adapter: &dyn AgentAdapter, relative_path: &str) -> bool {
        self.folders.as_ref().is_some_and(|folders| {
            folders.index.contains_key(relative_path)
                || adapter
                    .folder_index_paths(&[relative_path])
                    .iter()
                    .any(|path| path == relative_path)
        })
    }

    fn place(&self, adapter: &dyn AgentAdapter, relative_path: &str) -> Place {
        let Some(folders) = &self.folders else {
            return Place::Elsewhere;
        };
        let Some(folder) = adapter.folder_of_path(relative_path, &folders.index) else {
            return Place::Elsewhere;
        };
        if folders.left_out.excludes(&folder) {
            Place::LeftOut
        } else if folders.taken_in.excludes(&folder) {
            Place::TakenIn
        } else {
            Place::Elsewhere
        }
    }

    fn picks(&self, adapter: &dyn AgentAdapter, relative_path: &str, name: &NamedPath) -> bool {
        if name.confirm && !self.db.confirmed.contains(&name.owner) {
            return false;
        }
        // A child is judged on its root, as Select judges it: an agent that
        // names a child's own files by the child's working folder would
        // otherwise read less of a taken-in root's child than the same
        // filters read whole, or open a left-out root's child.
        if self.is_linked(&name.owner) {
            return self.root_is_picked(&name.owner);
        }
        match self.place(adapter, relative_path) {
            Place::LeftOut => false,
            Place::TakenIn => !self.left_out.contains(&name.owner),
            Place::Elsewhere => self.root_is_picked(&name.owner),
        }
    }

    /// Whether the names link `owner` to a root session: some name puts it
    /// under another session, and no two names disagree about which.
    fn is_linked(&self, owner: &str) -> bool {
        matches!(self.roots.get(owner), Some(Some(_)))
    }

    /// Whether the root of `owner`'s tree, as the names teach it, was picked:
    /// `owner` itself where no name puts it under another session, else the
    /// session its learned links lead to within [`MAX_ROOT_LINKS`] links. A
    /// child goes where its root goes, so a picked id whose root is not
    /// picked opens nothing of its tree. A longer chain, a cycle, two names
    /// that disagree about a link, and a session whose folder the source
    /// leaves out reach nothing.
    fn root_is_picked(&self, owner: &str) -> bool {
        let mut current = owner;
        for _ in 0..=MAX_ROOT_LINKS {
            if self.left_out.contains(current) {
                return false;
            }
            match self.roots.get(current) {
                None => return self.ids.contains(current),
                Some(Some(root)) => current = root,
                Some(None) => return false,
            }
        }
        false
    }

    fn learn_root(&mut self, session: &str, owner: &str) {
        match self.roots.get_mut(session) {
            None => {
                self.roots
                    .insert(session.to_owned(), Some(owner.to_owned()));
            }
            Some(root) => {
                if root.as_deref() != Some(owner) {
                    *root = None;
                }
            }
        }
    }
}

/// The path a source read from `relative_path` is rostered under: its
/// logical path where the adapter locates transcripts, else the path itself.
/// A document's members are rostered as `<path>#<native id>`.
pub(super) fn name_key(adapter: &dyn AgentAdapter, relative_path: &str) -> String {
    adapter.transcript_location(relative_path).map_or_else(
        || relative_path.to_owned(),
        |location| location.logical_path,
    )
}

/// The names of `files`, keyed by [`name_key`].
pub(super) fn names_of(
    adapter: &dyn AgentAdapter,
    files: &[ScannedFile],
) -> BTreeMap<String, NamedPath> {
    files
        .iter()
        .filter_map(|file| {
            adapter
                .named_path(&file.relative_path)
                .map(|name| (name_key(adapter, &file.relative_path), name))
        })
        .collect()
}

/// Pick, from `inventory`, the files a pass over `take_in` reads. Opens only
/// what each step names, and no transcript:
///
/// 1. the shared databases are asked, in place, which chosen sessions they
///    hold ([`bound_db::expand`]);
/// 2. the ids are the named ones and the ones a database found;
/// 3. where projects are taken in and the agent's folders carry names, the
///    folder index files are read whole (at most 4 MiB each, 32 MiB in all;
///    over either the clause is skipped) and every
///    session whose folder is under a taken-in project becomes an id, except
///    under a folder the source leaves out, where nothing is picked at all;
/// 4. a path is picked when the root of its tree (its owner, or the root its
///    owner's names lead to) is an id, or when its folder, by name, is under
///    a taken-in project.
///
/// A project clause that cannot be applied by name is skipped and said in
/// [`Pick::project_clause_skipped`]; it never widens the pick.
#[allow(clippy::too_many_arguments)]
pub(super) fn pick(
    adapter: &dyn AgentAdapter,
    runtime: &RuntimeRow,
    root: &Path,
    inventory: &[ScannedFile],
    truncated: bool,
    take_in: &TakeIn,
    opts: &IngestOptions,
    instrument: &Instrument,
) -> Result<Pick, PipelineError> {
    opts.check_cancelled()?;
    let db = bound_db::expand(adapter, root, inventory, take_in, opts, instrument)?;
    let named: Vec<Option<NamedPath>> = inventory
        .iter()
        .map(|file| adapter.named_path(&file.relative_path))
        .collect();

    let mut names = PickNames {
        ids: take_in.sessions.union(&db.sessions).cloned().collect(),
        left_out: db.left_out.clone(),
        db,
        ..PickNames::default()
    };
    for name in named.iter().flatten() {
        if let Some(session) = &name.session
            && *session != name.owner
        {
            names.learn_root(session, &name.owner);
        }
    }

    let mut project_clause_skipped = false;
    if !take_in.projects.is_empty() {
        match adapter.project_take_in() {
            ProjectTakeIn::Names => {
                match read_folder_index(
                    adapter,
                    root,
                    inventory,
                    truncated,
                    opts,
                    instrument,
                    FOLDER_INDEX_BOUNDS,
                )? {
                    Some(index) => {
                        names.folders = Some(Folders {
                            index,
                            taken_in: take_in.projects.clone(),
                            left_out: take_in.excluded_projects.clone(),
                        });
                        let mut found = BTreeSet::new();
                        for (file, name) in inventory.iter().zip(&named) {
                            let Some(name) = name else {
                                continue;
                            };
                            // A path of a child the names link to its root
                            // goes where that root goes, whatever folder the
                            // child's own name gives.
                            if names.is_linked(&name.owner) {
                                continue;
                            }
                            match names.place(adapter, &file.relative_path) {
                                Place::LeftOut => {
                                    names.left_out.insert(name.owner.clone());
                                }
                                Place::TakenIn => {
                                    found.insert(name.owner.clone());
                                }
                                Place::Elsewhere => {}
                            }
                        }
                        names.by_project = found.difference(&names.ids).cloned().collect();
                        names.ids.extend(found);
                    }
                    None => project_clause_skipped = true,
                }
            }
            // The databases were asked in step 1.
            ProjectTakeIn::Columns => project_clause_skipped = names.db.project_unsupported,
            ProjectTakeIn::None => project_clause_skipped = true,
        }
    }
    // A folder the source leaves out wins over every way of being picked.
    names.ids.retain(|id| !names.left_out.contains(id));
    names.by_project.retain(|id| !names.left_out.contains(id));

    let mut files = Vec::new();
    let mut picked_names = BTreeMap::new();
    // The sessions the picked paths are, or lie in the tree of, by name.
    let mut found = BTreeSet::new();
    for (file, name) in inventory.iter().zip(named) {
        if bound_db::keeps_database(adapter, &file.relative_path, &names.db) {
            files.push(file.clone());
            continue;
        }
        let Some(name) = name else {
            continue;
        };
        if !names.picks(adapter, &file.relative_path, &name) {
            continue;
        }
        files.push(file.clone());
        found.insert(name.owner.clone());
        found.extend(name.session.clone());
        picked_names.insert(name_key(adapter, &file.relative_path), name);
    }

    // A named id is found when a picked path is its own or lies in its tree,
    // when its folder is one the source leaves out, or when a database
    // confirmed it.
    let unseen = |id: &&String| !found.contains(*id) && !names.left_out.contains(*id);
    let not_found = take_in
        .sessions
        .iter()
        .filter(|id| !names.db.confirmed.contains(*id))
        .chain(&names.db.not_found)
        .filter(unseen)
        .cloned()
        .collect();

    Ok(Pick {
        files,
        named: picked_names,
        ids: names.ids.clone(),
        project_clause_skipped,
        left_out: names
            .left_out
            .iter()
            .map(|native| ids::session_id(&runtime.id, native))
            .collect(),
        not_found,
        names,
    })
}

/// Read whole the folder index files the adapter asks for. `None`: folders
/// cannot be told by name in this pass, so nothing is picked by project.
///
/// That is the answer when the walk was truncated (an index file may be
/// missing from it, and part of an index could name the wrong folder), when
/// the adapter asks for a file the walk did not list, when a file is over
/// its bound or cannot be read, and when the files together are over theirs
/// ([`FOLDER_INDEX_MAX_TOTAL_BYTES`]; every pass passes
/// [`FOLDER_INDEX_BOUNDS`]). The sizes the walk listed are held to both
/// bounds before the first file is opened, and the bytes read to both as
/// they are read, so a file that grew after the walk changes nothing.
fn read_folder_index(
    adapter: &dyn AgentAdapter,
    root: &Path,
    inventory: &[ScannedFile],
    truncated: bool,
    opts: &IngestOptions,
    instrument: &Instrument,
    bounds: IndexBounds,
) -> Result<Option<FolderIndex>, PipelineError> {
    if truncated {
        return Ok(None);
    }
    let sizes: BTreeMap<&str, u64> = inventory
        .iter()
        .map(|file| (file.relative_path.as_str(), file.size))
        .collect();
    let listed: Vec<&str> = inventory
        .iter()
        .map(|file| file.relative_path.as_str())
        .collect();
    let paths: BTreeSet<String> = adapter.folder_index_paths(&listed).into_iter().collect();
    let mut listed_total = 0u64;
    for path in &paths {
        let Some(size) = sizes.get(path.as_str()) else {
            return Ok(None);
        };
        if *size > bounds.each {
            return Ok(None);
        }
        listed_total = listed_total.saturating_add(*size);
    }
    if listed_total > bounds.total {
        return Ok(None);
    }
    let mut index = FolderIndex::new();
    let mut read_total = 0u64;
    for path in paths {
        opts.check_cancelled()?;
        let Some(bytes) = instrument.time(Metric::SkimNanos, || {
            read_whole(&root.join(&path), bounds.each)
        }) else {
            return Ok(None);
        };
        instrument.add(Metric::BytesRead, bytes.len() as u64);
        read_total += bytes.len() as u64;
        if read_total > bounds.total {
            return Ok(None);
        }
        index.insert(path, bytes);
    }
    Ok(Some(index))
}

/// A regular file's whole content, or `None` when it is not one, cannot be
/// read, or holds more than `limit` bytes.
fn read_whole(path: &Path, limit: u64) -> Option<Vec<u8>> {
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, OnceLock};

    use rosetta_adapter_support::{
        FileStat, GroundTruthDoc, LineOutcome, NormalizeCtx, SkimResult, StreamDriver,
    };

    use super::*;

    impl PickNames {
        /// The folder index files that were read whole.
        fn index_paths(&self) -> BTreeSet<String> {
            self.folders
                .as_ref()
                .map(|folders| folders.index.keys().cloned().collect())
                .unwrap_or_default()
        }
    }

    /// `s/<dir>/<id>.jsonl` belongs to `<id>`; `s/<dir>/<parent>/<child>.jsonl`
    /// lies in `<parent>`'s tree and is `<child>`'s own. `<dir>` is a working
    /// folder with `/` written `+`, unless `folders.json` maps it.
    struct Named {
        folders: ProjectTakeIn,
    }

    impl AgentAdapter for Named {
        fn kind(&self) -> &'static str {
            "named"
        }

        fn layout(&self) -> &GroundTruthDoc {
            static LAYOUT: OnceLock<GroundTruthDoc> = OnceLock::new();
            LAYOUT.get_or_init(|| {
                GroundTruthDoc::parse(r#"{"agent":"named","data_root":"~/.named","streams":[]}"#)
                    .unwrap()
            })
        }

        fn stream_driver(&self, _stream_id: &str) -> Option<StreamDriver> {
            None
        }

        fn normalizer_version(&self) -> u32 {
            1
        }

        fn skim(&self, _: &str, _: &FileStat, _: &[u8], _: &[u8]) -> SkimResult {
            SkimResult::default()
        }

        fn ingest_line(&self, _: &mut NormalizeCtx, _: &str, _: &[u8]) -> LineOutcome {
            LineOutcome::parsed(Vec::new())
        }

        fn named_path(&self, relative_path: &str) -> Option<NamedPath> {
            let parts: Vec<&str> = relative_path.split('/').collect();
            match parts.as_slice() {
                ["s", _, file] => {
                    let id = file.strip_suffix(".jsonl")?;
                    Some(NamedPath {
                        owner: id.to_owned(),
                        session: Some(id.to_owned()),
                        confirm: false,
                    })
                }
                ["s", _, parent, file] => Some(NamedPath {
                    owner: (*parent).to_owned(),
                    session: Some(file.strip_suffix(".jsonl")?.to_owned()),
                    confirm: false,
                }),
                ["confirmed", file] => Some(NamedPath {
                    owner: file.strip_suffix(".jsonl")?.to_owned(),
                    session: None,
                    confirm: true,
                }),
                _ => None,
            }
        }

        fn project_take_in(&self) -> ProjectTakeIn {
            self.folders
        }

        /// `folders.json`, and any other `folders*.json` at the top.
        fn folder_index_paths(&self, names: &[&str]) -> Vec<String> {
            names
                .iter()
                .filter(|name| name.starts_with("folders") && name.ends_with(".json"))
                .map(|name| (*name).to_owned())
                .collect()
        }

        fn folder_of_path(&self, relative_path: &str, index: &FolderIndex) -> Option<String> {
            let dir = relative_path.strip_prefix("s/")?.split('/').next()?;
            if let Some(map) = index.get("folders.json") {
                let map: serde_json::Value = serde_json::from_slice(map).ok()?;
                if let Some(folder) = map[dir].as_str() {
                    return Some(folder.to_owned());
                }
            }
            Some(dir.replace('+', "/"))
        }
    }

    const BY_NAME: Named = Named {
        folders: ProjectTakeIn::Names,
    };

    fn runtime() -> RuntimeRow {
        RuntimeRow {
            id: ids::runtime_id("named", "~/.named"),
            kind: "named".into(),
            data_root: "~/.named".into(),
            enabled: false,
            account: None,
            config: None,
            skills: None,
            versions_seen: None,
            discovered_at: 0,
            label: None,
            provenance: Default::default(),
        }
    }

    fn listed(paths: &[&str]) -> Vec<ScannedFile> {
        paths
            .iter()
            .map(|path| ScannedFile {
                relative_path: (*path).to_owned(),
                size: 1,
                modified_ms: 0,
                class: None,
            })
            .collect()
    }

    fn take_in(sessions: &[&str], projects: &[&str], left_out: &[&str]) -> TakeIn {
        let folders = |paths: &[&str]| {
            CwdExclusions::new(paths.iter().map(|path| (*path).to_owned())).unwrap()
        };
        TakeIn {
            sessions: sessions.iter().map(|id| (*id).to_owned()).collect(),
            projects: folders(projects),
            excluded_projects: folders(left_out),
        }
    }

    /// The pick of `take_in` over `paths` in an empty root: nothing on disk is
    /// needed unless an index file is listed.
    fn picked(adapter: &Named, root: &Path, paths: &[&str], take_in: &TakeIn) -> Pick {
        pick(
            adapter,
            &runtime(),
            root,
            &listed(paths),
            false,
            take_in,
            &IngestOptions::default(),
            &Instrument::new(),
        )
        .unwrap()
    }

    fn paths(pick: &Pick) -> Vec<&str> {
        pick.files
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect()
    }

    fn strings(values: &[&str]) -> BTreeSet<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn a_named_session_picks_its_own_paths_and_nothing_else() {
        let root = tempfile::tempdir().unwrap();
        let all = [
            "s/+w+a/a.jsonl",
            "s/+w+a/b.jsonl",
            "s/+w+b/c.jsonl",
            "notes.txt",
        ];
        let pick = picked(
            &BY_NAME,
            root.path(),
            &all,
            &take_in(&["a", "zz"], &[], &[]),
        );
        assert_eq!(paths(&pick), ["s/+w+a/a.jsonl"]);
        assert_eq!(pick.ids, strings(&["a", "zz"]));
        assert_eq!(pick.not_found, strings(&["zz"]));
        assert!(!pick.project_clause_skipped);
        assert!(pick.names.index_paths().is_empty());
        assert_eq!(pick.named["s/+w+a/a.jsonl"].owner, "a");
        // An empty take-in picks nothing.
        let nothing = picked(&BY_NAME, root.path(), &all, &take_in(&[], &[], &[]));
        assert!(nothing.files.is_empty() && nothing.ids.is_empty());
    }

    #[test]
    fn a_child_is_picked_through_the_root_its_name_gives() {
        let root = tempfile::tempdir().unwrap();
        let all = [
            "s/+w/root.jsonl",
            "s/+w/root/child.jsonl",
            "s/+w/child/grandchild.jsonl",
            "s/+w/other.jsonl",
            "s/+w/other/stray.jsonl",
        ];
        let pick = picked(&BY_NAME, root.path(), &all, &take_in(&["root"], &[], &[]));
        assert_eq!(
            paths(&pick),
            [
                "s/+w/root.jsonl",
                "s/+w/root/child.jsonl",
                "s/+w/child/grandchild.jsonl"
            ]
        );
        // Naming a child opens nothing: by the names its root is `root`, which
        // is not taken in, and a child goes where its root goes. Not even the
        // paths the names put in the child's own tree are opened.
        let child = picked(&BY_NAME, root.path(), &all, &take_in(&["child"], &[], &[]));
        assert!(paths(&child).is_empty());
        assert_eq!(child.not_found, strings(&["child"]));
        // A named child whose own transcript was picked, under its root, was
        // found: it is not reported missing.
        let both = picked(
            &BY_NAME,
            root.path(),
            &all,
            &take_in(&["root", "child", "grandchild"], &[], &[]),
        );
        assert_eq!(paths(&both), paths(&pick));
        assert!(both.not_found.is_empty(), "{:?}", both.not_found);
    }

    #[test]
    fn a_learned_root_is_followed_sixteen_links_and_a_cycle_ends() {
        let mut names = PickNames {
            ids: strings(&["n0"]),
            ..PickNames::default()
        };
        for link in 0..40 {
            names.learn_root(&format!("n{}", link + 1), &format!("n{link}"));
        }
        assert!(names.root_is_picked("n0"));
        assert!(names.root_is_picked("n16"), "sixteen links are followed");
        assert!(!names.root_is_picked("n17"), "the seventeenth is not");
        assert!(!names.root_is_picked("n40"));

        names.learn_root("x", "y");
        names.learn_root("y", "x");
        assert!(!names.root_is_picked("x"), "a cycle ends");
        assert!(!names.root_is_picked("y"));
        assert!(!names.root_is_picked("nobody"));

        // Two names that disagree about a session's root lead nowhere.
        names.learn_root("twice", "n0");
        assert!(names.root_is_picked("twice"));
        names.learn_root("twice", "n0");
        assert!(names.root_is_picked("twice"));
        names.learn_root("twice", "elsewhere");
        assert!(!names.root_is_picked("twice"));
        names.learn_root("twice", "n0");
        assert!(!names.root_is_picked("twice"), "and stay so");
    }

    #[test]
    fn a_project_picks_by_folder_name_on_component_boundaries() {
        let root = tempfile::tempdir().unwrap();
        let all = [
            "s/+w+a/a.jsonl",
            "s/+w+a+sub/b.jsonl",
            "s/+w+a-b/c.jsonl",
            "s/relative/d.jsonl",
        ];
        let pick = picked(&BY_NAME, root.path(), &all, &take_in(&[], &["/w/a"], &[]));
        assert_eq!(paths(&pick), ["s/+w+a/a.jsonl", "s/+w+a+sub/b.jsonl"]);
        assert_eq!(pick.ids, strings(&["a", "b"]));
        assert!(pick.names.by_project_alone("a"));
        assert!(!pick.project_clause_skipped);
        // Named as well as found by project: not by project alone.
        let both = picked(
            &BY_NAME,
            root.path(),
            &all,
            &take_in(&["a"], &["/w/a"], &[]),
        );
        assert!(!both.names.by_project_alone("a"));
        assert!(both.names.by_project_alone("b"));
    }

    #[test]
    fn a_left_out_folder_inside_a_taken_in_one_is_never_picked() {
        let root = tempfile::tempdir().unwrap();
        let all = [
            "s/+w+open/kept.jsonl",
            "s/+w+secret/hidden.jsonl",
            "s/+w+secret/hidden/child.jsonl",
            "s/+w+secret/named.jsonl",
        ];
        let pick = picked(
            &BY_NAME,
            root.path(),
            &all,
            &take_in(&["named"], &["/w"], &["/w/secret"]),
        );
        assert_eq!(paths(&pick), ["s/+w+open/kept.jsonl"]);
        assert_eq!(pick.ids, strings(&["kept"]));
        let runtime = runtime();
        let left_out: BTreeSet<String> = ["hidden", "named"]
            .iter()
            .map(|native| ids::session_id(&runtime.id, native))
            .collect();
        assert_eq!(pick.left_out, left_out);
        // Found, and left out: not "not found".
        assert!(pick.not_found.is_empty());
        for path in &all[1..] {
            assert!(!pick.names.admits(&BY_NAME, path), "{path}");
        }
    }

    #[test]
    fn a_project_clause_that_names_cannot_apply_is_skipped_never_widened() {
        let root = tempfile::tempdir().unwrap();
        let all = ["s/+w+a/a.jsonl", "s/+w+a/b.jsonl"];
        let take = take_in(&["a"], &["/w/a"], &[]);
        for folders in [ProjectTakeIn::None, ProjectTakeIn::Columns] {
            let pick = picked(&Named { folders }, root.path(), &all, &take);
            assert_eq!(paths(&pick), ["s/+w+a/a.jsonl"], "{folders:?}");
            // A column reader with no database to ask has not applied the
            // clause either, and says so (`bound_db::expand`).
            assert!(pick.project_clause_skipped, "{folders:?}");
        }
        // A truncated walk may have lost an index file.
        let truncated = pick(
            &BY_NAME,
            &runtime(),
            root.path(),
            &listed(&all),
            true,
            &take,
            &IngestOptions::default(),
            &Instrument::new(),
        )
        .unwrap();
        assert_eq!(paths(&truncated), ["s/+w+a/a.jsonl"]);
        assert!(truncated.project_clause_skipped);
        // No project taken in: nothing to skip.
        let sessions_only = picked(&BY_NAME, root.path(), &all, &take_in(&["a"], &[], &[]));
        assert!(!sessions_only.project_clause_skipped);
    }

    #[test]
    fn a_folder_index_is_read_whole_within_its_bound() {
        let root = tempfile::tempdir().unwrap();
        let index = root.path().join("folders.json");
        std::fs::write(&index, br#"{"x1":"/w/a","x2":"/w/b"}"#).unwrap();
        let mut inventory = listed(&["folders.json", "s/x1/a.jsonl", "s/x2/b.jsonl"]);
        inventory[0].size = std::fs::metadata(&index).unwrap().len();
        let take = take_in(&[], &["/w/a"], &[]);
        let run = |inventory: &[ScannedFile]| {
            pick(
                &BY_NAME,
                &runtime(),
                root.path(),
                inventory,
                false,
                &take,
                &IngestOptions::default(),
                &Instrument::new(),
            )
            .unwrap()
        };
        let pick = run(&inventory);
        assert_eq!(paths(&pick), ["s/x1/a.jsonl"]);
        assert_eq!(pick.names.index_paths(), strings(&["folders.json"]));
        assert!(pick.names.admits(&BY_NAME, "folders.json"));
        assert!(!pick.project_clause_skipped);

        // Over the bound by its listed size: not opened.
        let mut large = inventory.clone();
        large[0].size = FOLDER_INDEX_MAX_BYTES + 1;
        let skipped = run(&large);
        assert!(skipped.files.is_empty() && skipped.project_clause_skipped);
        assert!(skipped.names.index_paths().is_empty());

        // Grown past the bound since the walk: read no further than the bound.
        std::fs::write(&index, vec![b' '; FOLDER_INDEX_MAX_BYTES as usize + 1]).unwrap();
        assert!(run(&inventory).project_clause_skipped);

        // Gone since the walk.
        std::fs::remove_file(&index).unwrap();
        let gone = run(&inventory);
        assert!(gone.files.is_empty() && gone.project_clause_skipped);
    }

    #[test]
    fn folder_index_files_are_read_within_a_bound_in_all() {
        let root = tempfile::tempdir().unwrap();
        let names: Vec<String> = (0..9).map(|n| format!("folders-{n}.json")).collect();
        for name in &names {
            std::fs::write(root.path().join(name), b"{}").unwrap();
        }
        let take = take_in(&[], &["/w/a"], &[]);
        // The walk lists `count` index files, each at the bound of one file.
        let run = |count: usize| {
            let mut inventory = listed(&["s/+w+a/a.jsonl"]);
            inventory.extend(names[..count].iter().map(|name| ScannedFile {
                relative_path: name.clone(),
                size: FOLDER_INDEX_MAX_BYTES,
                modified_ms: 0,
                class: None,
            }));
            let instrument = Instrument::new();
            let pick = pick(
                &BY_NAME,
                &runtime(),
                root.path(),
                &inventory,
                false,
                &take,
                &IngestOptions::default(),
                &instrument,
            )
            .unwrap();
            (pick, instrument.snapshot().get(Metric::BytesRead))
        };

        // Eight of them are 32 MiB in all, the bound in all: each is read.
        let (within, read) = run(8);
        assert!(!within.project_clause_skipped);
        assert_eq!(paths(&within), ["s/+w+a/a.jsonl"]);
        assert_eq!(within.names.index_paths().len(), 8);
        assert_eq!(read, 16);

        // A ninth passes it: no index file is read, and nothing is picked by
        // project, as for one file over its own bound.
        let (over, read) = run(9);
        assert!(over.project_clause_skipped);
        assert!(over.files.is_empty());
        assert!(over.names.index_paths().is_empty());
        assert_eq!(read, 0);

        // The bytes read are held to the bound in all as well, so files that
        // grew after the walk change nothing. Under bounds of 8 bytes a file
        // and 12 in all, three files the walk listed at 4 bytes each are read
        // whole; grown to 8 bytes each, every one still within its own bound,
        // they pass the bound in all at the second, and nothing is kept.
        let small = IndexBounds { each: 8, total: 12 };
        let listed: Vec<ScannedFile> = names[..3]
            .iter()
            .map(|name| ScannedFile {
                relative_path: name.clone(),
                size: 4,
                modified_ms: 0,
                class: None,
            })
            .collect();
        let read = |content: &[u8]| {
            for name in &names[..3] {
                std::fs::write(root.path().join(name), content).unwrap();
            }
            read_folder_index(
                &BY_NAME,
                root.path(),
                &listed,
                false,
                &IngestOptions::default(),
                &Instrument::new(),
                small,
            )
            .unwrap()
        };
        assert_eq!(read(b"{}  ").map(|index| index.len()), Some(3));
        assert!(read(b"{}      ").is_none());
    }

    /// [`Named`] by folder name, which raises a stop while the pick asks it
    /// which index files to read: after the pick's own first check, before
    /// its first read.
    struct StopsAtIndex {
        stop: Arc<AtomicBool>,
    }

    impl AgentAdapter for StopsAtIndex {
        fn kind(&self) -> &'static str {
            BY_NAME.kind()
        }

        fn layout(&self) -> &GroundTruthDoc {
            BY_NAME.layout()
        }

        fn stream_driver(&self, stream_id: &str) -> Option<StreamDriver> {
            BY_NAME.stream_driver(stream_id)
        }

        fn normalizer_version(&self) -> u32 {
            BY_NAME.normalizer_version()
        }

        fn skim(&self, stream_id: &str, stat: &FileStat, head: &[u8], tail: &[u8]) -> SkimResult {
            BY_NAME.skim(stream_id, stat, head, tail)
        }

        fn ingest_line(&self, ctx: &mut NormalizeCtx, stream_id: &str, line: &[u8]) -> LineOutcome {
            BY_NAME.ingest_line(ctx, stream_id, line)
        }

        fn named_path(&self, relative_path: &str) -> Option<NamedPath> {
            BY_NAME.named_path(relative_path)
        }

        fn project_take_in(&self) -> ProjectTakeIn {
            ProjectTakeIn::Names
        }

        fn folder_index_paths(&self, names: &[&str]) -> Vec<String> {
            self.stop.store(true, Ordering::Relaxed);
            BY_NAME.folder_index_paths(names)
        }

        fn folder_of_path(&self, relative_path: &str, index: &FolderIndex) -> Option<String> {
            BY_NAME.folder_of_path(relative_path, index)
        }
    }

    #[test]
    fn a_stop_is_honoured_before_the_pick_reads_and_before_each_read() {
        let root = tempfile::tempdir().unwrap();
        let index = root.path().join("folders.json");
        std::fs::write(&index, br#"{"x1":"/w/a"}"#).unwrap();
        let mut inventory = listed(&["folders.json", "s/x1/a.jsonl"]);
        inventory[0].size = std::fs::metadata(&index).unwrap().len();
        let take = take_in(&[], &["/w/a"], &[]);
        let run = |adapter: &dyn AgentAdapter, stop: &Arc<AtomicBool>| {
            let instrument = Instrument::new();
            let opts = IngestOptions {
                cancel: Some(Arc::clone(stop)),
                ..IngestOptions::default()
            };
            let picked = pick(
                adapter,
                &runtime(),
                root.path(),
                &inventory,
                false,
                &take,
                &opts,
                &instrument,
            );
            (picked, instrument.snapshot().get(Metric::BytesRead))
        };

        // Raised before the pick: nothing is asked or read.
        let stop = Arc::new(AtomicBool::new(true));
        let (picked, read) = run(&BY_NAME, &stop);
        assert!(matches!(picked, Err(PipelineError::Cancelled)));
        assert_eq!(read, 0);

        // Raised once the pick is under way: the read it would make next is
        // not made.
        let adapter = StopsAtIndex {
            stop: Arc::new(AtomicBool::new(false)),
        };
        let (picked, read) = run(&adapter, &adapter.stop);
        assert!(matches!(picked, Err(PipelineError::Cancelled)));
        assert_eq!(read, 0);

        // Never raised: the index is read, and the project picks.
        let (picked, read) = run(&BY_NAME, &Arc::new(AtomicBool::new(false)));
        assert_eq!(paths(&picked.unwrap()), ["s/x1/a.jsonl"]);
        assert_eq!(read, std::fs::metadata(&index).unwrap().len());
    }

    #[test]
    fn a_path_that_needs_a_database_is_not_picked_without_one() {
        let root = tempfile::tempdir().unwrap();
        let pick = picked(
            &BY_NAME,
            root.path(),
            &["confirmed/a.jsonl", "agent.db"],
            &take_in(&["a"], &[], &[]),
        );
        assert!(pick.files.is_empty());
        assert_eq!(pick.not_found, strings(&["a"]));
        assert!(!pick.names.admits(&BY_NAME, "confirmed/a.jsonl"));
        assert!(!pick.names.admits(&BY_NAME, "agent.db"));
    }

    #[test]
    fn names_admit_what_the_pick_would_pick() {
        let root = tempfile::tempdir().unwrap();
        let all = ["s/+w+a/a.jsonl", "s/+w+a/a/child.jsonl", "s/+w+b/b.jsonl"];
        let by_session = picked(&BY_NAME, root.path(), &all, &take_in(&["a"], &[], &[]));
        let names = &by_session.names;
        assert_eq!(names.ids(), &strings(&["a"]));
        // The picked session's paths, the ones listed and one that is new.
        assert!(names.admits(&BY_NAME, "s/+w+a/a.jsonl"));
        assert!(names.admits(&BY_NAME, "s/+w+moved/a.jsonl"));
        assert!(names.admits(&BY_NAME, "s/+w+a/a/later.jsonl"));
        // A learned child's own paths.
        assert!(names.admits(&BY_NAME, "s/+w+a/child/grandchild.jsonl"));
        // Another session, a path with no name, an index file nobody read.
        assert!(!names.admits(&BY_NAME, "s/+w+b/b.jsonl"));
        assert!(!names.admits(&BY_NAME, "s/+w+a/new.jsonl"));
        assert!(!names.admits(&BY_NAME, "notes.txt"));
        assert!(!names.admits(&BY_NAME, "folders.json"));

        // By project, a session that appears later under the folder is admitted,
        // and so is the index file.
        let by_project = picked(&BY_NAME, root.path(), &all, &take_in(&[], &["/w/a"], &[]));
        let names = &by_project.names;
        assert!(names.admits(&BY_NAME, "s/+w+a/new.jsonl"));
        assert!(names.admits(&BY_NAME, "folders.json"));
        assert!(!names.admits(&BY_NAME, "s/+w+b/new.jsonl"));
        // Nothing picked admits nothing.
        assert!(!PickNames::default().admits(&BY_NAME, "s/+w+a/a.jsonl"));
    }

    #[test]
    fn a_source_is_rostered_under_its_logical_path() {
        assert_eq!(name_key(&BY_NAME, "s/+w/a.jsonl"), "s/+w/a.jsonl");
        let names = names_of(&BY_NAME, &listed(&["s/+w/a.jsonl", "notes.txt"]));
        assert_eq!(names.len(), 1);
        assert_eq!(names["s/+w/a.jsonl"].session.as_deref(), Some("a"));
    }
}
