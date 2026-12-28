//! Step 4 of 13, `drive`: drive.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: the by-id node (mhvtl nodes left out of the default, R1 step 6), the
//! > service user added to the node's group and proven able to open it, `drive
//! > add` with the generation from the model, `post_warning_bytes` when given
//! > (never replacing a value the drive has)
//! >
//! > Done when: config has a backend
//! >
//! > Was: 6, 8
//!
//! Not built yet: a run stops here.

use super::{Cx, Step, StepError, StepState};

/// Step 4, `drive`.
pub struct Drive;

impl Step for Drive {
    fn name(&self) -> &'static str {
        "drive"
    }

    fn state(&self, _cx: &mut Cx) -> Result<StepState, StepError> {
        Ok(StepState::not_built())
    }

    fn run(&self, _cx: &mut Cx) -> Result<(), StepError> {
        Err(StepError::NotBuilt { step: self.name() })
    }
}
