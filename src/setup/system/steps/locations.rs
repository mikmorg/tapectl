//! Step 7 of 13, `locations`: locations.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: the places (default `home`, `offsite`), and `defaults.copies_at`
//! > armed when this run added them and config names none
//! >
//! > Done when: two exist
//! >
//! > Was: 10
//!
//! Not built yet: a run stops here.

use super::{Cx, Step, StepError, StepState};

/// Step 7, `locations`.
pub struct Locations;

impl Step for Locations {
    fn name(&self) -> &'static str {
        "locations"
    }

    fn state(&self, _cx: &mut Cx) -> Result<StepState, StepError> {
        Ok(StepState::not_built())
    }

    fn run(&self, _cx: &mut Cx) -> Result<(), StepError> {
        Err(StepError::NotBuilt { step: self.name() })
    }
}
