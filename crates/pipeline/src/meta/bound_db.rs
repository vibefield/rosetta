//! What a shared database says about the sessions a pass chose, asked of it
//! in place with statements bound to those sessions.
//!
//! Nothing here reads a database yet. Until a bound reader stands behind
//! these two functions, a pass that opens only chosen sessions keeps NO
//! database among the files it reads: no database is opened, copied or
//! queried there, no session is found through one, and a path that needs a
//! database's confirmation is not picked.

use std::collections::BTreeSet;
use std::path::Path;

use rosetta_adapter_support::AgentAdapter;
use rosetta_capture::ScannedFile;

use crate::instrument::Instrument;
use crate::{IngestOptions, PipelineError, TakeIn};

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
    /// Projects were taken in and no database of this agent records a
    /// working folder: nothing was found by project.
    pub project_unsupported: bool,
}

/// Ask the runtime's shared databases, in place, which of the taken-in
/// sessions they hold, which sessions worked under a taken-in project, and
/// which children those have.
///
/// The standing answer is the empty one: no database is opened.
pub(crate) fn expand(
    _adapter: &dyn AgentAdapter,
    _root: &Path,
    _inventory: &[ScannedFile],
    _take_in: &TakeIn,
    _opts: &IngestOptions,
    _instrument: &Instrument,
) -> Result<DbSelection, PipelineError> {
    Ok(DbSelection::default())
}

/// Whether a pass that opens only chosen sessions keeps the database at
/// `relative_path` among the files it reads.
///
/// The standing answer is no, for every database.
pub(crate) fn keeps_database(
    _adapter: &dyn AgentAdapter,
    _relative_path: &str,
    _sel: &DbSelection,
) -> bool {
    false
}
