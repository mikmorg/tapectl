//! Step 1 of 13, `host`: the host.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: checks the user, the two groups, the folders and the units the
//! > package installed, and names what is missing (never makes an account: that
//! > is the package's); adds the operator's login to `tapectl-ops` and says when
//! > that needs a new login; asks whether operators may run tapectl as the
//! > service user without a password, and on yes installs the sudoers file of
//! > 3.4; names what an older install left (the pointer `/etc/tapectl/home`, a
//! > wider rule in `/etc/sudoers.d/tapectl-operator`, an `/etc/tapectl` that is
//! > root's) and removes or corrects each after a yes, the config folder only
//! > while it holds no archive's config
//! >
//! > Done when: all present, the login a member, the sudo question answered (the
//! > file is there, or `/etc/default/tapectl` records the no)
//! >
//! > Was: 5, home2-prep 8
//!
//! It is the one step that may run while [`super::Cx::service_side`] is not
//! ready (no package, or an `/etc/tapectl` that is root's or missing). The
//! archive's state is then empty because no one could be asked: whether the
//! folder holds an archive's config, which it may not correct, is looked for
//! on the host ([`super::super::host::Host::stat`], and
//! [`super::super::host::Host::root_look`] where this account may not see).
//!
//! Not built yet: a run stops here.

use super::{Cx, Step, StepError, StepState};

/// Step 1, `host`.
pub struct HostStep;

impl Step for HostStep {
    fn name(&self) -> &'static str {
        "host"
    }

    fn state(&self, _cx: &mut Cx) -> Result<StepState, StepError> {
        Ok(StepState::not_built())
    }

    fn run(&self, _cx: &mut Cx) -> Result<(), StepError> {
        Err(StepError::NotBuilt { step: self.name() })
    }
}
