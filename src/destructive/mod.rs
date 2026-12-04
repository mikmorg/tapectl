//! What tapectl's destructive commands share (R3, #618; ADR-0012 items 329
//! and 331): the impact analysis of giving a volume up and the consent tiers
//! it decides (ADR-0008), the floor read again inside the transaction that
//! commits the change, the cartridge's half of a retirement or an erase, and
//! the `--json` shapes the retire family shares.
//!
//! Moved down from `cli::operations` unchanged, so the library
//! (`volume::{write, rewrite, binding, erase}`) no longer calls up into the
//! CLI for them. The commands themselves follow, one family at a time.

pub(crate) mod cartridge;
mod commit;
pub(crate) mod compact;
mod impacts;
mod json;
pub(crate) mod snapshot;
pub(crate) mod volume;

pub(crate) use cartridge::{free_cartridge_if_last_live, record_cartridge_erased};
#[cfg(test)]
pub(crate) use commit::BEFORE_THE_COMMIT;
pub(crate) use commit::{before_the_commit, refuse_if_the_floor_moved, Commit, Tier};
pub(crate) use impacts::{
    below_policy_facts, refuse_last_eligible_copy, retire_impacts, RetireImpact,
};
pub(crate) use json::{evidence_json, retire_impacts_json, retire_refusal_json};
