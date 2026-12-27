//! The enrollment record in format 2: stores of sources with filters.
//!
//! ```text
//! Record = { "format": 2, "stores": Store[], "delete"?: StoreName[] }
//! Store  = { "name": StoreName, "sources": Source[] }
//! Source = { "kind", "root"?, "label"?, "include"?: Filter | null, "exclude"?: Filter }
//! Filter = { "projects"?: string[], "sessions"?: string[] }
//! StoreName matches ^[a-z0-9][a-z0-9-]{0,62}$
//! ```
//!
//! Unknown fields are ignored at every level. Order is precedence: a session
//! belongs to the first store with a source over its runtime that selects it
//! ([`Record::selections`]; the model is `rosetta_pipeline`'s selection).
//! `include` absent or `null` takes in the whole root; present, exactly its
//! lists, so `{}` takes in nothing. A source with no `root` stands at its
//! kind's own root, and its runtime id is the one discovery mints from the
//! layout's `~` form, so ids equal format 1's.
//!
//! Every refusal is one line in format 1's form, `--enroll <path>: <where>:
//! <reason>`, `<where>` being `store "<name>"`, `store "<name>" source #<n>
//! (kind "<kind>", root "<root>")` (`<n>` from 1; `<root>` the kind's `~` form
//! when `root` is absent, empty when the kind is unknown) or `delete #<n>
//! ("<name>")`. A refusal of the whole record has no `<where>`. A root that
//! does not exist, or is not a directory, is not refused: its source reads
//! missing and [`Record::warnings`] says so, in a line that begins
//! `warning: `, never `--enroll`, so a host that takes every line beginning
//! `--enroll` for a refusal never takes a warning for one.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rosetta_adapter_support::AgentAdapter;
use rosetta_core::ids;
use rosetta_pipeline::{
    CwdExclusions, EffectiveSelection, FilterSet, Selections, SourceFilters, expand_data_root,
};
use serde::Deserialize;

use super::paths::{HOME, is_store_name};
use crate::enroll::{
    ENROLLMENT_FORMAT, ENROLLMENT_FORMAT_2, Enrollment, enrollment_format, unsupported_format,
};

/// At most this many entries in one `sessions` list.
pub(crate) const MAX_SESSIONS: usize = 100_000;
/// At most this many entries in one `projects` list.
pub(crate) const MAX_PROJECTS: usize = 4_096;
/// A session id is 1 to this many bytes, with no `/` and no NUL.
pub(crate) const MAX_SESSION_ID_BYTES: usize = 256;

const STORE_NAME_GRAMMAR: &str = "a store name matches ^[a-z0-9][a-z0-9-]{0,62}$";

/// The record, parsed and checked: what every store's engine is built from.
#[derive(Debug, Clone)]
pub(crate) struct Record {
    pub path: PathBuf,
    /// 1 or 2, as the file says.
    pub format: u32,
    /// In precedence order. Format 1 is one store, `_home`.
    pub stores: Vec<StoreSpec>,
    /// Store names whose folders are removed; never a name in `stores`.
    pub delete: Vec<String>,
    /// One line each, for the caller to print; parsing prints nothing.
    pub warnings: Vec<String>,
    /// A format-1 record's own reading, which its engine keeps running as
    /// before (with no selections). `None` for format 2.
    pub format1: Option<Enrollment>,
}

/// One store: a name, and the sources its engine reads.
#[derive(Debug, Clone)]
pub(crate) struct StoreSpec {
    pub name: String,
    pub sources: Vec<SourceSpec>,
}

/// One source: an agent kind over a root, with its filters.
#[derive(Clone)]
pub(crate) struct SourceSpec {
    pub adapter: &'static dyn AgentAdapter,
    /// The root as the record spells it; `None` for the kind's own root.
    pub root: Option<String>,
    /// The directory walked: the root, or the kind's own root over the home.
    pub walk_root: PathBuf,
    /// `runtime_id(kind, root as spelled)`, or of the layout's `~` form when
    /// `root` is absent: the id a whole read of that root gives.
    pub runtime_id: String,
    pub label: Option<String>,
    pub filters: SourceFilters,
    /// The root did not exist, or was not a directory, when the record was
    /// read. Only a spelled root can be missing.
    pub missing: bool,
}

impl std::fmt::Debug for SourceSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceSpec")
            .field("kind", &self.adapter.kind())
            .field("root", &self.root)
            .field("walk_root", &self.walk_root)
            .field("runtime_id", &self.runtime_id)
            .field("label", &self.label)
            .field("filters", &self.filters)
            .field("missing", &self.missing)
            .finish()
    }
}

impl SourceSpec {
    /// A source at its kind's own root, read as a discovered runtime is.
    fn own(
        adapter: &'static dyn AgentAdapter,
        home: &Path,
        label: Option<String>,
        filters: SourceFilters,
    ) -> Self {
        let data_root = &adapter.layout().data_root;
        Self {
            adapter,
            root: None,
            walk_root: expand_data_root(data_root, home),
            runtime_id: ids::runtime_id(adapter.kind(), data_root),
            label,
            filters,
            missing: false,
        }
    }

    pub fn kind(&self) -> &'static str {
        self.adapter.kind()
    }
}

impl Record {
    /// Parse and check a format-2 record. A format-1 text is read as
    /// `stores::parse` reads it, through [`Record::from_format1`]; every
    /// other format is refused.
    pub fn parse(
        text: &str,
        path: &Path,
        registry: &[&'static dyn AgentAdapter],
        home: &Path,
    ) -> Result<Self, String> {
        Self::parse_with_probes(text, path, registry, home, true)
    }

    /// A verification never follows a restored source path to inspect it.
    pub(crate) fn parse_with_probes(
        text: &str,
        path: &Path,
        registry: &[&'static dyn AgentAdapter],
        home: &Path,
        probe: bool,
    ) -> Result<Self, String> {
        let format = enrollment_format(text, path)?;
        if format == ENROLLMENT_FORMAT {
            return Enrollment::parse_with_probes(text, path, registry, home, probe)
                .map(|enrollment| Self::from_format1(enrollment, registry, home));
        }
        if format != ENROLLMENT_FORMAT_2 {
            return Err(unsupported_format(path, format));
        }
        let file: RecordFile = serde_json::from_str(text).map_err(|error| {
            format!(
                "--enroll {}: not a valid enrollment file: {error}",
                path.display()
            )
        })?;
        let mut parse = Parse {
            probe,
            path,
            registry,
            home,
            stores: Vec::with_capacity(file.stores.len()),
            warnings: Vec::new(),
        };
        parse.record(&file)?;
        let RecordFile { stores, delete, .. } = file;
        for store in stores {
            parse.store(store)?;
        }
        Ok(Self {
            path: path.to_path_buf(),
            format,
            stores: parse.stores,
            delete,
            warnings: parse.warnings,
            format1: None,
        })
    }

    /// A format-1 record as one store, `_home`: each enabled kind that is
    /// registered (its own root, in registry order), then each `runtimes[]`
    /// entry (its root and label), every source leaving out `exclude_cwds`
    /// and taking in its whole root. The ids are the ones `resolve_targets`
    /// gives for the same file and home.
    pub fn from_format1(
        enrollment: Enrollment,
        registry: &[&'static dyn AgentAdapter],
        home: &Path,
    ) -> Self {
        let filters = SourceFilters {
            include: None,
            exclude: FilterSet {
                projects: enrollment.exclude_cwds.clone(),
                sessions: BTreeSet::new(),
            },
        };
        let mut sources: Vec<SourceSpec> = registry
            .iter()
            .copied()
            .filter(|adapter| {
                enrollment
                    .enabled_kinds
                    .iter()
                    .any(|kind| kind == adapter.kind())
            })
            .map(|adapter| SourceSpec::own(adapter, home, None, filters.clone()))
            .collect();
        sources.extend(enrollment.runtimes.iter().map(|enrolled| SourceSpec {
            adapter: enrolled.adapter,
            root: Some(enrolled.runtime.data_root.clone()),
            walk_root: enrolled.root.clone(),
            runtime_id: enrolled.runtime.id.clone(),
            label: enrolled.label.clone(),
            filters: filters.clone(),
            missing: false,
        }));
        Self {
            path: enrollment.path.clone(),
            format: ENROLLMENT_FORMAT,
            stores: vec![StoreSpec {
                name: HOME.to_owned(),
                sources,
            }],
            delete: Vec::new(),
            warnings: Vec::new(),
            format1: Some(enrollment),
        }
    }

    pub fn store(&self, name: &str) -> Option<&StoreSpec> {
        self.stores.iter().find(|store| store.name == name)
    }

    /// What the engine of store `store` reads, by runtime id: each of its
    /// sources' own filters, shadowed by every source over the same runtime
    /// in an EARLIER store, and read whole when any source of the record over
    /// that runtime takes in its whole root. Empty for a store the record
    /// does not name. Pure: no IO.
    pub fn selections(&self, store: &str) -> Selections {
        let Some(at) = self.stores.iter().position(|named| named.name == store) else {
            return Selections::default();
        };
        let every = || self.stores.iter().flat_map(|named| &named.sources);
        self.stores[at]
            .sources
            .iter()
            .map(|source| {
                let shadowed_by = self.stores[..at]
                    .iter()
                    .flat_map(|earlier| &earlier.sources)
                    .filter(|earlier| earlier.runtime_id == source.runtime_id)
                    .map(|earlier| earlier.filters.clone())
                    .collect();
                let root_read_whole = every().any(|other| {
                    other.runtime_id == source.runtime_id && other.filters.include.is_none()
                });
                let selection = EffectiveSelection {
                    own: source.filters.clone(),
                    shadowed_by,
                    root_read_whole,
                };
                (source.runtime_id.clone(), Arc::new(selection))
            })
            .collect()
    }
}

/// The checks of one record, in order: the format-1 keys, store names
/// (reserved before grammar), duplicates, `delete` (grammar, then names in
/// both), then each source in order (kind, the root's form, the kind's own
/// root, shared, nesting) with its filters.
struct Parse<'a> {
    probe: bool,
    path: &'a Path,
    registry: &'a [&'static dyn AgentAdapter],
    home: &'a Path,
    stores: Vec<StoreSpec>,
    warnings: Vec<String>,
}

impl Parse<'_> {
    fn refusal(&self, place: &str, reason: &str) -> String {
        format!("--enroll {}: {place}: {reason}", self.path.display())
    }

    /// Every check that needs no source.
    fn record(&self, file: &RecordFile) -> Result<(), String> {
        if file.enabled_kinds.0 || file.runtimes.0 || file.exclude_cwds.0 {
            return Err(format!(
                "--enroll {}: enabled_kinds, runtimes and exclude_cwds are format 1's",
                self.path.display()
            ));
        }
        for store in &file.stores {
            if store.name.starts_with('_') {
                return Err(self.refusal(
                    &store_place(&store.name),
                    "names beginning \"_\" are rosetta's own",
                ));
            }
            if !is_store_name(&store.name) {
                return Err(self.refusal(&store_place(&store.name), STORE_NAME_GRAMMAR));
            }
        }
        for (index, store) in file.stores.iter().enumerate() {
            if let Some(earlier) = file.stores[..index]
                .iter()
                .position(|earlier| earlier.name == store.name)
            {
                return Err(self.refusal(
                    &store_place(&store.name),
                    &format!("duplicates store #{}", earlier + 1),
                ));
            }
        }
        for (index, name) in file.delete.iter().enumerate() {
            if !is_store_name(name) {
                return Err(self.refusal(
                    &format!("delete #{} ({name:?})", index + 1),
                    STORE_NAME_GRAMMAR,
                ));
            }
        }
        if let Some(store) = file
            .stores
            .iter()
            .find(|store| file.delete.contains(&store.name))
        {
            return Err(self.refusal(&store_place(&store.name), "is also named in delete"));
        }
        Ok(())
    }

    fn store(&mut self, file: StoreFile) -> Result<(), String> {
        let mut sources: Vec<SourceSpec> = Vec::with_capacity(file.sources.len());
        for (index, source) in file.sources.into_iter().enumerate() {
            let (source, warning) = self.source(&file.name, index + 1, &sources, source)?;
            self.warnings.extend(warning);
            sources.push(source);
        }
        self.stores.push(StoreSpec {
            name: file.name,
            sources,
        });
        Ok(())
    }

    /// One source, checked against the sources before it: `here` are the
    /// earlier sources of its own store, `self.stores` the earlier stores.
    fn source(
        &self,
        store: &str,
        number: usize,
        here: &[SourceSpec],
        file: SourceFile,
    ) -> Result<(SourceSpec, Option<String>), String> {
        let adapter = self
            .registry
            .iter()
            .copied()
            .find(|adapter| adapter.kind() == file.kind);
        let data_root = adapter.map(|adapter| adapter.layout().data_root.as_str());
        let shown = file.root.as_deref().or(data_root).unwrap_or("");
        let place = format!(
            "store {store:?} source #{number} (kind {:?}, root {shown:?})",
            file.kind
        );
        let refuse = |reason: &str| self.refusal(&place, reason);
        let (Some(adapter), Some(data_root)) = (adapter, data_root) else {
            return Err(refuse("unknown agent kind"));
        };
        // A NUL cannot name a directory: refused as a relative root is.
        if let Some(root) = &file.root
            && (root.is_empty()
                || root.starts_with('~')
                || root.contains('\0')
                || !Path::new(root).is_absolute())
        {
            return Err(refuse(
                "root must be an absolute path (`~` forms are refused)",
            ));
        }
        let own = expand_data_root(data_root, self.home);
        if file
            .root
            .as_deref()
            .is_some_and(|root| nests(Path::new(root), &own))
        {
            return Err(refuse(
                "is the kind's own root or inside it; leave `root` out",
            ));
        }
        let same =
            |earlier: &SourceSpec| earlier.kind() == adapter.kind() && earlier.root == file.root;
        if let Some(earlier) = here.iter().position(same) {
            return Err(refuse(&format!(
                "shares its kind and root with source #{}",
                earlier + 1
            )));
        }
        // Compared lexically, on component boundaries (`nests`). One
        // (kind, root) spelled the same in two stores is one runtime, and
        // allowed; any other two roots that are one path or nest (two
        // spellings of one path, two kinds over one root) would be walked by
        // two runtimes.
        let walk_root = file.root.as_deref().map_or(own, PathBuf::from);
        let nested = |name: &str, index: usize, earlier: &SourceSpec| {
            (!same(earlier) && nests(&walk_root, &earlier.walk_root)).then(|| {
                format!(
                    "is nested with store {name:?} source #{}; one root is walked by one source",
                    index + 1
                )
            })
        };
        for earlier_store in &self.stores {
            for (index, earlier) in earlier_store.sources.iter().enumerate() {
                if let Some(reason) = nested(&earlier_store.name, index, earlier) {
                    return Err(refuse(&reason));
                }
            }
        }
        for (index, earlier) in here.iter().enumerate() {
            if let Some(reason) = nested(store, index, earlier) {
                return Err(refuse(&reason));
            }
        }

        let include = file
            .include
            .map(|include| filter_set(include, "include"))
            .transpose()
            .map_err(|reason| refuse(&reason))?;
        let exclude = filter_set(file.exclude, "exclude").map_err(|reason| refuse(&reason))?;

        // A missing root is read as one that is empty for now: format 1
        // refused it, but a host cannot see this disk when it writes the
        // record, and both must refuse the same records.
        let state =
            file.root.as_ref().filter(|_| self.probe).and_then(|_| {
                match std::fs::metadata(&walk_root) {
                    Ok(_) if rosetta_capture::is_absent(&walk_root) => {
                        Some("root does not exist yet")
                    }
                    Ok(metadata) if metadata.is_dir() => None,
                    Ok(_) => Some("root is not a directory"),
                    Err(_) => Some("root does not exist yet"),
                }
            });
        let warning = state.map(|state| {
            format!(
                "warning: --enroll {}: {place}: {state}; its source reads missing",
                self.path.display()
            )
        });
        let runtime_id = ids::runtime_id(adapter.kind(), file.root.as_deref().unwrap_or(data_root));
        let source = SourceSpec {
            adapter,
            root: file.root,
            walk_root,
            runtime_id,
            label: file.label,
            filters: SourceFilters { include, exclude },
            missing: state.is_some(),
        };
        Ok((source, warning))
    }
}

/// `store "<name>"`.
fn store_place(name: &str) -> String {
    format!("store {name:?}")
}

/// One path is the other, or lies inside it, on component boundaries,
/// compared in [`ids::normalize_root`]'s form: `.` and repeated separators
/// dropped, and `..` resolved against the component before it, lexically (no
/// symbolic link is resolved and nothing is read from the disk). So
/// `/a/x/../r` is `/a/r` spelled again, and `/a/r/../s` is its sibling. Only
/// the comparison is normalised: a root keeps its spelling for its runtime id
/// and for what is walked.
fn nests(a: &Path, b: &Path) -> bool {
    let a = PathBuf::from(ids::normalize_root(&a.to_string_lossy()));
    let b = PathBuf::from(ids::normalize_root(&b.to_string_lossy()));
    a.starts_with(&b) || b.starts_with(&a)
}

/// One filter, checked against the record's bounds: `clause` is `include` or
/// `exclude`. Projects are normalised as `exclude_cwds` is.
fn filter_set(filter: FilterFile, clause: &str) -> Result<FilterSet, String> {
    if filter.projects.len() > MAX_PROJECTS {
        return Err(format!(
            "{clause}.projects: {} projects in one list; at most {MAX_PROJECTS}",
            filter.projects.len()
        ));
    }
    if let Some(index) = filter
        .projects
        .iter()
        .position(|project| !CwdExclusions::valid_project(project))
    {
        return Err(format!(
            "{clause}.projects[{index}]: a project is an absolute path"
        ));
    }
    // Its own refusal names format 1's key; every entry is absolute here.
    let projects = CwdExclusions::new(filter.projects)
        .map_err(|_| format!("{clause}.projects: a project is an absolute path"))?;
    if filter.sessions.len() > MAX_SESSIONS {
        return Err(format!(
            "{clause}.sessions: {} session ids in one list; at most {MAX_SESSIONS}",
            filter.sessions.len()
        ));
    }
    if let Some(index) = filter.sessions.iter().position(|id| !is_session_id(id)) {
        return Err(format!(
            "{clause}.sessions[{index}]: a session id is 1 to {MAX_SESSION_ID_BYTES} bytes with no \"/\" and no NUL"
        ));
    }
    Ok(FilterSet {
        projects,
        sessions: filter.sessions.into_iter().collect(),
    })
}

fn is_session_id(id: &str) -> bool {
    (1..=MAX_SESSION_ID_BYTES).contains(&id.len()) && !id.contains(['/', '\0'])
}

#[derive(Deserialize)]
struct RecordFile {
    stores: Vec<StoreFile>,
    #[serde(default)]
    delete: Vec<String>,
    // Format 1's keys, refused here whatever they hold.
    #[serde(default)]
    enabled_kinds: Present,
    #[serde(default)]
    runtimes: Present,
    #[serde(default)]
    exclude_cwds: Present,
}

#[derive(Deserialize)]
struct StoreFile {
    name: String,
    sources: Vec<SourceFile>,
}

#[derive(Deserialize)]
struct SourceFile {
    kind: String,
    #[serde(default)]
    root: Option<String>,
    #[serde(default)]
    label: Option<String>,
    /// Absent and `null` are both `None`: the whole root. `{}` is an empty
    /// filter, which takes in nothing.
    #[serde(default)]
    include: Option<FilterFile>,
    #[serde(default)]
    exclude: FilterFile,
}

#[derive(Default, Deserialize)]
struct FilterFile {
    #[serde(default)]
    projects: Vec<String>,
    #[serde(default)]
    sessions: Vec<String>,
}

/// Whether a key is present, whatever its value (`null` included).
#[derive(Default)]
struct Present(bool);

impl<'de> Deserialize<'de> for Present {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        serde::de::IgnoredAny::deserialize(deserializer).map(|_| Self(true))
    }
}

#[cfg(test)]
#[path = "spec_tests.rs"]
mod tests;
