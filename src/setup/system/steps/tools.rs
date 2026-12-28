//! Step 2 of 13, `tools`: tools.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: the tar floor and the ACL proof (4.3); `age` at the pin in
//! > `/usr/lib/tapectl`; `sg_raw`, `sg_read_attr`, `mt`, `setfacl` on the
//! > service user's PATH
//! >
//! > Done when: all pass (always checked)
//! >
//! > Was: 2
//!
//! Not built yet: a run stops here.

use super::{Cx, Step, StepError, StepState};

/// Step 2, `tools`.
pub struct Tools;

impl Step for Tools {
    fn name(&self) -> &'static str {
        "tools"
    }

    fn state(&self, _cx: &mut Cx) -> Result<StepState, StepError> {
        Ok(StepState::not_built())
    }

    fn run(&self, _cx: &mut Cx) -> Result<(), StepError> {
        Err(StepError::NotBuilt { step: self.name() })
    }
}
