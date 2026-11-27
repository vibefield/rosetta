//! What a picked file must hold, and which sessions a pass keeps.
//!
//! Two checks stand between what a pass under a selection read and what it
//! journals:
//!
//! - **Verify**, in a pass that opens only chosen sessions. Every source was
//!   picked by its name, so its content is held to that name: the session it
//!   reports must be the one the name gives, or lie in the tree of the
//!   session the name gives; and a source picked only because its folder's
//!   name is under a taken-in project must report a working folder under one.
//!   A transcript whose name gives a session and whose content names
//!   another is refused alone, before anything of it is merged (a copy of a
//!   chosen session's transcript must not take that session down with it):
//!   it leaves no row and no source, no store cursor takes it up again, no
//!   other source takes its location, and it is no base of another
//!   transcript. The session its content named is judged by its own
//!   sources, and is withheld only when the pass verified none. Any other
//!   source that fails is refused with its session: the session its
//!   content named is withheld with every other source of it. That is a
//!   source whose name gives only its tree (a member of a document among
//!   them) and whose content is of another tree, and a source picked by its
//!   folder alone whose content reports a working folder outside the
//!   taken-in projects.
//! - **Select**, in every pass under a selection. Each session is judged on
//!   its ROOT session (a child goes where its root goes) by
//!   [`EffectiveSelection::selects`]: the root's native id, and the working
//!   folder recorded for the root. What is not selected is withheld.
//!
//! Both withhold through [`exclusions::withhold`], before anything is
//! journaled or applied, so nothing of a withheld session reaches the ledger
//! or the projection in that pass: not a row, not a row standing in for its
//! ancestor, not a source to capture. What the store already holds of a
//! withheld session stays as it is: the session is reported, an interrupted
//! capture of it is retired, and it comes back at the first pass that keeps
//! it again.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rosetta_adapter_support::{NamedPath, StreamDriver};
use rosetta_core::ids;
use rosetta_core::rows::{RuntimeRow, SessionRow};
use rosetta_store::{Store, queries};

use super::exclusions::{self, CwdAdmission};
use super::pick::PickNames;
use super::{MetaOutput, SessionFile};
use crate::{EffectiveSelection, PipelineError, TakeIn};

/// A native id no enrollment record can list: an id holds no NUL. A source
/// that names no session is judged with it, so only a project clause, or a
/// source that takes in everything, can show that the selection selects it.
pub(super) const NO_SESSION: &str = "\0";

/// One identified source as its own content named it, noted while a
/// selection applies.
#[derive(Debug)]
pub(super) struct SkimNote {
    /// The source's path as it is rostered: a transcript's logical path, or
    /// `<path>#<native id>` for a member of a document or of a database.
    pub relative_path: String,
    pub driver: StreamDriver,
    pub session_id: String,
    pub native_session_id: String,
    /// The working folder this source's own content reported.
    pub cwd: Option<String>,
}

/// What a pass that opens only chosen sessions picked by.
pub(super) struct Picked<'a> {
    pub names: &'a PickNames,
    /// The picked files' names, keyed as their sources are rostered.
    pub named: &'a BTreeMap<String, NamedPath>,
    pub take_in: &'a TakeIn,
}

/// What the two checks decided.
#[derive(Debug, Default)]
pub(super) struct Settled {
    /// Every session withheld from the pass, by session id: refused by
    /// verify, or not selected, with everything below them.
    pub withheld: BTreeSet<String>,
    /// Sources whose content did not match the name they were picked by.
    pub mismatched: usize,
    /// The transcripts refused, alone or with their session, by the path
    /// each is rostered by. A document or a database is never among them for
    /// a member it refused: the pass read its other members.
    pub refused: BTreeSet<String>,
    /// The root session of every session the pass keeps: native id, then
    /// session id.
    pub selected: BTreeMap<String, String>,
}

/// A root session, as far as this pass and the store know it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Root {
    id: String,
    native: String,
    cwd: Option<String>,
}

/// What a retained row says of a session.
#[derive(Debug, Clone)]
struct Retained {
    native: String,
    cwd: Option<String>,
    parent: Option<String>,
    root: String,
}

/// The sessions a selection judges: this pass's rows first and, where the
/// pass has none, the store's retained rows.
struct Family<'a> {
    store: &'a Store,
    rows: HashMap<&'a str, &'a SessionRow>,
    /// Sessions a source of this pass identified itself as. Every other row
    /// of the pass only stands in for an ancestor another source named.
    sourced: HashSet<&'a str>,
    /// The pass read every source under the root, so a row a source of its
    /// own identified is whole evidence of that session's links.
    whole: bool,
    retained: HashMap<String, Option<Retained>>,
    roots: HashMap<String, Option<Root>>,
    /// Parent and root links read from retained rows.
    links: BTreeMap<String, BTreeSet<String>>,
}

enum Above {
    Session(String),
    Top,
    /// Every link leads back into the walk.
    Cycle,
}

impl<'a> Family<'a> {
    fn new(store: &'a Store, rows: &'a [SessionRow], skims: &'a [SkimNote], whole: bool) -> Self {
        Self {
            store,
            rows: rows.iter().map(|row| (row.id.as_str(), row)).collect(),
            sourced: skims.iter().map(|note| note.session_id.as_str()).collect(),
            whole,
            retained: HashMap::new(),
            roots: HashMap::new(),
            links: BTreeMap::new(),
        }
    }

    fn retained(&mut self, id: &str) -> Result<Option<Retained>, PipelineError> {
        if let Some(known) = self.retained.get(id) {
            return Ok(known.clone());
        }
        let known = queries::session(self.store.conn(), id)?.map(|row| Retained {
            native: row.native_session_id,
            cwd: row.cwd,
            parent: row.parent_session_id,
            root: row.root_session_id,
        });
        if let Some(known) = &known {
            self.links.entry(id.to_owned()).or_default().extend(
                [known.parent.as_ref(), Some(&known.root)]
                    .into_iter()
                    .flatten()
                    .filter(|above| above.as_str() != id)
                    .cloned(),
            );
        }
        self.retained.insert(id.to_owned(), known.clone());
        Ok(known)
    }

    /// The session one link above `id`: the pass's own root and parent links
    /// first, then the retained row's.
    ///
    /// The retained row is asked wherever this pass's evidence of the session
    /// is not whole: the pass holds no row of it, its row only stands in for
    /// an ancestor, or the pass did not read every source under the root.
    fn above(&mut self, id: &str, visited: &BTreeSet<String>) -> Result<Above, PipelineError> {
        let row = self.rows.get(id).copied();
        let mut linked = false;
        for above in row
            .into_iter()
            .flat_map(|row| [Some(&row.root_session_id), row.parent_session_id.as_ref()])
            .flatten()
            .filter(|above| above.as_str() != id)
        {
            linked = true;
            if !visited.contains(above) {
                return Ok(Above::Session(above.clone()));
            }
        }
        if row.is_none() || !self.sourced.contains(id) || !self.whole {
            let retained = self.retained(id)?;
            for above in retained
                .iter()
                .flat_map(|known| [Some(&known.root), known.parent.as_ref()])
                .flatten()
                .filter(|above| above.as_str() != id)
            {
                linked = true;
                if !visited.contains(above) {
                    return Ok(Above::Session(above.clone()));
                }
            }
        }
        Ok(if linked { Above::Cycle } else { Above::Top })
    }

    /// The root session `id` belongs to, with its native id and the working
    /// folder recorded for it: this pass's, else the store's. `None`: the
    /// links lead in a circle, or nothing knows the root's native id.
    fn root_of(&mut self, id: &str) -> Result<Option<Root>, PipelineError> {
        if let Some(root) = self.roots.get(id) {
            return Ok(root.clone());
        }
        let mut visited = BTreeSet::from([id.to_owned()]);
        let mut current = id.to_owned();
        let root = loop {
            match self.above(&current, &visited)? {
                Above::Session(above) => {
                    if let Some(root) = self.roots.get(&above) {
                        break root.clone();
                    }
                    visited.insert(above.clone());
                    current = above;
                }
                Above::Top => break self.known(&current)?,
                Above::Cycle => break None,
            }
        };
        for id in visited {
            self.roots.insert(id, root.clone());
        }
        Ok(root)
    }

    fn known(&mut self, id: &str) -> Result<Option<Root>, PipelineError> {
        let row = self.rows.get(id).copied();
        if let Some(row) = row
            && row.cwd.is_some()
        {
            return Ok(Some(Root {
                id: id.to_owned(),
                native: row.native_session_id.clone(),
                cwd: row.cwd.clone(),
            }));
        }
        let retained = self.retained(id)?;
        let Some(native) = row
            .map(|row| row.native_session_id.clone())
            .or_else(|| retained.as_ref().map(|known| known.native.clone()))
        else {
            return Ok(None);
        };
        Ok(Some(Root {
            id: id.to_owned(),
            native,
            cwd: retained.and_then(|known| known.cwd),
        }))
    }
}

/// The parent and root links this pass's own sources reported.
struct Chain<'a> {
    skims: &'a BTreeMap<String, BTreeSet<String>>,
    rows: HashMap<&'a str, &'a SessionRow>,
}

impl Chain<'_> {
    /// Every session above `id`, by this pass's links.
    fn above(&self, id: &str) -> BTreeSet<String> {
        let mut above = BTreeSet::new();
        let mut pending = vec![id.to_owned()];
        while let Some(current) = pending.pop() {
            let row = self.rows.get(current.as_str()).copied();
            for link in self
                .skims
                .get(&current)
                .into_iter()
                .flatten()
                .chain(row.map(|row| &row.root_session_id))
                .chain(row.and_then(|row| row.parent_session_id.as_ref()))
            {
                if link != id && above.insert(link.clone()) {
                    pending.push(link.clone());
                }
            }
        }
        above
    }
}

/// The name a source was picked by. A member of a document is named by its
/// document; a member of a database has no name.
fn name_of<'a>(named: &'a BTreeMap<String, NamedPath>, note: &SkimNote) -> Option<&'a NamedPath> {
    match note.driver {
        StreamDriver::JsonLines => named.get(&note.relative_path),
        StreamDriver::DocumentSnapshot => named.get(
            crate::document::virtual_document_path(&note.relative_path)
                .unwrap_or(&note.relative_path),
        ),
        StreamDriver::SqliteSnapshot => None,
    }
}

/// The session each picked path's name gives, keyed as `named` is: what a
/// transcript read from that path must hold before anything of it is merged
/// (`admit_identified`). A name that gives only the tree is checked here, in
/// [`settle`], once every source of the pass has told its links.
pub(super) fn named_sessions(named: &BTreeMap<String, NamedPath>) -> BTreeMap<String, String> {
    named
        .iter()
        .filter_map(|(path, name)| Some((path.clone(), name.session.clone()?)))
        .collect()
}

/// The file a source was read from: a document's members share theirs.
fn file_of(note: &SkimNote) -> &str {
    match note.driver {
        StreamDriver::DocumentSnapshot => {
            crate::document::virtual_document_path(&note.relative_path)
                .unwrap_or(&note.relative_path)
        }
        StreamDriver::SqliteSnapshot => {
            crate::snapshot::virtual_db_path(&note.relative_path).unwrap_or(&note.relative_path)
        }
        StreamDriver::JsonLines => &note.relative_path,
    }
}

/// Whether what a source's content says matches the name it was picked by.
fn verified(
    picked: &Picked<'_>,
    picked_ids: Option<&BTreeSet<String>>,
    runtime: &RuntimeRow,
    chain: &Chain<'_>,
    note: &SkimNote,
) -> bool {
    let name = name_of(picked.named, note);
    let in_tree_of = |native: &str| {
        note.native_session_id == native
            || chain
                .above(&note.session_id)
                .contains(&ids::session_id(&runtime.id, native))
    };
    let named_so = match name {
        // The name says whose content this is.
        Some(NamedPath {
            session: Some(session),
            ..
        }) if note.driver == StreamDriver::JsonLines => *session == note.native_session_id,
        // The name says only whose tree holds the path, and a document may
        // describe several sessions of it.
        Some(name) => in_tree_of(&name.owner),
        // No name: a session read for the picked ids alone.
        None => picked_ids.is_some_and(|picked_ids| {
            picked_ids.contains(&note.native_session_id) || {
                let above = chain.above(&note.session_id);
                picked_ids
                    .iter()
                    .any(|native| above.contains(&ids::session_id(&runtime.id, native)))
            }
        }),
    };
    if !named_so {
        return false;
    }
    // A session opened only because its folder's name is under a taken-in
    // project must say so itself. One that reports no folder says nothing
    // against its name.
    if let Some(name) = name
        && name.owner == note.native_session_id
        && picked.names.by_project_alone(&name.owner)
        && let Some(cwd) = &note.cwd
        && !picked.take_in.projects.excludes(cwd)
    {
        return false;
    }
    true
}

/// Verify what was picked by name, then keep what `selection` selects.
///
/// `whole` says the pass read every source under the root, as an inventory
/// of a whole root does; a pass that read only picked or re-read sources
/// says `false`, and the store's retained rows then stand for what it did
/// not read.
///
/// Every session of the pass is judged: each row, and each source whose
/// session has no row. A source captured without a session of its own is
/// judged by the root of the session it hangs under; with no such link, by
/// its own native id and no folder, and it is left out as well when the
/// folder its own content reports is one the selection does not select. A
/// session whose root cannot be told is withheld.
pub(super) fn settle(
    selection: &EffectiveSelection,
    picked: Option<Picked<'_>>,
    whole: bool,
    runtime: &RuntimeRow,
    output: &mut MetaOutput,
    admission: &mut CwdAdmission,
    store: &Store,
) -> Result<Settled, PipelineError> {
    let mut settled = Settled::default();

    // A document's members are one file: it is counted once, however many
    // of its members it refused.
    let mut refused = BTreeSet::new();
    // Sessions a source of this pass was verified to hold.
    let mut held = BTreeSet::new();
    if let Some(picked) = &picked {
        let chain = Chain {
            skims: &admission.parents,
            rows: output
                .sessions
                .iter()
                .map(|row| (row.id.as_str(), row))
                .collect(),
        };
        for note in &output.skims {
            if verified(picked, output.take_in.as_ref(), runtime, &chain, note) {
                held.insert(note.session_id.as_str());
            } else {
                settled.withheld.insert(note.session_id.clone());
                refused.insert(file_of(note));
                if note.driver == StreamDriver::JsonLines {
                    settled.refused.insert(note.relative_path.clone());
                }
            }
        }
    } else {
        held.extend(output.skims.iter().map(|note| note.session_id.as_str()));
    }
    // A transcript refused before it was merged left nothing in the pass.
    // The session its content named stays when a source of its own was
    // verified; with none, it is withheld, as a refusal withholds it.
    for (file, session) in &output.refused {
        refused.insert(file.as_str());
        settled.refused.insert(file.clone());
        if !held.contains(session.as_str()) {
            settled.withheld.insert(session.clone());
        }
    }
    settled.mismatched = refused.len();

    let mut family = Family::new(store, &output.sessions, &output.skims, whole);
    // Each session of the pass: whether the selection keeps it and, for a
    // session with a row here or in the store, its root.
    let mut judged: BTreeMap<&str, (bool, Option<Root>)> = BTreeMap::new();
    for row in &output.sessions {
        let root = family.root_of(&row.id)?;
        judged.insert(&row.id, (keeps(selection, &root), root));
    }
    for file in &output.files {
        if family.rows.contains_key(file.session_id.as_str()) {
            continue;
        }
        let (kept, root) = if file.ledger_only {
            let kept = keeps_internal(selection, &mut family, file, &output.skims)?;
            (kept, None)
        } else {
            // A source the store already tracks: its retained row stands
            // for it.
            let root = family.root_of(&file.session_id)?;
            (keeps(selection, &root), root)
        };
        // Several such sources of one session must agree that it is kept.
        let verdict = judged.entry(&file.session_id).or_insert((true, None));
        verdict.0 &= kept;
        if root.is_some() {
            verdict.1 = root;
        }
    }
    for (id, (kept, _)) in &judged {
        if !kept {
            settled.withheld.insert((*id).to_owned());
        }
    }

    // Links this pass's rows carry, and the retained ones the walk read.
    for row in &output.sessions {
        admission.parents.entry(row.id.clone()).or_default().extend(
            [row.parent_session_id.as_ref(), Some(&row.root_session_id)]
                .into_iter()
                .flatten()
                .filter(|above| *above != &row.id)
                .cloned(),
        );
    }
    for (id, above) in std::mem::take(&mut family.links) {
        admission.parents.entry(id).or_default().extend(above);
    }

    // Whatever hangs under a withheld session goes with it.
    let mut below: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (id, parents) in &admission.parents {
        for parent in parents {
            below.entry(parent).or_default().push(id);
        }
    }
    let mut pending: Vec<String> = settled.withheld.iter().cloned().collect();
    while let Some(id) = pending.pop() {
        for child in below.get(id.as_str()).into_iter().flatten() {
            if settled.withheld.insert((*child).to_owned()) {
                pending.push((*child).to_owned());
            }
        }
    }

    for (id, (_, root)) in &judged {
        if let Some(root) = root
            && !settled.withheld.contains(*id)
        {
            settled
                .selected
                .insert(root.native.clone(), root.id.clone());
        }
    }
    if !settled.withheld.is_empty() {
        exclusions::withhold(output, &settled.withheld, &admission.parents);
    }
    Ok(settled)
}

/// Whether a source captured without a session of its own is kept. It has
/// no row, so the session it hangs under answers for it. With no such link
/// it answers for itself: by its native id and no folder, and not at all
/// when a folder its own content reports is one the selection does not
/// select.
fn keeps_internal(
    selection: &EffectiveSelection,
    family: &mut Family<'_>,
    file: &SessionFile,
    skims: &[SkimNote],
) -> Result<bool, PipelineError> {
    if let Some(parent) = &file.tree_parent {
        return Ok(keeps(selection, &family.root_of(parent)?));
    }
    let native = &file.native_session_id;
    Ok(selection.selects(native, None)
        && skims
            .iter()
            .filter(|note| note.session_id == file.session_id)
            .filter_map(|note| note.cwd.as_deref())
            .all(|cwd| selection.selects(native, Some(cwd))))
}

fn keeps(selection: &EffectiveSelection, root: &Option<Root>) -> bool {
    root.as_ref()
        .is_some_and(|root| selection.selects(&root.native, root.cwd.as_deref()))
}

#[cfg(test)]
mod tests {
    use rosetta_core::rows::{SessionRole, StreamState};

    use super::*;
    use crate::{CwdExclusions, FilterSet, SourceFilters};

    const RUNTIME: &str = "runtime";

    fn id(native: &str) -> String {
        ids::session_id(RUNTIME, native)
    }

    fn runtime() -> RuntimeRow {
        RuntimeRow {
            id: RUNTIME.into(),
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

    fn row(
        native: &str,
        cwd: Option<&str>,
        parent: Option<&str>,
        root: Option<&str>,
    ) -> SessionRow {
        SessionRow {
            id: id(native),
            native_session_id: native.to_owned(),
            runtime_id: RUNTIME.into(),
            project_id: None,
            cwd: cwd.map(str::to_owned),
            parent_session_id: parent.map(id),
            delegation: None,
            root_session_id: id(root.unwrap_or(native)),
            role: SessionRole::Main,
            title: None,
            summary: None,
            started_at: 0,
            updated_at: 0,
            activity: None,
            stream_state: StreamState::Pending,
        }
    }

    fn note(path: &str, driver: StreamDriver, native: &str, cwd: Option<&str>) -> SkimNote {
        SkimNote {
            relative_path: path.to_owned(),
            driver,
            session_id: id(native),
            native_session_id: native.to_owned(),
            cwd: cwd.map(str::to_owned),
        }
    }

    fn name(owner: &str, session: Option<&str>) -> NamedPath {
        NamedPath {
            owner: owner.to_owned(),
            session: session.map(str::to_owned),
            confirm: false,
        }
    }

    fn folders(paths: &[&str]) -> CwdExclusions {
        CwdExclusions::new(paths.iter().map(|path| (*path).to_owned())).unwrap()
    }

    fn sessions(natives: &[&str]) -> BTreeSet<String> {
        natives.iter().map(|native| (*native).to_owned()).collect()
    }

    fn selecting(include: Option<FilterSet>, exclude: FilterSet) -> EffectiveSelection {
        EffectiveSelection {
            own: SourceFilters { include, exclude },
            shadowed_by: Vec::new(),
            root_read_whole: false,
        }
    }

    fn by_session(natives: &[&str]) -> EffectiveSelection {
        selecting(
            Some(FilterSet {
                projects: CwdExclusions::default(),
                sessions: sessions(natives),
            }),
            FilterSet::default(),
        )
    }

    #[test]
    fn a_source_finds_its_name_under_the_path_it_is_rostered_by() {
        let named = BTreeMap::from([
            ("logical/a.jsonl".to_owned(), name("a", Some("a"))),
            ("docs/index.json".to_owned(), name("b", None)),
            ("agent.db".to_owned(), name("c", None)),
        ]);
        let transcript = note("logical/a.jsonl", StreamDriver::JsonLines, "a", None);
        assert_eq!(name_of(&named, &transcript).unwrap().owner, "a");
        // A document's member is rostered as `<path>#<native id>`.
        let member = note(
            "docs/index.json#b-child",
            StreamDriver::DocumentSnapshot,
            "b-child",
            None,
        );
        assert_eq!(name_of(&named, &member).unwrap().owner, "b");
        // A database's member has no name, whatever its database is called.
        let row = note("agent.db#c", StreamDriver::SqliteSnapshot, "c", None);
        assert!(name_of(&named, &row).is_none());
        // A transcript is looked up by its whole path, `#` and all.
        let odd = note("logical/a.jsonl#x", StreamDriver::JsonLines, "a", None);
        assert!(name_of(&named, &odd).is_none());
    }

    #[test]
    fn content_is_held_to_the_name_it_was_picked_by() {
        let runtime = runtime();
        let rows = [
            row("root", Some("/w/a"), None, None),
            row("child", None, Some("root"), Some("root")),
            row("stray", None, None, None),
        ];
        let links = BTreeMap::new();
        let chain = Chain {
            skims: &links,
            rows: rows.iter().map(|row| (row.id.as_str(), row)).collect(),
        };
        let named = BTreeMap::from([
            ("t/root.jsonl".to_owned(), name("root", Some("root"))),
            ("t/child.jsonl".to_owned(), name("root", Some("child"))),
            ("t/loose.jsonl".to_owned(), name("root", None)),
            ("d/index.json".to_owned(), name("root", Some("root"))),
        ]);
        let names = PickNames::default();
        let take_in = TakeIn {
            sessions: sessions(&["root"]),
            projects: CwdExclusions::default(),
            excluded_projects: CwdExclusions::default(),
        };
        let picked = Picked {
            names: &names,
            named: &named,
            take_in: &take_in,
        };
        let ids = sessions(&["root"]);
        let check = |note: &SkimNote| verified(&picked, Some(&ids), &runtime, &chain, note);
        let jsonl = StreamDriver::JsonLines;
        // The name gives the session: the content must report exactly it.
        assert!(check(&note("t/root.jsonl", jsonl, "root", None)));
        assert!(!check(&note("t/root.jsonl", jsonl, "child", None)));
        assert!(check(&note("t/child.jsonl", jsonl, "child", None)));
        assert!(!check(&note("t/child.jsonl", jsonl, "root", None)));
        // The name gives only the tree: the owner, or a session under it.
        assert!(check(&note("t/loose.jsonl", jsonl, "root", None)));
        assert!(check(&note("t/loose.jsonl", jsonl, "child", None)));
        assert!(!check(&note("t/loose.jsonl", jsonl, "stray", None)));
        // A document's members are held to the tree, whatever the name says.
        let document = StreamDriver::DocumentSnapshot;
        assert!(check(&note("d/index.json#child", document, "child", None)));
        assert!(!check(&note("d/index.json#stray", document, "stray", None)));
        // No name: a picked id, or a session under one.
        let database = StreamDriver::SqliteSnapshot;
        assert!(check(&note("agent.db#root", database, "root", None)));
        assert!(check(&note("agent.db#child", database, "child", None)));
        assert!(!check(&note("agent.db#stray", database, "stray", None)));
        assert!(!verified(
            &picked,
            None,
            &runtime,
            &chain,
            &note("agent.db#root", database, "root", None)
        ));
    }

    #[test]
    fn a_root_is_found_through_this_pass_and_then_the_store() {
        let store = Store::open_in_memory().unwrap();
        let rows = [
            row("root", Some("/w/a"), None, None),
            row("child", None, Some("root"), Some("root")),
            row("grandchild", None, Some("child"), Some("child")),
            row("loop-a", None, Some("loop-b"), Some("loop-b")),
            row("loop-b", None, Some("loop-a"), Some("loop-a")),
        ];
        let skims = [
            note("root", StreamDriver::JsonLines, "root", Some("/w/a")),
            note("child", StreamDriver::JsonLines, "child", None),
            note("grandchild", StreamDriver::JsonLines, "grandchild", None),
        ];
        let mut family = Family::new(&store, &rows, &skims, true);
        let root = Root {
            id: id("root"),
            native: "root".into(),
            cwd: Some("/w/a".into()),
        };
        for native in ["root", "child", "grandchild"] {
            assert_eq!(family.root_of(&id(native)).unwrap(), Some(root.clone()));
        }
        // A circle of links has no root, and a session nothing knows has none.
        assert_eq!(family.root_of(&id("loop-a")).unwrap(), None);
        assert_eq!(family.root_of(&id("loop-b")).unwrap(), None);
        assert_eq!(family.root_of(&id("nobody")).unwrap(), None);

        let selection = by_session(&["root"]);
        assert!(keeps(&selection, &Some(root)));
        assert!(!keeps(&selection, &None));
        // A source that names no session is shown selected only by a folder.
        assert!(!by_session(&["root"]).selects(NO_SESSION, Some("/w/a")));
        let by_project = selecting(
            Some(FilterSet {
                projects: folders(&["/w/a"]),
                sessions: BTreeSet::new(),
            }),
            FilterSet::default(),
        );
        assert!(by_project.selects(NO_SESSION, Some("/w/a/sub")));
        assert!(!by_project.selects(NO_SESSION, None));
    }
}
