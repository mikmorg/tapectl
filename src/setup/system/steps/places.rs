//! Step 3 of 13, `places`: places.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: asks the state, logs, staging and backup folders (defaults of 3.2).
//! > For each: a folder whose **parent** is missing is refused as an unmounted
//! > filesystem; a missing last component is made, the service user's, 0700
//! > (logs 2750 with the group); an existing folder of another owner or mode is
//! > refused, never changed in silence (R2 2.3); each ancestor the service user
//! > cannot traverse gets `u:tapectl:x` after one yes. Refuses a backup folder
//! > inside the state folder; one on the state folder's filesystem is warned
//! > about and asked once, as `setup` does today (a one-disk host has no other).
//! > The staging default is `<state>/staging`, with how much room a unit needs
//! > said. Writes `[paths]`, `[staging] directory` and `[ops] group` into
//! > `/etc/tapectl/config.toml`, the drop-ins and `/etc/default/tapectl`
//! >
//! > Done when: config.toml names them and they pass the same checks
//! >
//! > Was: 5, 7, 14, home2-prep 3 to 5
//!
//! Not built yet: a run stops here.

use super::{Cx, Step, StepError, StepState};

/// Step 3, `places`.
pub struct Places;

impl Step for Places {
    fn name(&self) -> &'static str {
        "places"
    }

    fn state(&self, _cx: &mut Cx) -> Result<StepState, StepError> {
        Ok(StepState::not_built())
    }

    fn run(&self, _cx: &mut Cx) -> Result<(), StepError> {
        Err(StepError::NotBuilt { step: self.name() })
    }
}
