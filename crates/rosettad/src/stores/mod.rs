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
// The split, a stub yet, reads the rest of these paths.
#[allow(dead_code)]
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
