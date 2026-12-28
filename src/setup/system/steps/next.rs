//! Step 13 of 13, `next`: next.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: prints the first tape's commands for this host, and "copy the private
//! > keys off this machine"
//! >
//! > Done when: never
//! >
//! > Was: 14
//!
//! Not built yet: a run stops here.

use super::{Cx, Step, StepError, StepState};

/// Step 13, `next`.
pub struct Next;

impl Step for Next {
    fn name(&self) -> &'static str {
        "next"
    }

    fn state(&self, _cx: &mut Cx) -> Result<StepState, StepError> {
        Ok(StepState::not_built())
    }

    fn run(&self, _cx: &mut Cx) -> Result<(), StepError> {
        Err(StepError::NotBuilt { step: self.name() })
    }
}
