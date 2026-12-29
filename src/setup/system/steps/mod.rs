//! The thirteen steps of `setup --system`, one file each
//! (`docs/design/v2.6-install-plan.md` 5.2).
//!
//! **Side: the operator's process.** A step reaches the machine through
//! [`super::host::Host`] and knows the archive through
//! [`super::state::ArchiveState`], and by nothing else.

pub mod check;
pub mod drive;
pub mod host;
pub mod host_values;
pub mod keys;
pub mod kit;
pub mod locations;
pub mod next;
pub mod places;
pub mod rehearsal;
pub mod tenants;
pub mod timers;
pub mod tools;

pub use super::{Cx, Step, StepError, StepState};

/// The thirteen steps, in the order they run. Their names are what
/// `--through` takes.
pub fn all() -> Vec<Box<dyn Step>> {
    vec![
        Box::new(host::HostStep),
        Box::new(tools::Tools),
        Box::new(places::Places),
        Box::new(drive::Drive),
        Box::new(keys::Keys),
        Box::new(host_values::HostValues),
        Box::new(locations::Locations),
        Box::new(tenants::Tenants),
        Box::new(kit::Kit),
        Box::new(timers::Timers),
        Box::new(check::Check),
        Box::new(rehearsal::Rehearsal),
        Box::new(next::Next),
    ]
}
