//! rosetta-adapter-grok — the Layer-2 PARSER for Grok Build, designed against
//! the common interface with the Layer-1 canonical ground truth
//! (`groundtruth/grok/groundtruth.json`) as its specification.
//!
//! @atlas layer agents · domain normalize

pub mod adapter;
mod images;
mod names;
pub mod normalize;
pub mod raw;
pub mod spec;
pub mod time;
pub mod tool;
mod usage;

pub use adapter::GrokAdapter;
