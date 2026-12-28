//! Step 6 of 13, `host-values`: host values.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: `staging.jobs`, `defaults.verify_interval_days`,
//! > `host_check.contender_processes`, `tar.binary`, the priority values, the
//! > backup keep count (the ping URLs stay a person's own drop-ins, item 250)
//! >
//! > Done when: set as asked
//! >
//! > Was: 7
//!
//! Not built yet: a run stops here.

use super::{Cx, Step, StepError, StepState};

/// Step 6, `host-values`.
pub struct HostValues;

impl Step for HostValues {
    fn name(&self) -> &'static str {
        "host-values"
    }

    fn state(&self, _cx: &mut Cx) -> Result<StepState, StepError> {
        Ok(StepState::not_built())
    }

    fn run(&self, _cx: &mut Cx) -> Result<(), StepError> {
        Err(StepError::NotBuilt { step: self.name() })
    }
}
