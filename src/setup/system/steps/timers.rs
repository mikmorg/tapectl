//! Step 10 of 13, `timers`: timers.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: enables and starts the three timers; says what each does and when
//! >
//! > Done when: enabled
//! >
//! > Was: 14
//!
//! Not built yet: a run stops here.

use super::{Cx, Step, StepError, StepState};

/// Step 10, `timers`.
pub struct Timers;

impl Step for Timers {
    fn name(&self) -> &'static str {
        "timers"
    }

    fn state(&self, _cx: &mut Cx) -> Result<StepState, StepError> {
        Ok(StepState::not_built())
    }

    fn run(&self, _cx: &mut Cx) -> Result<(), StepError> {
        Err(StepError::NotBuilt { step: self.name() })
    }
}
