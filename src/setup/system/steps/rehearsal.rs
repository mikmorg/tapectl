//! Step 12 of 13, `rehearsal`: rehearsal.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: offers `tapectl rehearse` (section 8); under `--yes` it is run only
//! > with `--rehearse-serial`; skipped it is named as owed by `status`
//! >
//! > Done when: a green record for this build
//! >
//! > Was: 12
//!
//! Not built yet: a run stops here.

use super::{Cx, Step, StepError, StepState};

/// Step 12, `rehearsal`.
pub struct Rehearsal;

impl Step for Rehearsal {
    fn name(&self) -> &'static str {
        "rehearsal"
    }

    fn state(&self, _cx: &mut Cx) -> Result<StepState, StepError> {
        Ok(StepState::not_built())
    }

    fn run(&self, _cx: &mut Cx) -> Result<(), StepError> {
        Err(StepError::NotBuilt { step: self.name() })
    }
}
