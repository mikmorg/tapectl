//! Step 8 of 13, `tenants`: tenants and collections.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: tenants (minted, or adopted from `--adopt-keys-from`, every key file
//! > checked before the first tenant is added); collections: for each, the read
//! > grants the service user needs on the source tree, printed whole and applied
//! > after one yes (`setfacl`, access and default entries, write on each unit
//! > folder for the dotfile), then `collection add`, a dry-run sync shown, and
//! > the sync after one yes; a collection that exists has its grants proven
//! > again (the service user's probe of its root), and offered again when they
//! > fail
//! >
//! > Done when: each named one exists
//! >
//! > Was: 11
//!
//! Not built yet: a run stops here.

use super::{Cx, Step, StepError, StepState};

/// Step 8, `tenants`.
pub struct Tenants;

impl Step for Tenants {
    fn name(&self) -> &'static str {
        "tenants"
    }

    fn state(&self, _cx: &mut Cx) -> Result<StepState, StepError> {
        Ok(StepState::not_built())
    }

    fn run(&self, _cx: &mut Cx) -> Result<(), StepError> {
        Err(StepError::NotBuilt { step: self.name() })
    }
}
