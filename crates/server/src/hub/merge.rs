//! The merged view over the hub's partitions: one metadata mirror per store,
//! read as one surface.
//!
//! - A session is its OWNER's row: the first partition in order that holds it
//!   listed and published (a stream state other than pending); failing that,
//!   the first that holds it at all, so it stays listed. Selection is never
//!   read here: a store that would select a session it does not hold yet
//!   never owns it.
//! - A project is the first holder's row, its `root_paths` unioned across
//!   every holder (the first's own list as it is, then each later holder's
//!   paths it does not have yet, in that holder's order).
//! - A runtime is the first holder's row, `enabled` when any holder's is.
//!
//! A partition's mirror still computes its own diffs. Each diff names a row;
//! the merged row is computed again and published only when it changed. A
//! row that leaves the merged view publishes nothing, as one mirror's drop
//! never did. With one partition the merged view is that mirror, and the
//! diffs are its own, in its order.
//!
//! The artifact library's revision: one partition's is read verbatim. Over
//! several it is the sum of (each partition's revision + 1), so removing a
//! store at revision 0 still moves it; a partition that has read none adds
//! nothing. A pass announces the sum once when it moved, or when the
//! partition announced its own (a lift of its barrier, at an unmoved
//! revision).

use std::collections::{BTreeSet, HashMap};

use rosetta_core::rows::{ProjectRow, RuntimeRow, SessionRow, StreamState};
use rosetta_store::hot::{MetaMirror, Mutation};

/// One store's share of the hub: its name and its own mirror, with its own
/// admission barrier and library revision.
pub(super) struct Partition {
    pub(super) name: String,
    pub(super) mirror: MetaMirror,
}

impl Partition {
    pub(super) fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            mirror: MetaMirror::default(),
        }
    }
}

/// A session row in the merged view, and the partition it was read from.
struct Owned {
    owner: String,
    row: SessionRow,
}

/// What folding a change into the merged view did.
#[derive(Default)]
pub(super) struct Fold {
    /// Merged diffs to publish on the meta topic, in order.
    pub(super) events: Vec<Mutation>,
    /// Sessions whose owner moved from one partition to another: their
    /// readers re-snapshot from the store that now has the rows.
    pub(super) moved: Vec<String>,
}

/// Rows a pass may have dropped from its partition without a diff: the
/// mirror has no removal event, so the caller names them.
#[derive(Default)]
pub(super) struct Dropped {
    pub(super) sessions: BTreeSet<String>,
    pub(super) projects: BTreeSet<String>,
    pub(super) runtimes: BTreeSet<String>,
}

/// What removing one partition took out of the merged view.
pub(super) struct Removal {
    pub(super) sessions: usize,
    pub(super) projects: usize,
    pub(super) runtimes: usize,
    /// The sessions the removed partition owned.
    pub(super) owned: Vec<String>,
}

#[derive(Default)]
pub(super) struct Merged {
    sessions: HashMap<String, Owned>,
    projects: HashMap<String, ProjectRow>,
    runtimes: HashMap<String, RuntimeRow>,
    /// The library revision as last computed, so a move is announced once.
    library: Option<u64>,
}

impl Merged {
    pub(super) fn session(&self, id: &str) -> Option<&SessionRow> {
        self.sessions.get(id).map(|owned| &owned.row)
    }

    pub(super) fn sessions(&self) -> impl Iterator<Item = &SessionRow> {
        self.sessions.values().map(|owned| &owned.row)
    }

    pub(super) fn sessions_with_owners(&self) -> impl Iterator<Item = (&str, &SessionRow)> {
        self.sessions
            .values()
            .map(|owned| (owned.owner.as_str(), &owned.row))
    }

    pub(super) fn projects(&self) -> impl Iterator<Item = &ProjectRow> {
        self.projects.values()
    }

    pub(super) fn runtimes(&self) -> impl Iterator<Item = &RuntimeRow> {
        self.runtimes.values()
    }

    pub(super) fn owner(&self, session_id: &str) -> Option<&str> {
        self.sessions
            .get(session_id)
            .map(|owned| owned.owner.as_str())
    }

    /// Whether `partition`'s session traffic for `session_id` is the one the
    /// hub delivers: it owns the session, or no partition holds its row (an
    /// unknown session has nobody else to speak for it, as with one store).
    pub(super) fn speaks_for(&self, partition: &str, session_id: &str) -> bool {
        self.owner(session_id)
            .is_none_or(|owner| owner == partition)
    }

    /// One event for each root whose usage `partition` saw move in one of
    /// `sessions`. A session another store owns is told of by that store.
    pub(super) fn usage_moved(
        &self,
        partition: &str,
        sessions: &BTreeSet<String>,
    ) -> impl Iterator<Item = Mutation> + use<> {
        let roots: BTreeSet<String> = sessions
            .iter()
            .filter(|id| self.speaks_for(partition, id))
            .map(|id| {
                self.session(id)
                    .map_or(id, |row| &row.root_session_id)
                    .clone()
            })
            .collect();
        roots.into_iter().map(usage_moved)
    }

    /// Top-level sessions (`id == root_session_id`) the partition owns.
    pub(super) fn owned_count(&self, partition: &str) -> usize {
        self.sessions
            .values()
            .filter(|owned| owned.owner == partition && owned.row.id == owned.row.root_session_id)
            .count()
    }

    /// Fold one partition's pass: its diffs in their order, then the rows it
    /// may have dropped, then the library. With one partition the result is
    /// exactly `events`.
    pub(super) fn fold(
        &mut self,
        partitions: &[Partition],
        events: Vec<Mutation>,
        dropped: &Dropped,
    ) -> Fold {
        let mut fold = Fold::default();
        let mut index = Index::default();
        let mut announced = None;
        for event in events {
            match event {
                Mutation::Session(row) => self.fold_session(partitions, &row.id, &mut fold),
                Mutation::Project(row) => {
                    self.fold_project(partitions, &mut index, &row.id, &mut fold)
                }
                Mutation::Runtime(row) => {
                    self.fold_runtime(partitions, &mut index, &row.id, &mut fold)
                }
                announcement @ Mutation::ArtifactsChanged { .. } => announced = Some(announcement),
                other => fold.events.push(other),
            }
        }
        for id in &dropped.runtimes {
            self.fold_runtime(partitions, &mut index, id, &mut fold);
        }
        for id in &dropped.projects {
            self.fold_project(partitions, &mut index, id, &mut fold);
        }
        for id in &dropped.sessions {
            self.fold_session(partitions, id, &mut fold);
        }
        self.fold_library(partitions, announced, &mut fold);
        fold
    }

    /// Compute every row again, after the order of the partitions changed:
    /// the diffs, then the owners that moved.
    pub(super) fn refold(&mut self, partitions: &[Partition]) -> Fold {
        let mut fold = Fold::default();
        let mut index = Index::default();
        let mut runtimes: BTreeSet<String> = self.runtimes.keys().cloned().collect();
        let mut projects: BTreeSet<String> = self.projects.keys().cloned().collect();
        let mut sessions: BTreeSet<String> = self.sessions.keys().cloned().collect();
        for partition in partitions {
            runtimes.extend(partition.mirror.runtimes().map(|row| row.id.clone()));
            projects.extend(partition.mirror.projects().map(|row| row.id.clone()));
            sessions.extend(partition.mirror.sessions().map(|row| row.id.clone()));
        }
        for id in &runtimes {
            self.fold_runtime(partitions, &mut index, id, &mut fold);
        }
        for id in &projects {
            self.fold_project(partitions, &mut index, id, &mut fold);
        }
        for id in &sessions {
            self.fold_session(partitions, id, &mut fold);
        }
        self.library = library_of(partitions);
        fold
    }

    /// Take `removed` (already out of `partitions`) out of the merged view:
    /// every row it held is computed again from the partitions that remain,
    /// with nothing published.
    pub(super) fn remove(&mut self, partitions: &[Partition], removed: &Partition) -> Removal {
        let owned: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, owned)| owned.owner == removed.name)
            .map(|(id, _)| id.clone())
            .collect();
        let mut silent = Fold::default();
        let mut index = Index::default();
        let (runtimes, projects, sessions) = (
            self.runtimes.len(),
            self.projects.len(),
            self.sessions.len(),
        );
        for row in removed.mirror.runtimes() {
            self.fold_runtime(partitions, &mut index, &row.id, &mut silent);
        }
        for row in removed.mirror.projects() {
            self.fold_project(partitions, &mut index, &row.id, &mut silent);
        }
        for row in removed.mirror.sessions() {
            self.fold_session(partitions, &row.id, &mut silent);
        }
        self.library = library_of(partitions);
        Removal {
            sessions: sessions.saturating_sub(self.sessions.len()),
            projects: projects.saturating_sub(self.projects.len()),
            runtimes: runtimes.saturating_sub(self.runtimes.len()),
            owned,
        }
    }

    fn fold_session(&mut self, partitions: &[Partition], id: &str, fold: &mut Fold) {
        let Some((owner, row)) = owner_of(partitions, id) else {
            // Gone from every partition: it leaves silently.
            self.sessions.remove(id);
            return;
        };
        let (moved, changed) = match self.sessions.get(id) {
            Some(held) => {
                // Its usage counts under another root now, or is read from
                // another store: no hour row says so.
                if held.row.root_session_id != row.root_session_id {
                    let old = held.row.root_session_id.clone();
                    fold.events.push(usage_moved(old));
                    fold.events.push(usage_moved(row.root_session_id.clone()));
                } else if held.owner != owner {
                    fold.events.push(usage_moved(row.root_session_id.clone()));
                }
                (held.owner != owner, held.row != *row)
            }
            None => (false, true),
        };
        if moved {
            fold.moved.push(id.to_owned());
        }
        if changed {
            fold.events.push(Mutation::Session(Box::new(row.clone())));
        }
        if moved || changed {
            self.sessions.insert(
                id.to_owned(),
                Owned {
                    owner: owner.to_owned(),
                    row: row.clone(),
                },
            );
        }
    }

    fn fold_project<'a>(
        &mut self,
        partitions: &'a [Partition],
        index: &mut Index<'a>,
        id: &str,
        fold: &mut Fold,
    ) {
        let mut merged: Option<ProjectRow> = None;
        for row in index
            .projects(partitions)
            .iter()
            .filter_map(|held| held.get(id))
        {
            match &mut merged {
                None => merged = Some((*row).clone()),
                Some(merged) => {
                    for path in &row.root_paths {
                        if !merged.root_paths.contains(path) {
                            merged.root_paths.push(path.clone());
                        }
                    }
                }
            }
        }
        let Some(merged) = merged else {
            self.projects.remove(id);
            return;
        };
        if self.projects.get(id) != Some(&merged) {
            fold.events
                .push(Mutation::Project(Box::new(merged.clone())));
            self.projects.insert(id.to_owned(), merged);
        }
    }

    fn fold_runtime<'a>(
        &mut self,
        partitions: &'a [Partition],
        index: &mut Index<'a>,
        id: &str,
        fold: &mut Fold,
    ) {
        let mut merged: Option<RuntimeRow> = None;
        for row in index
            .runtimes(partitions)
            .iter()
            .filter_map(|held| held.get(id))
        {
            match &mut merged {
                None => merged = Some((*row).clone()),
                Some(merged) => merged.enabled |= row.enabled,
            }
        }
        let Some(merged) = merged else {
            self.runtimes.remove(id);
            return;
        };
        if self.runtimes.get(id) != Some(&merged) {
            fold.events
                .push(Mutation::Runtime(Box::new(merged.clone())));
            self.runtimes.insert(id.to_owned(), merged);
        }
    }

    /// One partition: its own announcement, verbatim. Several: the sum,
    /// announced once when it moved or when the partition announced its
    /// own. A partition announces an unmoved revision when lifting its
    /// barrier shows publications without a revision step, so its readers
    /// re-read; a pass that moved nothing and announced nothing is silent.
    fn fold_library(
        &mut self,
        partitions: &[Partition],
        announced: Option<Mutation>,
        fold: &mut Fold,
    ) {
        let current = library_of(partitions);
        if partitions.len() == 1 {
            fold.events.extend(announced);
        } else if let Some(revision) = current
            && (current != self.library || announced.is_some())
        {
            fold.events.push(Mutation::ArtifactsChanged { revision });
        }
        self.library = current;
    }
}

fn usage_moved(root: String) -> Mutation {
    Mutation::UsageMoved {
        root_session_id: Some(root),
    }
}

/// The library revision the merged view answers.
pub(super) fn library_of(partitions: &[Partition]) -> Option<u64> {
    if let [one] = partitions {
        return one.mirror.library_revision();
    }
    partitions
        .iter()
        .filter_map(|partition| partition.mirror.library_revision())
        .fold(None, |sum: Option<u64>, revision| {
            Some(sum.unwrap_or(0).saturating_add(revision.saturating_add(1)))
        })
}

/// The partition that owns `id`, and its row.
fn owner_of<'a>(partitions: &'a [Partition], id: &str) -> Option<(&'a str, &'a SessionRow)> {
    let mut held = None;
    for partition in partitions {
        let Some(row) = partition.mirror.session(id) else {
            continue;
        };
        if row.stream_state != StreamState::Pending {
            return Some((partition.name.as_str(), row));
        }
        if held.is_none() {
            held = Some((partition.name.as_str(), row));
        }
    }
    held
}

/// The mirror answers projects and runtimes only as a whole list: each pass
/// indexes them once, and only when it names one.
#[derive(Default)]
struct Index<'a> {
    projects: Option<Vec<HashMap<&'a str, &'a ProjectRow>>>,
    runtimes: Option<Vec<HashMap<&'a str, &'a RuntimeRow>>>,
}

impl<'a> Index<'a> {
    fn projects(&mut self, partitions: &'a [Partition]) -> &[HashMap<&'a str, &'a ProjectRow>] {
        self.projects.get_or_insert_with(|| {
            partitions
                .iter()
                .map(|partition| {
                    partition
                        .mirror
                        .projects()
                        .map(|row| (row.id.as_str(), row))
                        .collect()
                })
                .collect()
        })
    }

    fn runtimes(&mut self, partitions: &'a [Partition]) -> &[HashMap<&'a str, &'a RuntimeRow>] {
        self.runtimes.get_or_insert_with(|| {
            partitions
                .iter()
                .map(|partition| {
                    partition
                        .mirror
                        .runtimes()
                        .map(|row| (row.id.as_str(), row))
                        .collect()
                })
                .collect()
        })
    }
}

/// The sessions a metadata pass over `ids` may drop from `mirror` without a
/// diff: each named session and its parent chain as the mirror holds it.
/// Called before the pass (the old ancestry) and after it (the new one), it
/// covers every row the pass re-reads.
pub(super) fn session_chains(
    mirror: &MetaMirror,
    ids: &BTreeSet<String>,
    into: &mut BTreeSet<String>,
) {
    for id in ids {
        let mut visited = BTreeSet::new();
        let mut current = Some(id.as_str());
        while let Some(at) = current {
            if !visited.insert(at) {
                break;
            }
            into.insert(at.to_owned());
            current = mirror
                .session(at)
                .and_then(|row| row.parent_session_id.as_deref());
        }
    }
}
