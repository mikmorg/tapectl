//! Step 5 of 13, `keys`: keys.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: `init` as the service user: operator name, the escrow question as
//! > `setup` has it today (`ask_escrow`): adopted (`--escrow-public-key`),
//! > minted (asked; under `--yes` only with `--mint-escrow`), or none
//! > (`--no-escrow`). Under `--yes` it behaves as `first-run.sh --auto` did (R1
//! > step 7). The secret goes to the terminal alone. **Before it prints, the
//! > mark `<state>/escrow-not-confirmed` is written; setup waits for the word
//! > `written`; the mark is removed.** A run that died in between is asked again
//! > by the next `setup` and named by `status`
//! >
//! > Done when: an operator tenant and an escrow key exist, and no mark
//! >
//! > Was: 7
//!
//! Not built yet: a run stops here.

use super::{Cx, Step, StepError, StepState};
use crate::setup::system::SetupError;

/// Step 5, `keys`.
pub struct Keys;

/// What is asked or refused before the first step.
pub(in crate::setup::system) fn before_the_steps(
    _steps: &[Box<dyn Step>],
    _cx: &mut Cx,
    _through: Option<&str>,
) -> Result<(), SetupError> {
    Ok(())
}

impl Step for Keys {
    fn name(&self) -> &'static str {
        "keys"
    }

    fn state(&self, _cx: &mut Cx) -> Result<StepState, StepError> {
        Ok(StepState::not_built())
    }

    fn run(&self, _cx: &mut Cx) -> Result<(), StepError> {
        Err(StepError::NotBuilt { step: self.name() })
    }
}
