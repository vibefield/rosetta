//! Stores: one daemon serving several named sets of sources, each in a folder
//! of its own.
//!
//! The enrollment record names them. Format 1 (`enroll.rs`) is one store,
//! `_home`, at today's paths. Format 2 (`spec.rs`) is a list of stores in
//! precedence order, each a named list of sources, each source an agent kind
//! and a root with filters by project and by session, and a list of store
//! names whose folders are removed. [`load`] reads either into one
//! [`Record`]; `paths.rs` says where each store lives.

pub(crate) mod delete;
pub(crate) mod engine;
pub(crate) mod paths;
pub(crate) mod rebuild;
pub(crate) mod reload;
pub(crate) mod reselect;
pub(crate) mod selection_impl;
pub(crate) mod set;
pub(crate) mod sources;
pub(crate) mod spec;
pub(crate) mod split;

use std::path::Path;

use rosetta_adapter_support::AgentAdapter;

use crate::enroll::{
    ENROLLMENT_FORMAT, ENROLLMENT_FORMAT_2, Enrollment, enrollment_format, unsupported_format,
};
pub(crate) use spec::Record;

#[cfg(test)]
fn fixture_root(root: &str) -> String {
    if cfg!(windows) && root.starts_with('/') {
        format!("V:{root}")
    } else {
        root.to_owned()
    }
}

/// Give only local source roots a drive on Windows. The shared enrollment
/// fixtures also contain historical project paths and invalid relative roots.
#[cfg(test)]
fn fixture_record(mut record: serde_json::Value) -> String {
    if let Some(stores) = record["stores"].as_array_mut() {
        for store in stores {
            if let Some(sources) = store["sources"].as_array_mut() {
                for source in sources {
                    if let Some(root) = source["root"].as_str() {
                        source["root"] = fixture_root(root).into();
                    }
                }
            }
        }
    }
    record.to_string()
}

/// Read the record at `path`, in either format. A format-1 record is one
/// store, `_home`, and keeps its [`Enrollment`] in [`Record::format1`].
pub(crate) fn load(
    path: &Path,
    registry: &[&'static dyn AgentAdapter],
    home: &Path,
) -> Result<Record, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("reading --enroll {}: {error}", path.display()))?;
    parse(&text, path, registry, home)
}

/// [`load`] on text already read: the record's `format` decides its parser.
pub(crate) fn parse(
    text: &str,
    path: &Path,
    registry: &[&'static dyn AgentAdapter],
    home: &Path,
) -> Result<Record, String> {
    match enrollment_format(text, path)? {
        ENROLLMENT_FORMAT => Enrollment::parse(text, path, registry, home)
            .map(|enrollment| Record::from_format1(enrollment, registry, home)),
        ENROLLMENT_FORMAT_2 => Record::parse(text, path, registry, home),
        other => Err(unsupported_format(path, other)),
    }
}
