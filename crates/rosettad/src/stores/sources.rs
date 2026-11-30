//! Where an engine's runtimes come from: discovery and an enrollment file for
//! the home store, or a store's own sources in a record of stores.

use std::path::Path;

use rosetta_adapter_support::AgentAdapter;
use rosetta_pipeline::{CensusRoot, IngestOptions, Instrument, discover_roots};
use rosetta_server::RuntimeProvenance;

use crate::enroll::{Enrollment, RuntimeTarget, resolve_targets};
use crate::stores::spec::SourceSpec;

/// What an engine walks to find its runtimes, at its start and again at each
/// resume of a fresh build.
#[derive(Clone, Copy)]
pub(crate) enum Census<'a> {
    /// The home store: one discovered runtime per selected adapter, then the
    /// file's enrolled roots (`enroll::resolve_targets`).
    Discover {
        adapters: &'a [&'static dyn AgentAdapter],
        enrollment: Option<&'a Enrollment>,
    },
    /// A store of a record: one runtime per source the record gives it.
    Sources(&'a [SourceSpec]),
}

impl Census<'_> {
    pub(crate) fn targets(
        self,
        home: &Path,
        opts: &IngestOptions,
        instrument: &Instrument,
    ) -> Result<Vec<RuntimeTarget>, String> {
        match self {
            Census::Discover {
                adapters,
                enrollment,
            } => resolve_targets(adapters, home, enrollment, opts, instrument),
            Census::Sources(sources) => source_targets(sources, opts, instrument),
        }
    }

    /// The adapters this engine's runtimes use, each once, in order.
    pub(crate) fn adapters(self) -> Vec<&'static dyn AgentAdapter> {
        match self {
            Census::Discover { adapters, .. } => adapters.to_vec(),
            Census::Sources(sources) => {
                let mut adapters: Vec<&'static dyn AgentAdapter> = Vec::new();
                for source in sources {
                    if !adapters.iter().any(|known| known.kind() == source.kind()) {
                        adapters.push(source.adapter);
                    }
                }
                adapters
            }
        }
    }
}

/// One runtime per source that is there, in the record's order, each with
/// the census of its own walked root. A source with no `root` stands at its
/// kind's own root and is `Discovered`, so its id and its name are the ones a
/// daemon of one store gives that root; one with a `root` is `Enrolled`. A
/// source the record marks missing is not read and has no runtime.
fn source_targets(
    sources: &[SourceSpec],
    opts: &IngestOptions,
    instrument: &Instrument,
) -> Result<Vec<RuntimeTarget>, String> {
    let present: Vec<&SourceSpec> = sources.iter().filter(|source| !source.missing).collect();
    let roots: Vec<CensusRoot<'_>> = present
        .iter()
        .map(|source| CensusRoot {
            adapter: source.adapter,
            data_root: source
                .root
                .as_deref()
                .unwrap_or(&source.adapter.layout().data_root),
            root: &source.walk_root,
        })
        .collect();
    let censuses = discover_roots(&roots, opts, instrument).map_err(|error| error.to_string())?;
    Ok(present
        .into_iter()
        .zip(censuses)
        .map(|(source, census)| {
            debug_assert_eq!(census.runtime.id, source.runtime_id);
            RuntimeTarget {
                adapter: source.adapter,
                runtime: census.runtime.clone(),
                root: census.root.clone(),
                label: source.label.clone(),
                provenance: if source.root.is_some() {
                    RuntimeProvenance::Enrolled
                } else {
                    RuntimeProvenance::Discovered
                },
                census,
            }
        })
        .collect())
}
