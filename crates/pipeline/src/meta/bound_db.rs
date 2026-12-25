//! What a shared database says about the sessions a pass chose, asked of it
//! in place with statements bound to those sessions.
//!
//! A pass that opens only chosen sessions never copies an agent's database:
//! a copy reads every session's pages to answer for one. It opens the
//! database where it lies, read-only ([`rosetta_capture::open_in_place`]),
//! and runs only the adapter's bound statements
//! ([`AgentAdapter::bound_plan`]): the chosen sessions' own rows, the direct
//! children of a set of sessions, and, for a take-in by project, every
//! session's id and working folder. Nothing else of another session is read.
//!
//! What the databases answer decides which sessions the pass opens. A session
//! is opened through a database only with its root, as the database's own
//! rows give it:
//!
//! - a root the take-in names, or one whose recorded folder is under a
//!   taken-in project, never one under a folder the source leaves out;
//! - a named session, or one a folder found, whose root is such a root (a
//!   child goes where its root goes, as a name's tree does in
//!   [`super::pick`]: naming a child whose root is not taken in opens nothing
//!   of that tree, and a child under a taken-in project whose root worked
//!   elsewhere is not opened either);
//! - and the descendants of those, found down the parent column, never a
//!   session under a left-out folder nor anything below it.
//!
//! A chosen session's own row gives its working folder, so a named session
//! whose recorded folder the source leaves out is left out by it, whether or
//! not projects are taken in: it is never opened, and it is counted as left
//! out ([`DbSelection::left_out`]), never as not found.
//!
//! A database of a session's own ([`AgentAdapter::database_owner`]) is read
//! whole, in place, only when its session is one of those, or a named one no
//! shared database holds once every shared database has answered; and it
//! confirms its session only when every session it lists is that one. For a
//! named session no shared database opened, that database's row is the one
//! that gives its folder: the database is read to learn it, and where the
//! source leaves that folder out the session is left out as above, whatever
//! else the database lists, and nothing else of it is opened.
//!
//! A project clause is never left unapplied without saying so: whenever
//! projects are taken in and a shared database could not be asked for its
//! folders (none is there, its statements read no folder column, it is gone,
//! or it stayed busy past the reader's bound), the answer says the clause
//! was not applied ([`DbSelection::project_unsupported`]).
//!
//! A shared database whose adapter declares no bound statements for its
//! stream is not opened at all. With nothing taken in, nothing is opened.
//!
//! One pass, one answer: each database is asked once, for the pick, and the
//! pass's own read of it then reads exactly the sessions it opened then
//! ([`taken_in_rows`]), never asking it again. A database that did not
//! answer the pick (it was gone, or busy past the reader's bound) opened
//! nothing, and nothing of it is read in that pass. Its path is still one
//! the pass's names admit ([`keeps_database`]), as is that of a database
//! made after the pick, wherever the pick would have read it had it
//! answered: a shared database, and a database of a session's own whose
//! session the pick reads such a database for. A later change of either
//! asks the databases again, and what they open then is read.
//!
//! A database glob also matches files that are no database: a lock or
//! marker file an agent keeps beside its database, a database file still
//! empty. Before a file is opened its header is read, and one that is no
//! database is not opened, kept or counted as a database that failed to
//! answer, as a pass that reads everything leaves it alone.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rosetta_adapter_support::{
    AgentAdapter, BoundPlan, FileDiscipline, FileFormat, StreamDriver, StreamSpec,
};
use rosetta_capture::{
    Bounds, CaptureError, DbReader, InPlaceOutcome, ReadTxn, ScannedFile, SqliteFileStatus,
};
use serde_json::Value;

use crate::instrument::{Instrument, Metric};
use crate::{IngestOptions, PipelineError, TakeIn, UnreadableFile};

/// The most generations followed down from the chosen sessions. A deeper
/// tree, or a cycle, stops here.
const MAX_TREE_DEPTH: usize = 100;

/// What the databases of one runtime answered for one take-in.
#[derive(Debug, Clone, Default)]
pub(crate) struct DbSelection {
    /// Native ids to open: the named ones a database holds, those a folder
    /// column found, and their descendants.
    pub sessions: BTreeSet<String>,
    /// Native ids a database row, or a database of the session's own, proved.
    pub confirmed: BTreeSet<String>,
    /// Named ids no database holds.
    pub not_found: BTreeSet<String>,
    /// Named ids a database holds and closed because their recorded folder
    /// is one the source leaves out: by a shared database's row, or, for a
    /// session no shared database opened, by its own database's. Nothing
    /// more of them is opened.
    pub left_out: BTreeSet<String>,
    /// Projects were taken in and the pass could not find every session of
    /// this runtime by folder through a database: no shared database is
    /// there, or one records no working folder, is gone, or stayed busy past
    /// the reader's bound. What the databases that did answer found by folder
    /// is still in `sessions`.
    pub project_unsupported: bool,
    /// The databases the pass reads, by their paths relative to the root,
    /// each with the native ids it opened when the pick asked it: every
    /// shared database that answered, with what it opens, and every database
    /// of a session's own that answered whose session the pass opens or
    /// names (save a named one its own row leaves out), with its session
    /// where it lists that one alone and nothing where it lists another (the
    /// pass then refuses it).
    kept: BTreeMap<String, BTreeSet<String>>,
    /// The take-in named a session or a project, so the pass asked this
    /// runtime's shared databases: every shared database the adapter reads
    /// bound is then one its names admit, whether or not it answered
    /// ([`keeps_database`]).
    asked: bool,
    /// The sessions whose own database the pick reads whenever it is there
    /// and answers: every session the pass opens and, once every shared
    /// database answered, every named one no shared database holds; never
    /// one a shared database keeps closed, nor one left out. A database of
    /// one of theirs is one the names admit, whether or not it answered or
    /// was there to ask ([`keeps_database`]).
    owners: BTreeSet<String>,
    /// The databases that did not answer because a file of theirs could not
    /// be read, by their paths relative to the root. The pass names them.
    pub(super) unreadable: BTreeMap<String, UnreadableFile>,
}

impl DbSelection {
    /// A database's answer. One whose files cannot be read gave none.
    fn answer<T>(
        &mut self,
        relative_path: &str,
        read: Result<Option<T>, PipelineError>,
    ) -> Result<Option<T>, PipelineError> {
        match read {
            Err(PipelineError::Capture(error)) => {
                let unreadable = UnreadableFile::of(relative_path, &error).ok_or(error)?;
                self.unreadable.insert(relative_path.to_owned(), unreadable);
                Ok(None)
            }
            read => read,
        }
    }
}

/// Ask the runtime's shared databases, in place, which of the taken-in
/// sessions they hold, which sessions worked under a taken-in project, and
/// which children those have; then the databases of a session's own, which
/// session they hold.
///
/// A take-in with no session and no project opens no database.
pub(crate) fn expand(
    adapter: &dyn AgentAdapter,
    root: &Path,
    inventory: &[ScannedFile],
    take_in: &TakeIn,
    opts: &IngestOptions,
    instrument: &Instrument,
) -> Result<DbSelection, PipelineError> {
    expand_bounded(
        adapter,
        root,
        inventory,
        take_in,
        opts,
        instrument,
        pick_bounds(),
    )
}

/// The bound [`expand`] reads with: the copy's own, save where a test of
/// what follows a busy database shortens it.
fn pick_bounds() -> Bounds {
    #[cfg(test)]
    if let Some(bounds) = tests::PICK_BOUNDS.with(std::cell::Cell::get) {
        return bounds;
    }
    Bounds::COPY
}

/// [`expand`], reading each database with `bounds`.
fn expand_bounded(
    adapter: &dyn AgentAdapter,
    root: &Path,
    inventory: &[ScannedFile],
    take_in: &TakeIn,
    opts: &IngestOptions,
    instrument: &Instrument,
    bounds: Bounds,
) -> Result<DbSelection, PipelineError> {
    let mut selection = DbSelection::default();
    if take_in.sessions.is_empty() && take_in.projects.is_empty() {
        return Ok(selection);
    }
    selection.asked = true;
    let databases = databases(adapter, inventory);
    let reading = Reading {
        adapter,
        root,
        instrument,
        bounds,
    };

    // Named ids a shared database holds, opened or not.
    let mut held = BTreeSet::new();
    // Of those, the ones whose root or folder keeps them closed.
    let mut closed = BTreeSet::new();
    // The shared databases the adapter reads bound: how many there are, how
    // many answered, and how many answered for their folders.
    let (mut shared, mut answered, mut by_folder) = (0_usize, 0_usize, 0_usize);
    for (file, stream) in &databases {
        if adapter
            .database_owner(&stream.id, &file.relative_path)
            .is_some()
        {
            continue;
        }
        // A stream with no bound statements is never opened: asked with no
        // tables, the adapter says whether it reads this stream bound at all.
        if adapter.bound_plan(&stream.id, &BTreeSet::new()).is_none() {
            continue;
        }
        opts.check_cancelled()?;
        if reading.is_no_database(&file.relative_path)? {
            continue;
        }
        shared += 1;
        // Asked once: what it opens now is what the pass reads of it. One
        // that does not answer opens nothing and is not kept.
        let found = reading.ask_shared(file, stream, take_in);
        let Some(found) = selection.answer(&file.relative_path, found)? else {
            continue;
        };
        answered += 1;
        by_folder += usize::from(found.by_folder);
        held.extend(found.held);
        closed.extend(found.closed);
        selection.left_out.extend(found.left_out);
        selection.sessions.extend(found.open.iter().cloned());
        selection
            .kept
            .insert(file.relative_path.clone(), found.open);
    }

    // A database of a session's own is read only for a session the pass
    // opens, or a named one no shared database holds. While a shared
    // database has not answered, nobody knows whether it holds a named
    // session under a root that is not taken in, so only the sessions the
    // pass already opens are candidates.
    let mut candidates = selection.sessions.clone();
    if answered == shared {
        candidates.extend(take_in.sessions.difference(&held).cloned());
    }
    let mut owned = BTreeSet::new();
    for (file, stream) in &databases {
        let Some(owner) = adapter.database_owner(&stream.id, &file.relative_path) else {
            continue;
        };
        if !candidates.contains(&owner) || closed.contains(&owner) {
            continue;
        }
        opts.check_cancelled()?;
        if reading.is_no_database(&file.relative_path)? {
            continue;
        }
        let own = reading.holds_only(file, stream, &owner, take_in);
        let Some(own) = selection.answer(&file.relative_path, own)? else {
            continue;
        };
        // A named session no shared database opened is known by this row
        // alone, and so is its folder: one the source leaves out leaves the
        // session out, whatever else the database lists, and nothing more of
        // it is opened or refused. (A session a shared database opened was
        // judged by that row's folder.)
        if own.left_out && !selection.sessions.contains(&owner) {
            selection.left_out.insert(owner);
            continue;
        }
        // Kept once it answered, whether or not it confirms: the pass reads
        // it by its name and refuses it there when it lists another session.
        let mut opens = BTreeSet::new();
        if own.alone {
            opens.insert(owner.clone());
            owned.insert(owner);
        }
        selection.kept.insert(file.relative_path.clone(), opens);
    }

    // The sessions the loop above read a database of their own for, or
    // would have where it is gone, busy or made only later. One its own row
    // left out is not among them.
    selection.owners = candidates
        .into_iter()
        .filter(|owner| !closed.contains(owner) && !selection.left_out.contains(owner))
        .collect();
    selection.sessions.extend(owned.iter().cloned());
    selection.confirmed = selection.sessions.clone();
    if answered > 0 || !owned.is_empty() {
        selection.not_found = take_in
            .sessions
            .iter()
            .filter(|id| {
                !held.contains(*id) && !owned.contains(*id) && !selection.left_out.contains(*id)
            })
            .cloned()
            .collect();
    }
    // Never silently unapplied: every shared database must have answered
    // for its folders, and there must be one.
    selection.project_unsupported =
        !take_in.projects.is_empty() && (shared == 0 || by_folder < shared);
    Ok(selection)
}

/// Whether a pass that opens only chosen sessions keeps the database at
/// `relative_path` among the files its names admit: a database the pick
/// kept, and, once the pass asked the databases at all, every database the
/// pick would have read had it answered, whether or not it answered or was
/// there to ask, so that a later change of it asks the databases again:
/// every shared database the adapter reads bound, and a database of a
/// session's own whose session is one the pick reads such a database for
/// ([`DbSelection::owners`]). What the pass reads of a database is only what
/// it opened for the pick ([`taken_in_rows`]): nothing, of one that did not
/// answer. A sidecar (`-wal`, `-shm`, `-journal`) goes with its database,
/// and a member (`<db>#<native id>`) is asked about by its database. Pure:
/// nothing is opened.
pub(crate) fn keeps_database(
    adapter: &dyn AgentAdapter,
    relative_path: &str,
    sel: &DbSelection,
) -> bool {
    let database = database_of(relative_path);
    sel.kept.contains_key(database)
        || (sel.asked
            && (is_bound_shared(adapter, database) || is_chosen_own(adapter, database, sel)))
}

/// Whether the database at `relative_path` opened the session `native` when
/// the pick asked it, so that its member `<db>#<native>` is one the pass
/// reads. A database that did not answer the pick, or that the pick did not
/// keep, opened nothing, and one kept for some sessions opened only those,
/// whatever another database of the runtime opened. A sidecar goes with its
/// database, as in [`keeps_database`]. Pure: nothing is opened.
pub(crate) fn opens(relative_path: &str, native: &str, sel: &DbSelection) -> bool {
    sel.kept
        .get(database_of(relative_path))
        .is_some_and(|opened| opened.contains(native))
}

/// The database a path is of: a member's (`<db>#<native id>`) and a
/// sidecar's (`-wal`, `-shm`, `-journal`) own, or the path itself.
fn database_of(relative_path: &str) -> &str {
    let database = crate::snapshot::virtual_db_path(relative_path).unwrap_or(relative_path);
    ["-wal", "-shm", "-journal"]
        .iter()
        .find_map(|suffix| database.strip_suffix(suffix))
        .unwrap_or(database)
}

/// Whether the file at `relative_path` is, by its path, a shared database
/// the adapter reads bound: of a stream it drives as a database, of no
/// session's own, with bound statements for that stream. Pure: nothing is
/// opened.
fn is_bound_shared(adapter: &dyn AgentAdapter, relative_path: &str) -> bool {
    adapter
        .layout()
        .matching_stream(relative_path)
        .is_some_and(|stream| {
            is_database_stream(adapter, stream)
                && adapter.database_owner(&stream.id, relative_path).is_none()
                && adapter.bound_plan(&stream.id, &BTreeSet::new()).is_some()
        })
}

/// Whether the file at `relative_path` is, by its path, a database of a
/// session's own whose session is one the pick reads such a database for
/// ([`DbSelection::owners`]). Pure: nothing is opened.
fn is_chosen_own(adapter: &dyn AgentAdapter, relative_path: &str, sel: &DbSelection) -> bool {
    adapter
        .layout()
        .matching_stream(relative_path)
        .is_some_and(|stream| {
            is_database_stream(adapter, stream)
                && adapter
                    .database_owner(&stream.id, relative_path)
                    .is_some_and(|owner| sel.owners.contains(&owner))
        })
}

/// What a pass that opens only chosen sessions reads of one database for its
/// meta phase.
pub(super) enum TakenIn {
    /// The database is gone.
    Missing,
    /// Busy past the reader's bound: nothing was read, as a copy that stays
    /// unstable reads nothing.
    Busy,
    /// Nothing of it is read: a database the pick did not keep, a shared one
    /// that opened nothing or has no bound statements for its tables, or a
    /// database of a session's own that listed another session when the
    /// pick asked it and lists its own alone now (the pick's answer stands
    /// for the pass).
    Unread,
    /// A database of a session's own that lists another session than its
    /// name gives (that session's native id). Nothing of it is kept.
    Refused(String),
    /// The session rows, in the whole plan's aliases and order, of the taken
    /// in sessions this database holds.
    Rows(Vec<String>),
}

/// The session rows of one database for a pass whose pick the databases
/// answered with `db`: from a shared database, its bound session statement
/// over exactly the ids it opened when the pick asked it; from a database of
/// a session's own, the whole plan's rows, read in place, once every session
/// it lists is its owner. The database is never asked again which sessions
/// it opens, so what the pass reads of it is what [`expand`] said.
///
/// A named id the shared database holds and does not open (its root is not
/// taken in, or its folder is left out) is among the picked ids, and its row
/// is still never read here: what is read of a shared database is what it
/// opened, never more.
pub(super) fn taken_in_rows(
    adapter: &dyn AgentAdapter,
    root: &Path,
    stream_id: &str,
    db_relative: &str,
    db: &DbSelection,
    instrument: &Instrument,
) -> Result<TakenIn, PipelineError> {
    let reading = Reading {
        adapter,
        root,
        instrument,
        bounds: Bounds::COPY,
    };
    reading.taken_in_rows(stream_id, db_relative, db)
}

/// What one shared database answered for a take-in.
#[derive(Default)]
struct Found {
    /// Named ids it holds.
    held: BTreeSet<String>,
    /// Of those, the ones under a root that is not taken in, or under a
    /// folder the source leaves out.
    closed: BTreeSet<String>,
    /// Of `closed`, the ones whose own recorded folder is left out.
    left_out: BTreeSet<String>,
    /// The sessions this database opens.
    open: BTreeSet<String>,
    /// Projects were taken in, and its folder statement was read.
    by_folder: bool,
}

/// What a database of a session's own lists.
#[derive(Default)]
struct Own {
    /// Its owner, and no other session.
    alone: bool,
    /// A row of its owner's records a folder the source leaves out.
    left_out: bool,
}

/// One runtime's databases, read in place with one bound.
struct Reading<'a> {
    adapter: &'a dyn AgentAdapter,
    root: &'a Path,
    instrument: &'a Instrument,
    bounds: Bounds,
}

impl Reading<'_> {
    /// [`taken_in_rows`], with this reading's bound.
    fn taken_in_rows(
        &self,
        stream_id: &str,
        db_relative: &str,
        db: &DbSelection,
    ) -> Result<TakenIn, PipelineError> {
        let adapter = self.adapter;
        let Some(opened) = db.kept.get(db_relative) else {
            return Ok(TakenIn::Unread);
        };
        let owner = adapter.database_owner(stream_id, db_relative);
        if owner.is_none() && opened.is_empty() {
            return Ok(TakenIn::Unread);
        }
        let Some(reader) = self.open(db_relative)? else {
            return Ok(TakenIn::Missing);
        };
        let read = self.read(&reader, |txn| {
            let tables = txn.tables()?;
            match &owner {
                Some(owner) => {
                    let Some(plan) = adapter
                        .snapshot_plan_for_tables(stream_id, &tables)
                        .or_else(|| adapter.snapshot_plan(stream_id))
                    else {
                        return Ok(TakenIn::Unread);
                    };
                    let rows = txn.query_rows(&plan.sessions_sql, None)?;
                    for row in &rows {
                        if let Some(native) = native_of(adapter, stream_id, row)?
                            && native != *owner
                        {
                            return Ok(TakenIn::Refused(native));
                        }
                    }
                    if !opened.contains(owner) {
                        return Ok(TakenIn::Unread);
                    }
                    Ok(TakenIn::Rows(rows))
                }
                None => {
                    let Some(plan) = adapter.bound_plan(stream_id, &tables) else {
                        return Ok(TakenIn::Unread);
                    };
                    Ok(TakenIn::Rows(
                        txn.query_rows(&plan.sessions_sql, Some(&json_ids(opened)))?,
                    ))
                }
            }
        })?;
        Ok(read.unwrap_or(TakenIn::Busy))
    }

    /// Ask one shared database, in one read, what it opens for `take_in`
    /// ([`found_in`]). `None`: it is gone, busy past the bound, or has no
    /// bound statements for its tables.
    fn ask_shared(
        &self,
        file: &ScannedFile,
        stream: &StreamSpec,
        take_in: &TakeIn,
    ) -> Result<Option<Found>, PipelineError> {
        let adapter = self.adapter;
        let Some(reader) = self.open(&file.relative_path)? else {
            return Ok(None);
        };
        let found = self.read(&reader, |txn| {
            let Some(plan) = adapter.bound_plan(&stream.id, &txn.tables()?) else {
                return Ok(None);
            };
            found_in(adapter, txn, &plan, &stream.id, take_in).map(Some)
        })?;
        Ok(found.flatten())
    }

    /// What a database of `owner`'s own lists: whether it lists `owner` and
    /// no other session, and whether a row of `owner`'s there records a
    /// folder `take_in` leaves out. `None`: it is gone, or busy past the
    /// bound.
    fn holds_only(
        &self,
        file: &ScannedFile,
        stream: &StreamSpec,
        owner: &str,
        take_in: &TakeIn,
    ) -> Result<Option<Own>, PipelineError> {
        let adapter = self.adapter;
        let Some(reader) = self.open(&file.relative_path)? else {
            return Ok(None);
        };
        let holds = self.read(&reader, |txn| {
            let tables = txn.tables()?;
            let Some(plan) = adapter
                .snapshot_plan_for_tables(&stream.id, &tables)
                .or_else(|| adapter.snapshot_plan(&stream.id))
            else {
                return Ok(Own::default());
            };
            let mut listed = BTreeSet::new();
            let mut left_out = false;
            for row in txn.query_rows(&plan.sessions_sql, None)? {
                let skim = adapter.snapshot_session(&stream.id, &parse(&row)?);
                left_out |= skim.session_id.as_deref() == Some(owner)
                    && skim
                        .cwd
                        .as_deref()
                        .is_some_and(|cwd| take_in.excluded_projects.excludes(cwd));
                listed.extend(skim.session_id);
            }
            Ok(Own {
                alone: listed.len() == 1 && listed.contains(owner),
                left_out,
            })
        })?;
        Ok(holds)
    }

    /// Whether the file at `relative`, which a database glob matched, is
    /// there and is no database: a lock or marker file an agent keeps beside
    /// its database, or a database file still empty. Such a file is not
    /// opened, kept or counted, as the inventory leaves it alone. Only the
    /// file's header is read, and only of a file the pass is about to open:
    /// a database the pass does not open is not touched to answer this. One
    /// whose header cannot be read is not known to be no database: it is
    /// asked, and gives no answer.
    fn is_no_database(&self, relative: &str) -> Result<bool, PipelineError> {
        match self.instrument.time(Metric::SkimNanos, || {
            rosetta_capture::sqlite_file_status(&self.root.join(relative))
        }) {
            Err(error) if error.unreadable_source() => Ok(false),
            status => Ok(status? == SqliteFileStatus::NotDatabase),
        }
    }

    /// Open the database at `relative` in place. `None`: it is gone.
    fn open(&self, relative: &str) -> Result<Option<Box<DbReader>>, PipelineError> {
        match self.instrument.time(Metric::SkimNanos, || {
            rosetta_capture::open_in_place_bounded(&self.root.join(relative), self.bounds)
        })? {
            InPlaceOutcome::Ready(reader) => Ok(Some(reader)),
            InPlaceOutcome::Missing => Ok(None),
        }
    }

    /// One read of `reader`, counted, with the full-scan steps it took added
    /// once it ends. `None`: busy past the reader's bound.
    fn read<T>(
        &self,
        reader: &DbReader,
        f: impl FnMut(&ReadTxn<'_>) -> Result<T, CaptureError>,
    ) -> Result<Option<T>, PipelineError> {
        let before = reader.stats().fullscan_steps;
        let read = self.instrument.time(Metric::SkimNanos, || reader.read(f));
        self.instrument.add(Metric::SqliteInPlaceReads, 1);
        self.instrument.add(
            Metric::SqliteFullscanSteps,
            reader.stats().fullscan_steps - before,
        );
        Ok(read?)
    }
}

/// What one shared database opens for `take_in`, in the read `txn`: the
/// sessions it records under a taken-in project, the named sessions it
/// holds, where the roots of both are, and the descendants of what it opens.
/// [`expand`] asks it once, for the pick; the pass's own read of the
/// database then reads what it opened.
fn found_in(
    adapter: &dyn AgentAdapter,
    txn: &ReadTxn<'_>,
    plan: &BoundPlan,
    stream_id: &str,
    take_in: &TakeIn,
) -> Result<Found, CaptureError> {
    let mut found = Found::default();
    // By project: each session's id and folder, matched as the folder
    // exclusions match, never by SQL.
    let mut by_project = BTreeSet::new();
    let mut left_out = BTreeSet::new();
    if !take_in.projects.is_empty()
        && let Some(folders) = &plan.folders_sql
    {
        found.by_folder = true;
        for row in txn.query_rows(folders, None)? {
            let value = parse(&row)?;
            let Some(native) = value["native_session_id"].as_str() else {
                continue;
            };
            match value["cwd"].as_str() {
                Some(cwd) if take_in.excluded_projects.excludes(cwd) => {
                    left_out.insert(native.to_owned());
                }
                Some(cwd) if take_in.projects.excludes(cwd) => {
                    by_project.insert(native.to_owned());
                }
                _ => {}
            }
        }
    }
    // The rows of the named sessions and of those a folder found, each with
    // the root it gives where that is another session.
    let asked: BTreeSet<&String> = take_in.sessions.iter().chain(&by_project).collect();
    let mut roots: BTreeMap<String, Option<String>> = BTreeMap::new();
    if !asked.is_empty() {
        for row in txn.query_rows(&plan.sessions_sql, Some(&json_ids(asked)))? {
            let skim = adapter.snapshot_session(stream_id, &parse(&row)?);
            let Some(native) = skim.session_id else {
                continue;
            };
            // Its own row gives its folder: one the source leaves out is
            // left out whatever projects are taken in.
            if skim
                .cwd
                .as_deref()
                .is_some_and(|cwd| take_in.excluded_projects.excludes(cwd))
            {
                left_out.insert(native.clone());
            }
            // Where the row gives no root (an orphan, a cycle), its parent
            // stands for it: a session that names a parent is never taken
            // for a root.
            let up = skim
                .root_session_id
                .or(skim.parent_session_id)
                .filter(|up| *up != native);
            roots.insert(native, up);
        }
    }
    // A root is taken in when the take-in names it or its folder is under a
    // taken-in project, and its folder is not left out.
    let taken = |id: &str| {
        !left_out.contains(id) && (take_in.sessions.contains(id) || by_project.contains(id))
    };
    for (native, up) in &roots {
        let named = take_in.sessions.contains(native);
        if named {
            found.held.insert(native.clone());
        }
        // A session opens with its root, named or found by folder alike, and
        // never from a folder the source leaves out.
        if !left_out.contains(native) && up.as_deref().is_none_or(&taken) {
            found.open.insert(native.clone());
        } else if named {
            found.closed.insert(native.clone());
            if left_out.contains(native) {
                found.left_out.insert(native.clone());
            }
        }
    }
    // Down the parent column, a generation at a time, never into a folder
    // the source leaves out. Where no folders statement was read, each new
    // generation's own rows give its folders, read bound to it alone.
    if let Some(children) = &plan.children_sql {
        let rows_give_folders = !found.by_folder && !take_in.excluded_projects.is_empty();
        let mut frontier = found.open.clone();
        for _ in 0..MAX_TREE_DEPTH {
            if frontier.is_empty() {
                break;
            }
            let mut next = BTreeSet::new();
            for row in txn.query_rows(children, Some(&json_ids(&frontier)))? {
                let value = parse(&row)?;
                let Some(child) = value["native_session_id"].as_str() else {
                    continue;
                };
                if !left_out.contains(child) && !found.open.contains(child) {
                    next.insert(child.to_owned());
                }
            }
            if rows_give_folders && !next.is_empty() {
                for row in txn.query_rows(&plan.sessions_sql, Some(&json_ids(&next)))? {
                    let skim = adapter.snapshot_session(stream_id, &parse(&row)?);
                    if let Some(native) = skim.session_id
                        && skim
                            .cwd
                            .as_deref()
                            .is_some_and(|cwd| take_in.excluded_projects.excludes(cwd))
                    {
                        left_out.insert(native);
                    }
                }
                next.retain(|child| !left_out.contains(child));
            }
            found.open.extend(next.iter().cloned());
            frontier = next;
        }
    }
    Ok(found)
}

/// The inventory's databases: files of a stream the adapter drives as a
/// database, sidecars left out.
fn databases<'a>(
    adapter: &'a dyn AgentAdapter,
    inventory: &'a [ScannedFile],
) -> Vec<(&'a ScannedFile, &'a StreamSpec)> {
    let layout = adapter.layout();
    inventory
        .iter()
        .filter(|file| !rosetta_capture::is_db_sidecar(&file.relative_path))
        .filter_map(|file| {
            let stream = crate::discover::inventory_stream(layout, file)?;
            is_database_stream(adapter, stream).then_some((file, stream))
        })
        .collect()
}

/// Whether the adapter drives `stream` as a database.
fn is_database_stream(adapter: &dyn AgentAdapter, stream: &StreamSpec) -> bool {
    adapter.stream_driver(&stream.id) == Some(StreamDriver::SqliteSnapshot)
        && stream.file_format == FileFormat::Sqlite
        && stream.discipline == FileDiscipline::Database
}

/// A set of native ids as the bound statements' `?1`: a JSON array.
fn json_ids<'a>(ids: impl IntoIterator<Item = &'a String>) -> String {
    serde_json::to_string(&ids.into_iter().collect::<Vec<_>>()).expect("strings encode")
}

fn parse(row: &str) -> Result<Value, CaptureError> {
    serde_json::from_str(row).map_err(|error| {
        CaptureError::InvalidConfig(format!("a database row is not an object: {error}"))
    })
}

/// The native session a session row names, as the adapter reads the row.
fn native_of(
    adapter: &dyn AgentAdapter,
    stream_id: &str,
    row: &str,
) -> Result<Option<String>, CaptureError> {
    Ok(adapter.snapshot_session(stream_id, &parse(row)?).session_id)
}

#[cfg(test)]
#[path = "bound_db_tests.rs"]
mod tests;
