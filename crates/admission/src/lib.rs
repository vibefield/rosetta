//! Optional process-local admission for storage writers. Only the supervised
//! binary installs a provider. Libraries have no knowledge of a vault path,
//! a transport, enrollment or the supervisor's authority.
//!
//! @atlas layer kernels · domain ledger
use std::io;
use std::sync::{Arc, OnceLock};

/// Ownership pins the reserved capacity through the actual write. Clones
/// sharing one allocation window must all be dropped before it can retire.
pub type Permit = Arc<dyn Send + Sync>;
type Provider = Box<dyn Fn(u64) -> io::Result<Permit> + Send + Sync>;
static PROVIDER: OnceLock<Provider> = OnceLock::new();

pub fn install(provider: Provider) -> io::Result<()> {
    PROVIDER
        .set(provider)
        .map_err(|_| io::Error::other("storage admission already configured"))
}

pub fn managed() -> bool {
    PROVIDER.get().is_some()
}

/// The caller must hold this value until all overlapping growth covered by
/// this request is on the filesystem or the operation has been cancelled.
#[must_use = "retain the permit while writing"]
pub fn reserve(peak: u64) -> io::Result<Option<Permit>> {
    PROVIDER.get().map(|admit| admit(peak)).transpose()
}
