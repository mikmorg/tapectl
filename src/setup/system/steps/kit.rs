//! Step 9 of 13, `kit`: Heir Kit.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: `key escrow-kit` into `/var/cache/tapectl/heir-kit` as the service
//! > user, readable by `tapectl-ops`; the kit carries the running static
//! > program; prints what to print and seal
//! >
//! > Done when: a kit of this version exists
//! >
//! > Was: 9
//!
//! The kit is looked for in the folder the answers name (`Resolved::kit_out`),
//! by `setup-service probe-kit DIR`: `ArchiveState::heir_kit` knows the
//! default folder alone.
//!
//! Not built yet: a run stops here.

use super::{Cx, Step, StepError, StepState};

/// Step 9, `kit`.
pub struct Kit;

impl Step for Kit {
    fn name(&self) -> &'static str {
        "kit"
    }

    fn state(&self, _cx: &mut Cx) -> Result<StepState, StepError> {
        Ok(StepState::not_built())
    }

    fn run(&self, _cx: &mut Cx) -> Result<(), StepError> {
        Err(StepError::NotBuilt { step: self.name() })
    }
}
