//! Step 11 of 13, `check`: check.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: `config check`, `db fsck`, `status` as a member of `tapectl-ops`
//! > would run it
//! >
//! > Done when: never
//! >
//! > Was: 7
//!
//! Not built yet: a run stops here.

use super::{Cx, Step, StepError, StepState};

/// Step 11, `check`.
pub struct Check;

impl Step for Check {
    fn name(&self) -> &'static str {
        "check"
    }

    fn state(&self, _cx: &mut Cx) -> Result<StepState, StepError> {
        Ok(StepState::not_built())
    }

    fn run(&self, _cx: &mut Cx) -> Result<(), StepError> {
        Err(StepError::NotBuilt { step: self.name() })
    }
}
