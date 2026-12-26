//! Recheck only a capture candidate's metadata dependencies. This index lives
//! with the roster, never in the projection or ledger. Withheld sources stay
//! in it: their fresh cwd may still exclude a sibling or a later child.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rosetta_adapter_support::{AgentAdapter, StreamDriver};
use rosetta_capture::ScannedFile;
use rosetta_core::rows::RuntimeRow;
use rosetta_store::{Store, queries};

use super::pick::{self, PickNames};
use super::{
    CwdAdmission, MetaOutput, MetaReport, Pass, SessionFile, exclusions, inventory, verify,
};
use crate::{IngestOptions, Instrument, PipelineError};

#[derive(Debug, Default)]
pub struct AdmissionSources {
    complete: bool,
    sources: BTreeMap<String, BTreeMap<String, ScannedFile>>,
    parents: BTreeMap<String, BTreeSet<String>>,
    /// The names the inventory picked by, when it opened only chosen
    /// sessions; `None` when it read its whole root, or before any
    /// inventory has finished.
    pick: Option<PickNames>,
    /// The inventory's runtime has no selection, so it opened nothing.
    opened_nothing: bool,
    /// The sources the inventory refused for what they held, by the path
    /// each is rostered by: a transcript's own path, a member of a document
    /// or of a database by its own `<file>#<native id>`, never by the file
    /// that holds it, and a file whose members have no identity of their own
    /// by its own path. Only [`AdmissionSources::considered`] reads them.
    refused: BTreeSet<String>,
}

pub struct AdmissionCheck {
    /// The original candidates whose identities still pass folder policy.
    pub files: Vec<SessionFile>,
    /// Includes dependent sessions outside this pass's capture candidates.
    pub excluded_sessions: BTreeSet<String>,
    /// A source changed identity; full admission must settle its new rows
    /// before it can be captured. Ordinary appends never take this path.
    pub requires_admission: bool,
}

impl AdmissionSources {
    pub(super) fn finish_inventory(&mut self) {
        self.complete = true;
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.complete
    }

    pub(super) fn picked_by(&mut self, names: PickNames) {
        self.pick = Some(names);
    }

    /// The inventory's runtime has no selection: it picked by no name, and
    /// considered nothing.
    pub(super) fn opened_nothing(&mut self) {
        self.pick = Some(PickNames::default());
        self.opened_nothing = true;
    }

    /// The transcripts the inventory refused, by the path each is rostered
    /// by. A recheck adds none: one that refuses a re-read source asks for a
    /// full admission, which takes a new inventory.
    pub(super) fn refused(&mut self, paths: BTreeSet<String>) {
        self.refused = paths;
    }

    /// [`super::MetaReport::considered`]: whether the finished inventory read
    /// a source at `relative_path`, or would read one that appeared there.
    ///
    /// `relative_path` is the rostered path as the caller holds it. A
    /// member's `<file>#<native id>` is split here at its first `#`, as the
    /// pipeline's own mappers split it: the names are asked by the file, and
    /// the refused paths by the member's own key and by its file, since a
    /// file whose members have no identity of their own is refused by its
    /// own path.
    pub(super) fn considered(&self, adapter: &dyn AgentAdapter, relative_path: &str) -> bool {
        if !self.complete || self.opened_nothing {
            return false;
        }
        match &self.pick {
            None => true,
            Some(names) => {
                !self.refused.contains(relative_path)
                    && match relative_path.split_once('#') {
                        None => names.admits(adapter, relative_path),
                        Some((file, native)) => {
                            !self.refused.contains(file)
                                && names.admits_member(adapter, file, native)
                        }
                    }
            }
        }
    }

    /// The names the inventory picked by, for a path seen after it: `Some`
    /// when the inventory opened only chosen sessions (or nothing at all),
    /// so that a path its names do not admit must not be opened either.
    /// `None`: the inventory read its whole root, or none has finished yet.
    /// `None` alone therefore does not say that a path may be read: whether
    /// the pass reads its whole root is the selection's to say.
    pub(crate) fn pick_names(&self) -> Option<&PickNames> {
        self.pick.as_ref()
    }

    pub(crate) fn observe_sources(&mut self, files: &[SessionFile]) {
        for file in files {
            let physical = match file.driver {
                StreamDriver::JsonLines => None,
                StreamDriver::DocumentSnapshot => {
                    crate::document::virtual_document_path(&file.relative_path)
                }
                StreamDriver::SqliteSnapshot => {
                    crate::snapshot::virtual_db_path(&file.relative_path)
                }
            }
            .unwrap_or(&file.relative_path);
            self.sources
                .entry(file.session_id.clone())
                .or_default()
                .insert(
                    physical.to_owned(),
                    ScannedFile {
                        relative_path: physical.to_owned(),
                        size: file.size,
                        modified_ms: file.modified_ms,
                        class: None,
                    },
                );
        }
    }

    pub(super) fn observe_parents(&mut self, admission: &CwdAdmission) {
        for (id, parents) in &admission.parents {
            self.parents
                .entry(id.clone())
                .or_default()
                .extend(parents.iter().cloned());
        }
    }

    /// Read each relevant physical source at most once, following both
    /// retained and newly skimmed ancestry until no dependency remains.
    /// Shared databases/documents are enumerated at their physical path.
    /// No metadata is journaled or applied by this check; retirement changes
    /// only the RAM publication gate for already interrupted sources.
    ///
    /// Under a selection the same bounded re-read is held to it as the
    /// inventory was: a pass that opens only chosen sessions re-reads nothing
    /// its names do not admit, verifies what it re-read against those names,
    /// and every such pass keeps only what its source selects. A runtime
    /// with no selection admits nothing and reads nothing.
    #[allow(clippy::too_many_arguments)]
    pub fn recheck(
        &mut self,
        adapter: &dyn AgentAdapter,
        runtime: &RuntimeRow,
        root: &Path,
        store: &mut Store,
        files: &[SessionFile],
        opts: &IngestOptions,
        instrument: &Instrument,
    ) -> Result<AdmissionCheck, PipelineError> {
        if opts.folder_policy_is_empty(&runtime.id) || files.is_empty() {
            return Ok(AdmissionCheck {
                files: files.to_vec(),
                excluded_sessions: BTreeSet::new(),
                requires_admission: false,
            });
        }
        let pass = Pass::of(opts, &runtime.id);
        if matches!(pass, Pass::Nothing) {
            return Ok(AdmissionCheck {
                files: Vec::new(),
                excluded_sessions: BTreeSet::new(),
                requires_admission: false,
            });
        }
        if !self.complete {
            return Ok(AdmissionCheck {
                files: Vec::new(),
                excluded_sessions: BTreeSet::new(),
                requires_admission: true,
            });
        }
        // The names the inventory picked by. An inventory that read its whole
        // root picked by none, and then a pass that opens only chosen
        // sessions admits nothing by name.
        let no_names = PickNames::default();
        let by_name = matches!(pass, Pass::Selected(..));
        self.observe_sources(files);
        let admission = CwdAdmission::new(opts.exclude_cwds.clone());
        let mut output = MetaOutput {
            admission: match pass.selection() {
                Some(_) => admission.selecting(),
                None => admission,
            },
            selection: pass.selection().cloned(),
            take_in: by_name.then(|| self.pick_names().unwrap_or(&no_names).ids().clone()),
            ..MetaOutput::default()
        };
        let mut report = MetaReport::default();
        let mut pending: Vec<_> = files.iter().map(|file| file.session_id.clone()).collect();
        let mut visited = BTreeSet::new();
        let mut read = BTreeSet::new();
        let mut reread = Vec::new();
        loop {
            let mut batch = BTreeMap::new();
            while let Some(id) = pending.pop() {
                if !visited.insert(id.clone()) {
                    continue;
                }
                if let Some(row) = queries::session(store.conn(), &id)? {
                    output.admission.observe_row(&row);
                }
                for parents in [self.parents.get(&id), output.admission.parents.get(&id)]
                    .into_iter()
                    .flatten()
                {
                    pending.extend(
                        parents
                            .iter()
                            .filter(|parent| !visited.contains(*parent))
                            .cloned(),
                    );
                }
                for (path, source) in self.sources.get(&id).into_iter().flatten() {
                    if !read.insert(path.clone()) {
                        continue;
                    }
                    if by_name && !self.pick_names().unwrap_or(&no_names).admits(adapter, path) {
                        continue;
                    }
                    let mut source = source.clone();
                    match std::fs::metadata(root.join(path)) {
                        Ok(stat) => {
                            source.size = stat.len();
                            source.modified_ms = stat
                                .modified()
                                .ok()
                                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                                .map_or(source.modified_ms, |time| time.as_millis() as i64);
                        }
                        Err(error) if rosetta_capture::is_gone(&root.join(path), &error) => {}
                        Err(error) => {
                            return Err(rosetta_capture::CaptureError::Io {
                                operation: "checking source admission",
                                path: root.join(path).display().to_string(),
                                source: error,
                            }
                            .into());
                        }
                    }
                    batch.insert(path.clone(), source);
                }
            }
            if batch.is_empty() {
                break;
            }
            let batch: Vec<_> = batch.into_values().collect();
            if by_name {
                // A re-read transcript is held to its name as the
                // inventory's was, before anything of it is merged.
                output
                    .named_sessions
                    .extend(verify::named_sessions(&pick::names_of(adapter, &batch)));
            }
            inventory::read_inventory(
                adapter,
                runtime,
                root,
                &batch,
                by_name.then(|| self.pick_names().unwrap_or(&no_names).db()),
                opts,
                instrument,
                1,
                &mut report,
                &mut output,
            )?;
            reread.extend(batch);
            // A rewritten child can name a parent absent from its retained
            // row. Expand before filtering, including ledger-only sources.
            for id in &visited {
                if let Some(parents) = output.admission.parents.get(id) {
                    pending.extend(
                        parents
                            .iter()
                            .filter(|parent| !visited.contains(*parent))
                            .cloned(),
                    );
                }
            }
        }
        // A source refused for naming another session than its name gives
        // changed identity all the same: a full admission settles it.
        let identities: BTreeMap<_, _> = output
            .files
            .iter()
            .map(|file| (file.relative_path.as_str(), file.session_id.as_str()))
            .chain(
                output
                    .refused
                    .iter()
                    .map(|(path, session)| (path.as_str(), session.as_str())),
            )
            .collect();
        let requires_admission = files.iter().any(|file| {
            identities
                .get(file.relative_path.as_str())
                .is_some_and(|id| *id != file.session_id)
        });
        self.observe_sources(&output.files);
        let mut admission = std::mem::take(&mut output.admission);
        // What the re-read found is held to the selection where the
        // inventory's skim was: verify, then select, then the folder policy.
        let mut excluded = BTreeSet::new();
        if let Some(selection) = pass.selection() {
            let named = pick::names_of(adapter, &reread);
            let picked = match &pass {
                Pass::Selected(_, take_in) => Some(verify::Picked {
                    names: self.pick_names().unwrap_or(&no_names),
                    named: &named,
                    take_in,
                }),
                Pass::Plain | Pass::Whole(_) | Pass::Nothing => None,
            };
            excluded = verify::settle(
                selection,
                picked,
                false,
                runtime,
                &mut output,
                &mut admission,
                store,
            )?
            .withheld;
        }
        excluded.extend(admission.filter(&mut output, store)?);
        self.observe_parents(&admission);
        if !excluded.is_empty() {
            // Retire pending descendants too, without reading unrelated
            // sources. Ordinary allowed appends do not walk this graph.
            let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
            for (id, parents) in &self.parents {
                for parent in parents {
                    children.entry(parent).or_default().push(id);
                }
            }
            let mut pending: Vec<_> = excluded.iter().cloned().collect();
            while let Some(id) = pending.pop() {
                for child in children.get(id.as_str()).into_iter().flatten() {
                    if excluded.insert((*child).to_owned()) {
                        pending.push((*child).to_owned());
                    }
                }
            }
            exclusions::retire_interrupted_sources(
                &runtime.id,
                store,
                &opts.exclude_cwds,
                &excluded,
            )?;
        }
        let admitted: BTreeMap<_, _> = output
            .files
            .iter()
            .map(|file| (file.relative_path.as_str(), file.session_id.as_str()))
            .collect();
        let files = files
            .iter()
            .filter(|file| {
                !excluded.contains(&file.session_id)
                    && admitted.get(file.relative_path.as_str()) == Some(&file.session_id.as_str())
            })
            .cloned()
            .collect();
        Ok(AdmissionCheck {
            files,
            excluded_sessions: excluded,
            requires_admission,
        })
    }
}
