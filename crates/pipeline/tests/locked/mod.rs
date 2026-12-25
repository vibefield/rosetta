//! What a file made unreadable proves in a test: a pass that opened it.

use rosetta_pipeline::{Instrument, Metric, PipelineError};

/// A pass counts a file it could not read and goes on with the rest. The
/// passes of a "never opened" proof fail on it instead: the whole read that
/// is the proof's control, and the pass that must not have opened the file.
pub fn none_met(instrument: &Instrument) -> Result<(), PipelineError> {
    let counted = instrument.snapshot();
    match counted.get(Metric::FilesUnreadable) + counted.get(Metric::SourcesUnreadable) {
        0 => Ok(()),
        met => Err(PipelineError::Config(format!(
            "{met} files could not be read"
        ))),
    }
}
